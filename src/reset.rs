//! `frag reset` (SPEC §18): sets the database aside and deletes what earlier versions left in frag's own
//! folders. Only the names below, and names that frag's own records give, are ever touched: they are renamed into a
//! private folder first, and what the backup has byte for byte is deleted there.

use crate::config::Paths;
use crate::fs_safe::{rename_exclusive, safe_location};
use crate::model::AgentKind;
use anyhow::{Context, Result, bail, ensure};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, IsTerminal, Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// In the config folder: the shared layer of earlier versions, which no agent gets any more.
const CONFIG: [&str; 11] =
    ["memory", "skills", "AGENTS.md", "overlays", "agents", "roles", "claude", "codex", "agy", "mcp.toml", "mcp.local.toml"];
/// In the data folder: the agent homes of earlier versions and launch files.
const DATA: [&str; 3] = ["env", "env-ws", "generated"];
/// What this machine knows of its teams. It counts what the database already has, so it goes with it.
const TEAMS: &str = "workspaces-state.json";
/// The main file last: while it is at its place, a run that was stopped is not over.
const DATABASE: [&str; 4] = ["frag.db-journal", "frag.db-wal", "frag.db-shm", "frag.db"];

pub fn cmd(plan: bool, backup: Option<&Path>) -> Result<()> {
    let paths = Paths::from_env()?;
    let hosts = crate::host::dir_path(&paths.data_dir);
    let (stdin, mut stdout) = (io::stdin(), io::stdout());
    let terminal = stdin.is_terminal() && stdout.is_terminal();
    run(&paths, &hosts, plan, backup, terminal, &mut stdout, || {
        forget_typed(stdin.as_fd())?;
        let mut answer = String::new();
        stdin.read_line(&mut answer)?;
        Ok(answer.trim_end_matches(['\r', '\n']).to_string())
    })
}

/// Only what is typed after the question answers it.
fn forget_typed(terminal: BorrowedFd) -> io::Result<()> {
    // SAFETY: plain call on an open descriptor.
    if unsafe { libc::tcflush(terminal.as_raw_fd(), libc::TCIFLUSH) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

fn run(
    paths: &Paths, hosts: &Path, plan: bool, backup: Option<&Path>, terminal: bool, out: &mut impl Write,
    answer: impl FnOnce() -> Result<String>,
) -> Result<()> {
    ensure!(paths.home.is_absolute(), "HOME is not an absolute path: {}", shown(&paths.home));
    if plan {
        let plan = Plan::build(paths, None)?;
        plan.print(Path::new("DIR"), out)?;
        writeln!(out, "\n--backup DIR has to hold a copy of all that is deleted: {} as DIR/config, {} as DIR/data.",
            shown(&paths.config_dir), shown(&paths.data_dir))?;
        match plan.in_use(&paths.data_dir, hosts) {
            Ok(unknown) => unknown.print(out)?,
            Err(why) => writeln!(out, "Not possible now: {why:#}")?,
        }
        return Ok(());
    }
    let backup = backup.context("frag reset needs --backup DIR; frag reset --plan shows what it has to hold")?;
    ensure!(terminal, "frag reset asks before it deletes: run it in a terminal");
    let backup = backup.canonicalize().with_context(|| format!("opening the backup {}", shown(backup)))?;
    fs::read_dir(&backup).with_context(|| format!("reading the backup {}", shown(&backup)))?;
    let checked = || -> Result<(Plan, Unknown)> {
        let plan = Plan::build(paths, Some(&backup))?;
        let unknown = plan.in_use(&paths.data_dir, hosts)?;
        plan.verify(&backup)?;
        Ok((plan, unknown))
    };

    let (plan, unknown) = checked()?;
    plan.print(&backup, out)?;
    unknown.print(out)?;
    let (go, stay) = plan.earlier.compare(&backup);
    if plan.fresh.entries.is_empty() && plan.database.is_none() && go.is_empty() {
        name_kept(&stay.iter().map(|e| (*e, e.why())).collect::<Vec<_>>(), out)?;
        writeln!(out, "Nothing to reset.")?;
        return Ok(());
    }
    write!(out, "\nThis deletes the paths above for good. Type reset to go on: ")?;
    out.flush()?;
    ensure!(answer()? == "reset", "nothing was changed");

    // No host starts and no other reset runs from here on.
    let _lock = metadata(&paths.data_dir)?.map(|_| crate::host::reset_lock(&paths.data_dir)).transpose()?;
    ensure!(checked()?.0.same(&plan), "something changed meanwhile; nothing was deleted, look at the list again");
    plan.carry_out(paths, &backup, out).context(
        "the reset stopped half way. Nothing is lost: what it did not delete is at its place or in reset-<epoch> in frag's folders; run it again with the same backup")?;
    writeln!(out, "Done. Next: frag setup")?;
    Ok(())
}

/// Where the tests change something or stop the run.
#[cfg(test)]
type Hook = Box<dyn FnMut(&str) -> Result<()>>;
#[cfg(test)]
thread_local!(static AT: std::cell::RefCell<Option<Hook>> = const { std::cell::RefCell::new(None) });

fn step(_name: &str) -> Result<()> {
    #[cfg(test)]
    AT.with_borrow_mut(|at| at.as_mut().map_or(Ok(()), |at| at(_name)))?;
    Ok(())
}

#[derive(Debug, PartialEq)]
enum Kind {
    Folder,
    File,
    /// Deleted as a link, never followed.
    Link(PathBuf),
    /// A socket or a pipe: it holds nothing that a backup could have.
    Empty,
    /// It cannot be deleted, and why.
    Odd(&'static str),
}

#[derive(Debug, PartialEq)]
struct Stamp {
    id: Id,
    len: u64,
    written: (i64, i64),
    changed: (i64, i64),
    links: u64,
}

/// Device and inode.
type Id = (u64, u64);

fn id(m: &Metadata) -> Id {
    (m.dev(), m.ino())
}

impl From<&Metadata> for Stamp {
    fn from(m: &Metadata) -> Self {
        Stamp { id: id(m), len: m.len(), written: (m.mtime(), m.mtime_nsec()), changed: (m.ctime(), m.ctime_nsec()), links: m.nlink() }
    }
}

impl Stamp {
    /// The entry `name` of an open folder.
    #[allow(clippy::unnecessary_cast)] // The types differ between systems.
    fn of(folder: &File, name: &std::ffi::CStr) -> io::Result<Self> {
        let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: an open folder, a C string and a buffer of the right size; it is read only after success.
        let m = unsafe {
            if libc::fstatat(folder.as_raw_fd(), name.as_ptr(), stat.as_mut_ptr(), libc::AT_SYMLINK_NOFOLLOW) != 0 {
                return Err(io::Error::last_os_error());
            }
            stat.assume_init()
        };
        Ok(Stamp {
            id: (m.st_dev as u64, m.st_ino as u64), len: m.st_size as u64, written: (m.st_mtime as i64, m.st_mtime_nsec as i64),
            changed: (m.st_ctime as i64, m.st_ctime_nsec as i64), links: m.st_nlink as u64,
        })
    }
}

/// One file, folder or link to delete; a folder comes after what is in it.
#[derive(Debug, PartialEq)]
struct Entry {
    path: PathBuf,
    /// Its places in the backup: the one it always had, then the one in a folder that a stopped reset left.
    copies: Vec<PathBuf>,
    kind: Kind,
    stamp: Stamp,
}

impl Entry {
    /// Whether the backup has it as a real file, link or folder of its own.
    fn saved(&self, backup: &Path) -> Result<bool> {
        for copy in self.copies.iter().map(|copy| backup.join(copy)) {
            let Some(meta) = copy.parent().filter(|p| safe_location(p).is_ok()).and_then(|_| fs::symlink_metadata(&copy).ok()) else { continue };
            if id(&meta) != self.stamp.id && match &self.kind {
                Kind::Folder => meta.is_dir(),
                Kind::Link(target) => fs::read_link(&copy).is_ok_and(|saved| saved == *target),
                Kind::File => same_content(&self.path, &copy)?,
                Kind::Empty | Kind::Odd(_) => false,
            } {
                return Ok(true);
            }
        }
        Ok(self.kind == Kind::Empty)
    }

    fn why(&self) -> String {
        if let Kind::Odd(why) = self.kind { why.into() } else { "the backup has no equal copy".into() }
    }

    /// Deletes exactly what was checked. What came into a folder since then keeps the folder.
    fn remove(&self) -> Result<()> {
        let folder = open_folder(self.path.parent().context("path without a folder")?)?;
        let name = c_name(self.path.file_name().context("path without a name")?)?;
        let now = Stamp::of(&folder, &name)?;
        let same = now.id == self.stamp.id && (self.kind == Kind::Folder || (now.len, now.written) == (self.stamp.len, self.stamp.written)
            // Deleting one name of a file changes the others.
            && (now.changed == self.stamp.changed || self.stamp.links > 1));
        ensure!(same, "it changed meanwhile");
        let flags = if self.kind == Kind::Folder { libc::AT_REMOVEDIR } else { 0 };
        // SAFETY: an open folder and a C string that both live over the call.
        if unsafe { libc::unlinkat(folder.as_raw_fd(), name.as_ptr(), flags) } != 0 {
            return Err(io::Error::last_os_error().into());
        }
        Ok(())
    }
}

fn c_name(name: &std::ffi::OsStr) -> Result<std::ffi::CString> {
    Ok(std::ffi::CString::new(std::os::unix::ffi::OsStrExt::as_bytes(name))?)
}

/// Opens an absolute folder part by part, so that no link on the way can lead elsewhere.
fn open_folder(path: &Path) -> Result<File> {
    let mut folder = File::open("/")?;
    for part in path.components().skip(1) {
        let name = c_name(part.as_os_str())?;
        // SAFETY: an open folder and a C string that both live over the call; the new descriptor has one owner.
        folder = unsafe {
            let fd = libc::openat(folder.as_raw_fd(), name.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC);
            if fd < 0 {
                return Err(io::Error::last_os_error()).with_context(|| format!("opening {}", shown(path)));
            }
            File::from_raw_fd(fd)
        };
    }
    Ok(folder)
}

/// frag's config or data folder, with its name in the backup.
struct Area<'a> {
    name: &'static str,
    root: &'a Path,
}

fn areas(paths: &Paths) -> [Area<'_>; 2] {
    [Area { name: "config", root: &paths.config_dir }, Area { name: "data", root: &paths.data_dir }]
}

/// One line of the list: a name and all that is in it.
#[derive(Debug, PartialEq)]
struct Listed {
    path: PathBuf,
    /// Below frag's folder, and there before any reset.
    name: PathBuf,
    original: PathBuf,
    files: usize,
    bytes: u64,
}

#[derive(Debug, Default, PartialEq)]
struct List {
    listed: Vec<Listed>,
    entries: Vec<Entry>,
}

impl List {
    /// Adds `name` with all that is in it, from its own place or from `aside`, a folder of an earlier reset. At its own
    /// place all must be in order; in `aside` what is odd just stays.
    fn add(&mut self, area: &Area, aside: Option<&str>, name: &Path, guard: &Guard) -> Result<()> {
        let original = area.root.join(name);
        let path = aside.map_or_else(|| original.clone(), |aside| area.root.join(aside).join(name));
        let whole = if aside.is_none() { &path } else { path.parent().context("path without a folder")? };
        safe_location(whole).with_context(|| format!("{} is a link or lies behind one", shown(whole)))?;
        if metadata(&path)?.is_none() {
            return Ok(());
        }
        guard.check(&path)?;
        // Renaming works only within one file system.
        let device = fs::symlink_metadata(area.root)?.dev();
        let copies = [Some(Path::new(area.name).join(name)), aside.map(|aside| Path::new(area.name).join(aside).join(name))];
        let before = self.entries.len();
        self.collect(path.clone(), copies.into_iter().flatten().collect(), device)?;
        let new = &self.entries[before..];
        if aside.is_none() && let Some((path, why)) = new.iter().find_map(|e| if let Kind::Odd(why) = e.kind { Some((&e.path, why)) } else { None }) {
            bail!("{}: {why}", shown(path));
        }
        let files = new.iter().filter(|e| e.kind != Kind::Folder);
        self.listed.push(Listed { path, name: name.into(), original, files: files.clone().count(), bytes: files.map(|e| e.stamp.len).sum() });
        Ok(())
    }

    fn collect(&mut self, path: PathBuf, copies: Vec<PathBuf>, device: u64) -> Result<()> {
        let meta = fs::symlink_metadata(&path).with_context(|| format!("reading {}", shown(&path)))?;
        let kind = if meta.dev() != device {
            Kind::Odd("it is on another file system")
        } else if meta.is_dir() && meta.mode() & 0o700 != 0o700 {
            Kind::Odd("it is write-protected or closed (chmod u+rwx)")
        } else if meta.is_dir() {
            for child in children(&path)? {
                let name = child.file_name().context("path without a name")?.to_os_string();
                self.collect(child, copies.iter().map(|copy| copy.join(&name)).collect(), device)?;
            }
            Kind::Folder
        } else if meta.is_symlink() {
            Kind::Link(fs::read_link(&path)?)
        } else if meta.is_file() {
            Kind::File
        } else if meta.file_type().is_socket() || meta.file_type().is_fifo() {
            Kind::Empty
        } else {
            Kind::Odd("it is a device")
        };
        self.entries.push(Entry { path, copies, kind, stamp: Stamp::from(&meta) });
        Ok(())
    }

    /// What earlier resets moved aside and did not delete. Such a folder is private, and only names of the list count in it.
    fn aside(paths: &Paths, guard: &Guard) -> Result<Self> {
        let mut list = List::default();
        for area in areas(paths) {
            for (aside, _) in asides(area.root)? {
                let folder = area.root.join(&aside);
                if area.name == "config" {
                    for name in CONFIG {
                        list.add(&area, Some(&aside), Path::new(name), guard)?;
                    }
                    continue;
                }
                for name in DATA {
                    list.add(&area, Some(&aside), Path::new(name), guard)?;
                }
                for part in ["snapshots", "workspaces"] {
                    if metadata(&folder.join(part))?.is_some_and(|m| m.is_dir()) {
                        for path in children(&folder.join(part))? {
                            list.add(&area, Some(&aside), path.strip_prefix(&folder)?, guard)?;
                        }
                    }
                }
                list.add(&area, Some(&aside), Path::new(TEAMS), guard)?;
            }
        }
        Ok(list)
    }

    /// What may go and what stays, because the backup does not have the same. A folder in which something stays is in neither.
    fn compare(&self, backup: &Path) -> (Vec<&Entry>, Vec<&Entry>) {
        let (mut go, mut stay, mut kept) = (Vec::new(), Vec::new(), None::<&Path>);
        for entry in &self.entries {
            // What is in a folder comes right before it, so the last one that stays tells.
            let holds = kept.is_some_and(|kept| kept != entry.path && kept.starts_with(&entry.path));
            // A file that cannot be read cannot be compared.
            if !entry.saved(backup).unwrap_or(false) {
                stay.push(entry);
            } else if !holds {
                go.push(entry);
                continue;
            }
            kept = Some(&entry.path);
        }
        (go, stay)
    }
}

/// The folders `reset-<epoch>` in `root` that a reset made, with their epochs.
fn asides(root: &Path) -> Result<Vec<(String, u64)>> {
    let mut found = Vec::new();
    if metadata(root)?.is_none() {
        return Ok(found);
    }
    for path in children(root)? {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else { continue };
        let Some(epoch) = name.strip_prefix("reset-").filter(|e| e.bytes().all(|b| b.is_ascii_digit())).and_then(|e| e.parse().ok()) else { continue };
        // SAFETY: plain syscall that cannot fail.
        if metadata(&path)?.is_some_and(|m| m.is_dir() && m.mode() & 0o777 == 0o700 && m.uid() == unsafe { libc::geteuid() }) {
            found.push((name.to_string(), epoch));
        }
    }
    Ok(found)
}

#[derive(Debug, PartialEq)]
struct Database {
    version: i64,
    files: Vec<(PathBuf, Stamp)>,
    /// The name that a stopped reset has already given to one of the files.
    begun: Option<String>,
}

#[derive(Debug, Default)]
struct Plan {
    fresh: List,
    /// Moved aside by a reset that was stopped, or kept by one.
    earlier: List,
    database: Option<Database>,
    left: Vec<PathBuf>,
    obsolete: Vec<&'static str>,
    teams: Vec<String>,
    /// Transcripts of sessions that only the old agent homes have, as places in the backup.
    sessions: Vec<(AgentKind, PathBuf)>,
}

impl Plan {
    fn build(paths: &Paths, backup: Option<&Path>) -> Result<Self> {
        let areas = areas(paths);
        let [config, data] = &areas;
        let guard = Guard::new(paths, backup)?;
        for root in [config.root, data.root] {
            safe_location(root).with_context(|| format!("{} is a link or not a folder", shown(root)))?;
            if let Some(place) = guard.protected.iter().find(|p| root.starts_with(&p.path)) {
                bail!("{} lies in a protected place: {place}", shown(root));
            }
        }
        ensure!(!overlap(config.root, data.root), "frag's config and data folders lie in each other");
        let mut plan = Plan { earlier: List::aside(paths, &guard)?, ..Plan::default() };
        for name in CONFIG {
            plan.fresh.add(config, None, Path::new(name), &guard)?;
        }
        for name in DATA {
            plan.fresh.add(data, None, Path::new(name), &guard)?;
        }
        // The crews of earlier versions; the present ones use other names.
        for id in plan.read_database(paths)?.iter().filter(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric())) {
            plan.fresh.add(data, None, &Path::new("snapshots").join(format!("{id}.git")), &guard)?;
        }
        let state = data.root.join(TEAMS);
        if metadata(&state)?.is_some() {
            let teams: BTreeMap<String, serde_json::Value> = serde_json::from_reader(open_file(&state)?)
                .with_context(|| format!("reading {}", shown(&state)))?;
            for team in teams.into_keys() {
                let one = matches!(Path::new(&team).components().collect::<Vec<_>>()[..], [Component::Normal(part)] if part == team.as_str());
                ensure!(one, "{} names a team {team:?}", shown(&state));
                plan.fresh.add(data, None, &Path::new("workspaces").join(&team), &guard)?;
                plan.teams.push(team);
            }
            // After the caches: a second run after a stop still knows their names.
            plan.fresh.add(data, None, Path::new(TEAMS), &guard)?;
        }
        for folder in [config.root.into(), data.root.into(), data.root.join("snapshots"), data.root.join("workspaces")] {
            if metadata(&folder)?.is_some_and(|m| m.is_dir()) {
                plan.left.extend(children(&folder)?.into_iter().filter(|path| {
                    let partly = ["snapshots", "workspaces"].iter().any(|name| *path == data.root.join(name));
                    !plan.fresh.listed.iter().any(|l| l.path == *path) && !plan.earlier.listed.iter().any(|l| l.path.starts_with(path))
                        && !DATABASE.iter().any(|name| *path == data.root.join(name)) && !(partly && path.is_dir() && !path.is_symlink())
                }));
            }
        }
        plan.obsolete = obsolete(&config.root.join("config.toml"));
        plan.sessions = only_in_env(paths, &plan.fresh.entries)?;
        Ok(plan)
    }

    /// Fills in the database and returns the ids of its sessions, also those of one that a stopped reset set aside.
    fn read_database(&mut self, paths: &Paths) -> Result<BTreeSet<String>> {
        let mut sessions = BTreeSet::new();
        let aside = databases_aside(&paths.data_dir)?;
        for (base, path) in &aside {
            if path.ends_with(base) {
                sessions.extend(crate::store::inspect(path, None)?.1);
            }
        }
        let mut files = Vec::new();
        for name in DATABASE {
            let path = paths.data_dir.join(name);
            if let Some(meta) = metadata(&path)? {
                ensure!(meta.is_file(), "{} is not a regular file", shown(&path));
                files.push((path, Stamp::from(&meta)));
            }
        }
        if files.is_empty() {
            return Ok(sessions);
        }
        ensure!(files.iter().any(|(path, _)| *path == paths.db), "{} is there without frag.db; it may hold history", shown(&files[0].0));
        let mut begun = None;
        for (base, path) in aside {
            if !path.ends_with(&base) && free(&paths.data_dir, &base, files.iter().map(|(path, _)| path.as_path()))? {
                begun = Some(base);
            }
        }
        let (version, own) = crate::store::inspect(&paths.db, begun.as_ref().map(|base| paths.data_dir.join(base)).as_deref())?;
        sessions.extend(own);
        self.database = Some(Database { version, files, begun });
        Ok(sessions)
    }

    fn same(&self, other: &Plan) -> bool {
        self.fresh == other.fresh && self.earlier == other.earlier && self.database == other.database && self.sessions == other.sessions
    }

    /// Refuses while something runs that uses what is on the list. Returns the processes that nobody can look into.
    fn in_use(&self, data: &Path, hosts: &Path) -> Result<Unknown> {
        crate::host::none_running(hosts)?;
        no_process(&self.held(data)?)
    }

    /// All that is on the list, and the database under its old and its new name.
    fn held(&self, data: &Path) -> Result<Held> {
        let mut held = Held::default();
        held.add(&self.fresh);
        held.add(&self.earlier);
        held.ids.extend(self.database.iter().flat_map(|db| &db.files).map(|(_, stamp)| stamp.id));
        held.places.extend(DATABASE.map(|name| data.join(name)));
        for (_, path) in databases_aside(data)? {
            held.ids.extend(metadata(&path)?.map(|m| id(&m)));
            held.places.push(path);
        }
        Ok(held)
    }

    /// Everything to delete must be in the backup, byte for byte.
    fn verify(&self, backup: &Path) -> Result<()> {
        let mut missing = Vec::new();
        for entry in &self.fresh.entries {
            if !entry.saved(backup)? {
                missing.push(format!("  {}", shown(&backup.join(&entry.copies[0]))));
            }
        }
        let count = missing.len();
        missing.truncate(5);
        ensure!(count == 0, "nothing was deleted: {count} entries are missing in the backup or differ, the first of them:\n{}", missing.join("\n"));
        Ok(())
    }

    fn print(&self, backup: &Path, out: &mut impl Write) -> Result<()> {
        for Listed { path, files, bytes, .. } in &self.fresh.listed {
            writeln!(out, "delete     {:>10}  {} ({files} files)", size(*bytes), shown(path))?;
        }
        for Listed { path, files, bytes, .. } in &self.earlier.listed {
            writeln!(out, "delete     {:>10}  {} ({files} files, moved there by an earlier reset; only what the backup has)", size(*bytes), shown(path))?;
        }
        for entry in self.fresh.entries.iter().chain(&self.earlier.entries).filter(|e| e.kind == Kind::Empty) {
            writeln!(out, "a socket or pipe, goes without a backup: {}", shown(&entry.path))?;
        }
        if let Some(db) = &self.database {
            let path = db.files.last().map(|(path, _)| shown(path)).unwrap_or_default();
            let bytes = db.files.iter().map(|(_, stamp)| stamp.len).sum();
            writeln!(out, "set aside  {:>10}  {path} as frag.db.v{}.<epoch>", size(bytes), db.version)?;
        }
        for path in &self.left {
            writeln!(out, "left alone {:>10}  {}", "", shown(path))?;
        }
        if !self.obsolete.is_empty() {
            writeln!(out, "obsolete in config.toml, left alone: {}", self.obsolete.join(", "))?;
        }
        if !self.teams.is_empty() {
            writeln!(out, "teams to join again (frag workspace join): {}", crate::cli::plain(&self.teams.join(", ")))?;
        }
        for agent in AgentKind::ALL {
            let copies: Vec<&Path> = self.sessions.iter().filter(|(a, _)| *a == agent).map(|(_, copy)| copy.as_path()).collect();
            // The deepest folder that holds them all: there can be hundreds.
            let folder = copies.first().and_then(|first| first.ancestors().skip(1).find(|dir| copies.iter().all(|copy| copy.starts_with(dir))));
            if let Some(folder) = folder {
                writeln!(out, "{} {agent} sessions are only in env/, their backup: {}", copies.len(), shown(&backup.join(folder)))?;
            }
        }
        Ok(())
    }

    fn carry_out(&self, paths: &Paths, backup: &Path, out: &mut impl Write) -> Result<()> {
        step("checked")?;
        // Comparing the backup took its time.
        no_process(&self.held(&paths.data_dir)?)?;
        self.move_aside(paths, out)?;
        step("moved")?;
        // Nobody finds it under the old names any more: what is there now is what gets compared.
        let moved = List::aside(paths, &Guard::new(paths, Some(backup))?)?;
        let mut held = self.held(&paths.data_dir)?;
        held.add(&moved);
        no_process(&held)?;
        sync_backup(backup)?;
        let (go, stay) = moved.compare(backup);
        step("compared")?;
        let mut kept: Vec<(&Entry, String)> = stay.into_iter().map(|entry| (entry, entry.why())).collect();
        for entry in go {
            step("delete")?;
            if let Err(why) = entry.remove() && !kept.iter().any(|(kept, _)| kept.path.starts_with(&entry.path)) {
                kept.push((entry, format!("{why:#}")));
            }
        }
        for area in areas(paths) {
            for (aside, _) in asides(area.root)? {
                // Only those that are empty now.
                for part in ["snapshots", "workspaces", ""] {
                    let _ = fs::remove_dir(area.root.join(&aside).join(part));
                }
            }
        }
        name_kept(&kept, out)
    }

    /// Renames the database, then everything else into one new private folder in each of frag's folders.
    fn move_aside(&self, paths: &Paths, out: &mut impl Write) -> Result<()> {
        let data = &paths.data_dir;
        let version = self.database.as_ref().map_or(0, |db| db.version);
        let files = || self.database.iter().flat_map(|db| &db.files).map(|(path, _)| path.as_path());
        let mut epoch = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs();
        let base = |epoch: u64| format!("frag.db.v{version}.{epoch}");
        while metadata(&paths.config_dir.join(format!("reset-{epoch}")))?.is_some() || metadata(&data.join(format!("reset-{epoch}")))?.is_some()
            || !free(data, &base(epoch), files())? {
            epoch += 1;
        }
        let new_folder = |path: &Path| fs::DirBuilder::new().mode(0o700).create(path).with_context(|| format!("creating {}", shown(path)));
        let aside = format!("reset-{epoch}");
        // First, so that a program that has it open stops the reset before anything else is moved.
        if let Some(db) = &self.database {
            // The next run knows by this folder which database a stopped one has set aside.
            new_folder(&data.join(&aside))?;
            let new = data.join(db.begun.clone().unwrap_or_else(|| base(epoch)));
            if let Err((why, back)) = self.move_database(db, data, &new)? {
                if back {
                    let _ = fs::remove_dir(data.join(&aside));
                    return Err(why.context("frag.db is back at its place, and nothing else was moved"));
                }
                return Err(why.context(format!("the old database is {} now, and nothing else was moved; its old place is taken again", shown(&new))));
            }
            writeln!(out, "The old database is {}.", shown(&new))?;
        }
        for area in areas(paths) {
            let listed: Vec<_> = self.fresh.listed.iter().filter(|l| l.path.starts_with(area.root)).collect();
            if listed.is_empty() {
                continue;
            }
            if metadata(&area.root.join(&aside))?.is_none() {
                new_folder(&area.root.join(&aside))?;
            }
            for Listed { path, name, .. } in listed {
                let to = area.root.join(&aside).join(name);
                let parent = to.parent().context("path without a folder")?;
                if metadata(parent)?.is_none() {
                    new_folder(parent)?;
                }
                step("move")?;
                rename_exclusive(path, &to).with_context(|| format!("moving {} to {}", shown(path), shown(&to)))?;
            }
            File::open(area.root)?.sync_all()?;
        }
        Ok(())
    }

    /// Renames the files of the database to `new`. A program that opened it meanwhile would write its WAL at the old
    /// name, where it belongs to no database or to the next one. So the files go back then, if their old names are
    /// free; the inner error says why, and whether they are back.
    fn move_database(&self, db: &Database, data: &Path, new: &Path) -> Result<std::result::Result<(), (anyhow::Error, bool)>> {
        let base = new.file_name().and_then(|n| n.to_str()).context("path without a name")?;
        let mut moved = Vec::new();
        for (from, _) in &db.files {
            let to = beside(data, base, from)?;
            step("database")?;
            rename_exclusive(from, &to).with_context(|| format!("moving {} to {}", shown(from), shown(&to)))?;
            moved.push((from, to));
        }
        File::open(data)?.sync_all()?;
        // A WAL or journal at the old name counts too when nobody has it open any more. A lone frag.db does not: a new
        // frag makes an empty one before it waits for the lock.
        let used = self.held(data).and_then(|held| no_process(&held)).and_then(|_| {
            for path in DATABASE.iter().filter(|name| **name != "frag.db").map(|name| data.join(name)) {
                ensure!(metadata(&path)?.is_none(), "a program made {} meanwhile", shown(&path));
            }
            Ok(())
        });
        let Err(why) = used else { return Ok(Ok(())) };
        // The main file first: SQLite would delete a WAL that it finds beside a new, empty one.
        let back = moved.iter().all(|(from, _)| matches!(metadata(from), Ok(None)))
            && moved.iter().rev().all(|(from, to)| rename_exclusive(to, from).is_ok()) && File::open(data)?.sync_all().is_ok();
        Ok(Err((why, back)))
    }
}

/// The files of databases that a reset set aside, each with the name of its main file. The folder of the same epoch proves
/// that a reset gave the name and is not over.
fn databases_aside(data: &Path) -> Result<Vec<(String, PathBuf)>> {
    let mut found = Vec::new();
    for (_, epoch) in asides(data)? {
        for path in children(data)? {
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else { continue };
            let base = name.split_once('-').map_or(name, |(base, _)| base);
            if base.strip_prefix("frag.db.v").and_then(|b| b.split_once('.')).is_some_and(|(_, e)| e == epoch.to_string()) {
                found.push((base.to_string(), path));
            }
        }
    }
    Ok(found)
}

/// The new name of `file`, a file of the database, when the main one becomes `base`.
fn beside(data: &Path, base: &str, file: &Path) -> Result<PathBuf> {
    let name = file.file_name().and_then(|n| n.to_str()).context("path without a name")?;
    Ok(data.join(name.replacen("frag.db", base, 1)))
}

fn free<'a>(data: &Path, base: &str, files: impl Iterator<Item = &'a Path>) -> Result<bool> {
    for file in files {
        if metadata(&beside(data, base, file)?)?.is_some() {
            return Ok(false);
        }
    }
    Ok(true)
}

fn name_kept(kept: &[(&Entry, String)], out: &mut impl Write) -> Result<()> {
    if !kept.is_empty() {
        writeln!(out, "Kept, nothing of it is lost; delete it yourself, or put it into the backup and run frag reset again:")?;
    }
    for (entry, why) in kept {
        writeln!(out, "  {} ({why})", shown(&entry.path))?;
    }
    Ok(())
}

/// Processes that the system lets nobody look into.
#[derive(Default)]
struct Unknown {
    /// The user's own (systemd, ssh-agent), and those of others that are called like frag or an agent.
    named: Vec<String>,
    others: usize,
}

impl Unknown {
    #[cfg(target_os = "linux")]
    fn add(&mut self, program: &str, name: String, own: bool) {
        if own || is_agent(program) {
            self.named.push(if own { name } else { format!("{name} of another user") });
        } else {
            self.others += 1;
        }
    }

    fn print(&self, out: &mut impl Write) -> Result<()> {
        if !self.named.is_empty() {
            writeln!(out, "The system lets nobody look into these processes: {}", self.named.join(", "))?;
        }
        if self.others > 0 {
            writeln!(out, "Nor into {} processes of other users.", self.others)?;
        }
        Ok(())
    }
}

/// A copy that is only in memory yet is no backup.
fn sync_backup(backup: &Path) -> Result<()> {
    #[cfg(target_os = "linux")]
    // SAFETY: plain call on an open descriptor.
    if unsafe { libc::syncfs(File::open(backup)?.as_raw_fd()) } != 0 {
        return Err(io::Error::last_os_error()).with_context(|| format!("writing the backup {} to the disk", shown(backup)));
    }
    #[cfg(target_os = "macos")]
    // SAFETY: plain syscall that cannot fail.
    unsafe { libc::sync(); let _ = backup; }
    Ok(())
}

fn shown(path: &Path) -> String {
    crate::cli::plain(&path.display().to_string()).into_owned()
}

fn size(bytes: u64) -> String {
    match bytes {
        0..1024 => format!("{bytes} B"),
        1024..1_048_576 => format!("{:.1} KiB", bytes as f64 / 1024.0),
        _ => format!("{:.1} MiB", bytes as f64 / 1_048_576.0),
    }
}

fn metadata(path: &Path) -> Result<Option<Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", shown(path))),
    }
}

fn children(path: &Path) -> Result<Vec<PathBuf>> {
    let list = fs::read_dir(path).and_then(|list| list.map(|e| e.map(|e| e.path())).collect::<io::Result<Vec<_>>>());
    let mut list = list.with_context(|| format!("listing {}", shown(path)))?;
    list.sort();
    Ok(list)
}

fn overlap(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

/// A place that must stay, and the link in it or to it that leads there.
struct Protected {
    path: PathBuf,
    via: Option<PathBuf>,
}

impl std::fmt::Display for Protected {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match &self.via {
            Some(via) => write!(f, "{} leads to {}", shown(via), shown(&self.path)),
            None => write!(f, "{}", shown(&self.path)),
        }
    }
}

struct Guard {
    protected: Vec<Protected>,
    /// The protected places by what they are, not by how they are spelled, and the folders above them.
    themselves: HashMap<Id, usize>,
    above: HashMap<Id, usize>,
    mounts: Vec<PathBuf>,
}

impl Guard {
    /// The agents' homes, `~/.agents` and the backup, where they really are, and what links in them lead to: a
    /// skill or the rules of an agent may be a link into frag's old folders.
    fn new(paths: &Paths, backup: Option<&Path>) -> Result<Self> {
        let mut homes: Vec<PathBuf> = [".agents", ".claude", ".claude.json", ".codex", ".gemini", ".copilot"].map(|name| paths.home.join(name)).into();
        homes.extend(AgentKind::ALL.map(|agent| paths.agent_root(agent).to_path_buf()));
        // The homes of further accounts.
        homes.extend(children(&paths.home)?.into_iter().filter(|path| {
            path.file_name().and_then(|n| n.to_str()).is_some_and(|n| [".claude-", ".codex-", ".gemini-", ".copilot-"].iter().any(|p| n.starts_with(p)))
        }));
        // A link to a folder above the home protects all of it as it is; what is in there need not be read.
        let seen: HashSet<Id> = paths.home.canonicalize()?.ancestors().filter_map(|folder| fs::metadata(folder).ok()).map(|m| id(&m)).collect();
        let mut protected = links(homes.iter().filter_map(|home| home.canonicalize().ok()).collect(), seen, LOOK)?;
        for home in homes {
            if let Ok(path) = home.canonicalize() && path != home {
                protected.push(Protected { path, via: Some(home.clone()) });
            }
            protected.push(Protected { path: home, via: None });
        }
        protected.extend(backup.map(|path| Protected { path: path.into(), via: None }));
        let (mut themselves, mut above) = (HashMap::new(), HashMap::new());
        for (i, place) in protected.iter().enumerate() {
            for (level, folder) in place.path.ancestors().enumerate() {
                if let Ok(meta) = fs::metadata(folder) {
                    if level == 0 { &mut themselves } else { &mut above }.entry(id(&meta)).or_insert(i);
                }
            }
        }
        Ok(Guard { protected, themselves, above, mounts: mounts()? })
    }

    /// Whether `path`, with all that is in it, may be deleted.
    fn check(&self, path: &Path) -> Result<()> {
        let here = id(&fs::symlink_metadata(path)?);
        let mut around = path.ancestors().filter_map(|folder| self.themselves.get(&id(&fs::symlink_metadata(folder).ok()?)));
        let known = self.above.get(&here).or_else(|| around.next()).map(|i| &self.protected[*i]);
        if let Some(place) = self.protected.iter().find(|place| overlap(&place.path, path)).or(known) {
            bail!("{} is on the list, but this is in use or protected: {place}", shown(path));
        }
        if let Some(mount) = self.mounts.iter().find(|mount| mount.starts_with(path)) {
            bail!("another file system is mounted at {}", shown(mount));
        }
        Ok(())
    }
}

/// How long reset looks for links. Large homes take seconds.
const LOOK: Duration = Duration::from_secs(60);

/// Where the links in the homes lead to, at any depth, also behind other links. Each folder is read once. A link may
/// lead into a tree without an end (`/proc`) or to a drive that does not answer: without a whole look nothing is deleted.
fn links(homes: Vec<PathBuf>, seen: HashSet<Id>, limit: Duration) -> Result<Vec<Protected>> {
    let at = Arc::new(Mutex::new(PathBuf::new()));
    let (tx, rx) = std::sync::mpsc::channel();
    let (until, looking) = (Instant::now() + limit, at.clone());
    // It may be stuck in a call that never returns: then it is left behind.
    std::thread::spawn(move || tx.send(follow(&homes, seen, until, &looking)));
    match rx.recv_timeout(limit + Duration::from_secs(2)) {
        Ok(Ok(Some(found))) => Ok(found),
        Ok(Err(e)) => Err(e.context("looking for links into frag's folders in the agents' homes")),
        _ => bail!("looking for links into frag's folders in the agents' homes takes too long, so nothing is deleted. It got to {}: \
            if a link leads there, take it away until after the reset", shown(&at.lock().unwrap_or_else(|e| e.into_inner()))),
    }
}

/// `None` when the time is up; `at` is then the place where a link had led to.
fn follow(homes: &[PathBuf], mut seen: HashSet<Id>, until: Instant, at: &Mutex<PathBuf>) -> Result<Option<Vec<Protected>>> {
    let mut found: Vec<Protected> = Vec::new();
    // Each with the place the last link on the way led to.
    let mut open: Vec<(PathBuf, Arc<Path>)> = homes.iter().rev().map(|home| (home.clone(), home.as_path().into())).collect();
    while let Some((path, root)) = open.pop() {
        if Instant::now() >= until { return Ok(None); }
        if *at.lock().unwrap_or_else(|e| e.into_inner()) != *root { *at.lock().unwrap_or_else(|e| e.into_inner()) = root.to_path_buf(); }
        let outside = !homes.iter().any(|home| path.starts_with(home));
        // Nobody can use what lies in a closed folder behind a link. In a home all must be seen.
        let meta = match metadata(&path) {
            Ok(Some(meta)) => meta,
            Err(e) if !outside => return Err(e),
            _ => continue,
        };
        if meta.is_symlink() {
            // A link to nothing protects nothing.
            let Ok(real) = path.canonicalize() else { continue };
            found.push(Protected { path: real.clone(), via: Some(path) });
            open.push((real.clone(), real.into()));
        } else if meta.is_dir() && seen.insert(id(&meta)) {
            match children(&path) {
                Ok(inside) => open.extend(inside.into_iter().rev().map(|child| (child, root.clone()))),
                // A running agent removes folders of its own.
                Err(_) if outside || metadata(&path)?.is_none() => {}
                Err(e) => return Err(e),
            }
        }
    }
    Ok(Some(found))
}

/// Where file systems are mounted: deleting must not reach into one, also not into a bind mount.
#[cfg(target_os = "linux")]
fn mounts() -> Result<Vec<PathBuf>> {
    use std::os::unix::ffi::OsStringExt;
    let list = fs::read("/proc/self/mountinfo").context("cannot tell what is mounted in frag's folders")?;
    Ok(list.split(|b| *b == b'\n').filter_map(|line| line.split(|b| *b == b' ').nth(4)).map(|field| {
        // Blanks and the like are written as three octal digits.
        let (mut path, mut rest) = (Vec::new(), field);
        while let Some((&first, tail)) = rest.split_first() {
            let code = tail.get(..3).filter(|_| first == b'\\').and_then(|d| u8::from_str_radix(std::str::from_utf8(d).ok()?, 8).ok());
            path.push(code.unwrap_or(first));
            rest = if code.is_some() { &tail[3..] } else { tail };
        }
        PathBuf::from(std::ffi::OsString::from_vec(path))
    }).collect())
}

/// macOS has no bind mounts: the device of each file tells.
#[cfg(target_os = "macos")]
fn mounts() -> Result<Vec<PathBuf>> {
    Ok(Vec::new())
}

fn open_file(path: &Path) -> Result<File> {
    safe_location(path)?;
    let file = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path)
        .with_context(|| format!("opening {}", shown(path)))?;
    ensure!(file.metadata()?.is_file(), "{} is not a regular file", shown(path));
    Ok(file)
}

/// Whether `copy` is another file with the same bytes. Only an unreadable original is an error.
fn same_content(path: &Path, copy: &Path) -> Result<bool> {
    let mut original = open_file(path)?;
    let Ok(mut copy) = open_file(copy) else { return Ok(false) };
    let (a, b) = (original.metadata()?, copy.metadata()?);
    if a.len() != b.len() || (a.dev(), a.ino()) == (b.dev(), b.ino()) {
        return Ok(false);
    }
    let (mut left, mut x, mut y) = (a.len(), vec![0; 1 << 16], vec![0; 1 << 16]);
    while left > 0 {
        let n = left.min(1 << 16) as usize;
        original.read_exact(&mut x[..n]).with_context(|| format!("reading {}", shown(path)))?;
        if copy.read_exact(&mut y[..n]).is_err() || x[..n] != y[..n] {
            return Ok(false);
        }
        left -= n as u64;
    }
    Ok(true)
}

/// What no process may use: files and folders by what they are, and places by name for what came later.
#[derive(Default)]
struct Held {
    ids: HashSet<Id>,
    places: Vec<PathBuf>,
}

impl Held {
    fn add(&mut self, list: &List) {
        self.ids.extend(list.entries.iter().map(|e| e.stamp.id));
        self.places.extend(list.listed.iter().flat_map(|l| [l.path.clone(), l.original.clone()]));
    }

    fn has(&self, path: &Path) -> bool {
        self.places.iter().any(|place| path.starts_with(place))
    }

    /// The same for a path as somebody wrote it.
    fn leads_to(&self, path: &Path) -> bool {
        self.has(path) || path.canonicalize().is_ok_and(|real| self.has(&real)) || fs::metadata(path).is_ok_and(|m| self.ids.contains(&id(&m)))
    }
}

/// The variables that tell an agent where its home is.
const HOMES: [&str; 4] = ["CLAUDE_CONFIG_DIR", "CODEX_HOME", "COPILOT_HOME", "HOME"];

/// Refuses when a process has a file of `held` open, works or runs in there or has its home there. Returns those that
/// the system lets nobody look into.
#[cfg(target_os = "linux")]
fn no_process(held: &Held) -> Result<Unknown> {
    use std::os::unix::ffi::OsStrExt;
    let failed = "cannot tell whether a process uses what is on the list";
    let own = std::process::id();
    ensure!(Path::new("/proc/self/fd").is_dir(), "{failed}: no /proc");
    let mut unknown = Unknown::default();
    for process in children(Path::new("/proc")).context(failed)? {
        let Some(pid) = process.file_name().and_then(|n| n.to_str()?.parse::<u32>().ok()).filter(|pid| *pid != own) else { continue };
        let comm = fs::read_to_string(process.join("comm")).unwrap_or_default().trim().to_string();
        let name = format!("{} (process {pid})", crate::cli::plain(&comm));
        let uses = || -> io::Result<Option<String>> {
            let mut links = vec![(process.join("cwd"), "works in"), (process.join("exe"), "runs from")];
            for fd in fs::read_dir(process.join("fd"))? {
                links.push((fd?.path(), "has open"));
            }
            for (link, how) in links {
                let target = match fs::read_link(&link) {
                    // Closed meanwhile.
                    Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                    target => target?,
                };
                // The target may be unreachable (a dead network drive), but its name is known.
                if held.has(&target) || fs::metadata(&link).is_ok_and(|m| held.ids.contains(&id(&m))) {
                    return Ok(Some(format!("{how} {}", shown(&target))));
                }
            }
            let folder = fs::read_link(process.join("cwd"))?;
            for var in fs::read(process.join("environ"))?.split(|b| *b == 0) {
                let Some(at) = var.iter().position(|b| *b == b'=') else { continue };
                let (key, value) = (&var[..at], folder.join(std::ffi::OsStr::from_bytes(&var[at + 1..])));
                if let Some(home) = HOMES.iter().find(|home| home.as_bytes() == key) && at + 1 < var.len() && held.leads_to(&value) {
                    return Ok(Some(format!("has {home}={}", shown(&value))));
                }
            }
            Ok(None)
        };
        match uses() {
            Ok(None) => {}
            Ok(Some(how)) => bail!("{name} {how}; close it first"),
            // It ended meanwhile.
            Err(e) if e.kind() == io::ErrorKind::NotFound || e.raw_os_error() == Some(libc::ESRCH) => {}
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                // SAFETY: plain syscall that cannot fail.
                let own = fs::metadata(&process).is_ok_and(|m| m.uid() == unsafe { libc::geteuid() });
                // An agent may shield itself, and it is the one that counts. The tests run beside the developer's own.
                ensure!(cfg!(test) || !own || !is_agent(&comm), "{failed}: {name} cannot be looked into; close it first");
                unknown.add(&comm, name, own);
            }
            Err(e) => return Err(e).with_context(|| format!("{failed}: {name}")),
        }
    }
    Ok(unknown)
}

#[cfg(any(target_os = "linux", test))]
fn is_agent(program: &str) -> bool {
    program.starts_with("frag") || AgentKind::ALL.iter().any(|agent| program.starts_with(agent.as_str()))
}

#[cfg(target_os = "macos")]
fn no_process(held: &Held) -> Result<Unknown> {
    let failed = "cannot tell whether a process uses what is on the list";
    let own = std::process::id().to_string();
    // SAFETY: plain syscall that cannot fail.
    let uid = unsafe { libc::geteuid() }.to_string();
    let output = |cmd: &mut std::process::Command| {
        crate::query_child::QueryChild::output(cmd, &[], Instant::now() + Duration::from_secs(30)).context(failed)
    };
    let open = output(std::process::Command::new("lsof").args(["-nP", "-a", "-u", &uid, "-Fpcfn"]))?;
    ensure!(!open.stdout.is_empty(), failed);
    let (mut pid, mut name, mut how) = (String::new(), String::new(), "has open");
    for line in String::from_utf8_lossy(&open.stdout).lines() {
        match line.split_at_checked(1) {
            Some(("p", rest)) => pid = rest.into(),
            Some(("c", rest)) => name = crate::cli::plain(rest).into_owned(),
            Some(("f", rest)) => how = match rest { "cwd" => "works in", "txt" => "runs from", _ => "has open" },
            Some(("n", rest)) if pid != own && held.has(Path::new(rest)) =>
                bail!("{name} (process {pid}) {how} {}; close it first", crate::cli::plain(rest)),
            _ => {}
        }
    }
    // ps shows the environment behind the command, but not that of the programs of macOS itself.
    let list = output(std::process::Command::new("ps").args(["-U", &uid, "-xEww", "-o", "pid=,command="]))?;
    ensure!(list.status.success(), failed);
    for line in String::from_utf8_lossy(&list.stdout).lines() {
        let (pid, rest) = line.trim_start().split_once(' ').unwrap_or_default();
        let name = Path::new(rest.split(' ').next().unwrap_or_default()).file_name().unwrap_or_default().to_string_lossy();
        for word in rest.split(' ').filter(|_| pid != own) {
            if let Some((var, value)) = word.split_once('=') && HOMES.contains(&var) && !value.is_empty() && held.leads_to(Path::new(value)) {
                bail!("{} (process {pid}) has {}; close it first", crate::cli::plain(&name), crate::cli::plain(word));
            }
        }
    }
    Ok(Unknown::default())
}

/// Tables of `config.toml` that this version ignores.
fn obsolete(config: &Path) -> Vec<&'static str> {
    let Some(table) = fs::read_to_string(config).ok().and_then(|text| text.parse::<toml::Table>().ok()) else { return Vec::new() };
    [("crew", "[crew]"), ("skills", "[skills]"), ("subagents", "[subagents]")].into_iter()
        .filter(|(key, _)| table.contains_key(*key)).map(|(_, shown)| shown).collect()
}

/// The transcripts to delete whose session the agent's own home does not have.
fn only_in_env(paths: &Paths, entries: &[Entry]) -> Result<Vec<(AgentKind, PathBuf)>> {
    let mut only = Vec::new();
    for (agent, home) in [(AgentKind::Claude, "env/claude"), (AgentKind::Codex, "env/codex"), (AgentKind::Agy, "env/agy/.gemini")] {
        let folders = crate::homes::transcripts_in(&paths.data_dir.join(home), agent);
        let old: Vec<_> = entries.iter().filter(|e| e.kind == Kind::File && folders.iter().any(|f| e.path.starts_with(f)))
            .filter_map(|e| Some((session_id(&e.path)?, &e.copies[0]))).collect();
        if old.is_empty() {
            continue;
        }
        let mut native = BTreeSet::new();
        // A transcript folder itself may be a link.
        let mut open: Vec<_> = crate::homes::transcript_folders(paths, agent).iter().filter_map(|f| f.canonicalize().ok()).collect();
        while let Some(folder) = open.pop() {
            for path in children(&folder)? {
                match metadata(&path)? {
                    Some(meta) if meta.is_dir() => open.push(path),
                    Some(meta) if meta.is_file() => native.extend(session_id(&path)),
                    _ => {}
                }
            }
        }
        only.extend(old.into_iter().filter(|(id, _)| !native.contains(id)).map(|(_, copy)| (agent, copy.clone())));
    }
    Ok(only)
}

/// The native session id at the end of a transcript's name.
fn session_id(path: &Path) -> Option<String> {
    let stem = path.file_stem()?.to_str()?;
    let id = stem.get(stem.len().checked_sub(36)?..)?;
    (matches!(path.extension()?.to_str()?, "jsonl" | "db") && crate::adapters::valid_native_id(id)).then(|| id.to_ascii_lowercase())
}

#[cfg(test)]
mod tests;
