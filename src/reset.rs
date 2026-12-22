//! `frag reset` (SPEC §18): sets the database aside and deletes what earlier versions left in frag's own
//! folders. Only the names below, and names that frag's own records give, are ever deleted.

use crate::config::Paths;
use crate::fs_safe::{rename_exclusive, safe_location};
use crate::model::AgentKind;
use anyhow::{Context, Result, bail, ensure};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, IsTerminal, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};

/// In the config folder: the shared layer of earlier versions, which no agent gets any more.
const CONFIG: [&str; 11] =
    ["memory", "skills", "AGENTS.md", "overlays", "agents", "roles", "claude", "codex", "agy", "mcp.toml", "mcp.local.toml"];
/// In the data folder: the agent homes of earlier versions and launch files.
const DATA: [&str; 3] = ["env", "env-ws", "generated"];
/// What this machine knows of its teams. It counts what the database already has, so it goes with it.
const TEAMS: &str = "workspaces-state.json";
/// The sidecars first: a stop between two renames leaves the main file, which is complete, at its place.
const DATABASE: [&str; 3] = ["frag.db-wal", "frag.db-shm", "frag.db"];

pub fn cmd(plan: bool, backup: Option<&Path>) -> Result<()> {
    let paths = Paths::from_env()?;
    let hosts = crate::host::dir_path(&paths.data_dir);
    let (stdin, mut stdout) = (io::stdin(), io::stdout());
    let terminal = stdin.is_terminal() && stdout.is_terminal();
    run(&paths, &hosts, plan, backup, terminal, &mut stdout, || {
        let mut answer = String::new();
        stdin.read_line(&mut answer)?;
        Ok(answer.trim_end_matches(['\r', '\n']).to_string())
    })
}

fn run(
    paths: &Paths, hosts: &Path, plan: bool, backup: Option<&Path>, terminal: bool, out: &mut impl Write,
    answer: impl FnOnce() -> Result<String>,
) -> Result<()> {
    if plan {
        let plan = Plan::build(paths, None)?;
        plan.print(Path::new("DIR"), out)?;
        writeln!(out, "\n--backup DIR has to hold a copy of all that is deleted: {} as DIR/config, {} as DIR/data.",
            shown(&paths.config_dir), shown(&paths.data_dir))?;
        if let Err(why) = plan.in_use(hosts) {
            writeln!(out, "Not possible now: {why:#}")?;
        }
        return Ok(());
    }
    let backup = backup.context("frag reset needs --backup DIR; frag reset --plan shows what it has to hold")?;
    ensure!(terminal, "frag reset asks before it deletes: run it in a terminal");
    let backup = backup.canonicalize().with_context(|| format!("opening the backup {}", shown(backup)))?;
    fs::read_dir(&backup).with_context(|| format!("reading the backup {}", shown(&backup)))?;
    let checked = || -> Result<Plan> {
        let plan = Plan::build(paths, Some(&backup))?;
        plan.in_use(hosts)?;
        plan.verify(&backup)?;
        Ok(plan)
    };

    let plan = checked()?;
    plan.print(&backup, out)?;
    if plan.entries.is_empty() && plan.database.is_none() {
        writeln!(out, "Nothing to reset.")?;
        return Ok(());
    }
    write!(out, "\nThis deletes the paths above for good. Type reset to go on: ")?;
    out.flush()?;
    ensure!(answer()? == "reset", "nothing was changed");

    // No host starts and no other reset runs from here on.
    let _lock = metadata(&paths.data_dir)?.map(|_| crate::host::reset_lock(&paths.data_dir)).transpose()?;
    ensure!(checked()?.same(&plan), "something changed meanwhile; nothing was deleted, look at the list again");
    let held = plan.database.as_ref().map(|db| db.hold(&paths.db)).transpose()?;
    for entry in &plan.entries {
        entry.remove().context("the reset stopped half way; run it again with the same backup")?;
    }
    // Last: a second run after a stop still finds in it which snapshots are old.
    if let Some(db) = &plan.database {
        writeln!(out, "The old database is {}.", shown(&db.set_aside(&paths.data_dir)?))?;
    }
    drop(held);
    writeln!(out, "Done. Next: frag setup")?;
    Ok(())
}

#[derive(Debug, PartialEq)]
enum Kind {
    Folder,
    File,
    /// Deleted as a link, never followed.
    Link(PathBuf),
}

/// Device, inode, size and time of the last change.
type Stamp = (u64, u64, u64, i64, i64);

fn stamp(m: &Metadata) -> Stamp {
    (m.dev(), m.ino(), m.len(), m.ctime(), m.ctime_nsec())
}

/// One file, folder or link to delete; a folder comes after what is in it.
#[derive(Debug, PartialEq)]
struct Entry {
    path: PathBuf,
    /// Its place in the backup.
    copy: PathBuf,
    kind: Kind,
    stamp: Stamp,
}

impl Entry {
    /// Deletes exactly what was checked. What came into a folder since then keeps the folder.
    fn remove(&self) -> Result<()> {
        use std::os::fd::AsRawFd;
        let folder = open_folder(self.path.parent().context("path without a folder")?)?;
        let now = fs::symlink_metadata(&self.path).with_context(|| format!("reading {}", shown(&self.path)))?;
        let same = match self.kind {
            // Its size and time change with what was deleted in it.
            Kind::Folder => now.is_dir() && (now.dev(), now.ino()) == (self.stamp.0, self.stamp.1),
            _ => stamp(&now) == self.stamp,
        };
        ensure!(same, "{} changed", shown(&self.path));
        let name = c_name(self.path.file_name().context("path without a name")?)?;
        let flags = if self.kind == Kind::Folder { libc::AT_REMOVEDIR } else { 0 };
        // SAFETY: an open folder and a C string that both live over the call.
        if unsafe { libc::unlinkat(folder.as_raw_fd(), name.as_ptr(), flags) } != 0 {
            return Err(io::Error::last_os_error()).with_context(|| format!("deleting {}", shown(&self.path)));
        }
        Ok(())
    }
}

fn c_name(name: &std::ffi::OsStr) -> Result<std::ffi::CString> {
    Ok(std::ffi::CString::new(std::os::unix::ffi::OsStrExt::as_bytes(name))?)
}

/// Opens an absolute folder part by part, so that no link on the way can lead elsewhere.
fn open_folder(path: &Path) -> Result<File> {
    use std::os::fd::{AsRawFd, FromRawFd};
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

#[derive(Debug, PartialEq)]
struct Database {
    version: i64,
    bytes: u64,
    files: Vec<(PathBuf, Stamp)>,
}

impl Database {
    /// Writes the WAL into the main file and keeps everyone else out until the result is dropped.
    fn hold(&self, path: &Path) -> Result<rusqlite::Connection> {
        use rusqlite::OpenFlags;
        let conn = rusqlite::Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW)?;
        conn.busy_timeout(std::time::Duration::ZERO)?;
        // Leaving WAL mode is a full checkpoint that needs the database for itself.
        let mode: String = conn.query_row("PRAGMA journal_mode=DELETE", [], |r| r.get(0)).context("frag.db is in use")?;
        ensure!(mode == "delete", "frag.db is in use");
        conn.execute_batch("BEGIN EXCLUSIVE").context("frag.db is in use")?;
        no_other_process(&self.files)?;
        Ok(conn)
    }

    fn set_aside(&self, data: &Path) -> Result<PathBuf> {
        let epoch = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs();
        let kept = data.join(format!("frag.db.v{}.{epoch}", self.version));
        for name in DATABASE {
            let from = data.join(name);
            if metadata(&from)?.is_some() {
                let to = data.join(name.replacen("frag.db", &format!("frag.db.v{}.{epoch}", self.version), 1));
                rename_exclusive(&from, &to).with_context(|| format!("moving {} to {}", shown(&from), shown(&to)))?;
            }
        }
        File::open(data)?.sync_all()?;
        Ok(kept)
    }
}

/// One line of the list: a name and all that is in it.
#[derive(Debug, PartialEq)]
struct Listed {
    path: PathBuf,
    files: usize,
    bytes: u64,
}

#[derive(Debug, Default)]
struct Plan {
    listed: Vec<Listed>,
    entries: Vec<Entry>,
    database: Option<Database>,
    left: Vec<PathBuf>,
    obsolete: Vec<&'static str>,
    teams: Vec<String>,
    /// Transcripts of sessions that only the old agent homes have, as places in the backup.
    sessions: Vec<(AgentKind, PathBuf)>,
}

impl Plan {
    fn build(paths: &Paths, backup: Option<&Path>) -> Result<Self> {
        let (config, data) = (&paths.config_dir, &paths.data_dir);
        let guard = Guard { protected: protected(paths, backup)?, mounts: mounts()? };
        for root in [config, data] {
            safe_location(root).with_context(|| format!("{} is a link or not a folder", shown(root)))?;
            ensure!(!guard.protected.iter().any(|p| root.starts_with(p)), "{} lies in a protected place", shown(root));
        }
        ensure!(!overlap(config, data), "frag's config and data folders lie in each other");
        let mut plan = Plan::default();
        for name in CONFIG {
            plan.list(config, "config", Path::new(name), &guard)?;
        }
        for name in DATA {
            plan.list(data, "data", Path::new(name), &guard)?;
        }
        if let Some(sessions) = plan.read_database(paths)? {
            // The crews of earlier versions; the present ones use other names.
            for id in sessions.iter().filter(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric())) {
                plan.list(data, "data", &Path::new("snapshots").join(format!("{id}.git")), &guard)?;
            }
        }
        if metadata(&data.join(TEAMS))?.is_some() {
            let teams: BTreeMap<String, serde_json::Value> = serde_json::from_reader(open_file(&data.join(TEAMS))?)
                .with_context(|| format!("reading {}", shown(&data.join(TEAMS))))?;
            for team in teams.into_keys() {
                let one = matches!(Path::new(&team).components().collect::<Vec<_>>()[..], [Component::Normal(part)] if part == team.as_str());
                ensure!(one, "{} names a team {team:?}", shown(&data.join(TEAMS)));
                plan.list(data, "data", &Path::new("workspaces").join(&team), &guard)?;
                plan.teams.push(team);
            }
            // After the caches: a second run after a stop still knows their names.
            plan.list(data, "data", Path::new(TEAMS), &guard)?;
        }
        for folder in [config.clone(), data.clone(), data.join("snapshots"), data.join("workspaces")] {
            if metadata(&folder)?.is_some_and(|m| m.is_dir()) {
                plan.left.extend(children(&folder)?.into_iter().filter(|path| {
                    let partly = ["snapshots", "workspaces"].iter().any(|name| *path == data.join(name));
                    !plan.listed.iter().any(|l| l.path == *path) && !DATABASE.iter().any(|name| *path == data.join(name))
                        && !(partly && path.is_dir() && !path.is_symlink())
                }));
            }
        }
        plan.obsolete = obsolete(&config.join("config.toml"));
        plan.sessions = only_in_env(paths, &plan.entries)?;
        Ok(plan)
    }

    /// Adds `root/name` with all that is in it.
    fn list(&mut self, root: &Path, area: &str, name: &Path, guard: &Guard) -> Result<()> {
        let path = root.join(name);
        safe_location(&path).with_context(|| format!("{} is a link or lies behind one", shown(&path)))?;
        let Some(meta) = metadata(&path)? else { return Ok(()) };
        if let Some(place) = guard.protected.iter().find(|place| overlap(place, &path)) {
            bail!("{} is on the list, but {} is in use or protected", shown(&path), shown(place));
        }
        if let Some(mount) = guard.mounts.iter().find(|mount| mount.starts_with(&path)) {
            bail!("another file system is mounted at {}", shown(mount));
        }
        let before = self.entries.len();
        self.collect(path.clone(), Path::new(area).join(name), meta.dev())?;
        let files = self.entries[before..].iter().filter(|e| e.kind != Kind::Folder);
        self.listed.push(Listed { path, files: files.clone().count(), bytes: files.map(|e| e.stamp.2).sum() });
        Ok(())
    }

    fn collect(&mut self, path: PathBuf, copy: PathBuf, device: u64) -> Result<()> {
        let meta = fs::symlink_metadata(&path).with_context(|| format!("reading {}", shown(&path)))?;
        ensure!(meta.dev() == device, "{} is on another file system", shown(&path));
        let kind = if meta.is_dir() {
            ensure!(meta.mode() & 0o300 == 0o300, "{} is write-protected (chmod u+wx)", shown(&path));
            for child in children(&path)? {
                let copy = copy.join(child.file_name().context("path without a name")?);
                self.collect(child, copy, device)?;
            }
            Kind::Folder
        } else if meta.is_symlink() {
            Kind::Link(fs::read_link(&path)?)
        } else {
            ensure!(meta.is_file(), "{} is no file, folder or link", shown(&path));
            Kind::File
        };
        self.entries.push(Entry { path, copy, kind, stamp: stamp(&meta) });
        Ok(())
    }

    /// Fills in the database and returns the ids of its sessions.
    fn read_database(&mut self, paths: &Paths) -> Result<Option<Vec<String>>> {
        let mut files = Vec::new();
        for name in DATABASE {
            let path = paths.data_dir.join(name);
            if let Some(meta) = metadata(&path)? {
                ensure!(meta.is_file(), "{} is not a regular file", shown(&path));
                files.push((path, stamp(&meta)));
            }
        }
        if files.is_empty() {
            return Ok(None);
        }
        ensure!(files.iter().any(|(path, _)| *path == paths.db), "{} is there without frag.db; it may hold history", shown(&files[0].0));
        let (version, sessions) = crate::store::inspect(&paths.db)?;
        self.database = Some(Database { version, bytes: files.iter().map(|(_, stamp)| stamp.2).sum(), files });
        Ok(Some(sessions))
    }

    fn same(&self, other: &Plan) -> bool {
        self.entries == other.entries && self.database == other.database && self.sessions == other.sessions
    }

    fn in_use(&self, hosts: &Path) -> Result<()> {
        crate::host::none_running(hosts)?;
        self.database.as_ref().map_or(Ok(()), |db| no_other_process(&db.files))
    }

    /// Every file to delete must be in the backup, byte for byte.
    fn verify(&self, backup: &Path) -> Result<()> {
        let mut missing = Vec::new();
        for entry in &self.entries {
            let copy = backup.join(&entry.copy);
            let saved = match &entry.kind {
                Kind::Folder => true,
                Kind::Link(target) => fs::read_link(&copy).is_ok_and(|saved| saved == *target),
                Kind::File => same_content(&entry.path, &copy)?,
            };
            if !saved {
                missing.push(format!("  {}", shown(&copy)));
            }
        }
        let count = missing.len();
        missing.truncate(5);
        ensure!(count == 0, "nothing was deleted: {count} files are missing in the backup or differ, the first of them:\n{}", missing.join("\n"));
        Ok(())
    }

    fn print(&self, backup: &Path, out: &mut impl Write) -> Result<()> {
        for Listed { path, files, bytes } in &self.listed {
            writeln!(out, "delete     {:>10}  {} ({files} files)", size(*bytes), shown(path))?;
        }
        if let Some(db) = &self.database {
            let path = db.files.last().map(|(path, _)| shown(path)).unwrap_or_default();
            writeln!(out, "set aside  {:>10}  {path} as frag.db.v{}.<epoch>", size(db.bytes), db.version)?;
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
            let sessions: Vec<_> = self.sessions.iter().filter(|(a, _)| *a == agent).collect();
            if !sessions.is_empty() {
                writeln!(out, "{} {agent} sessions are only in env/, their backup:", sessions.len())?;
            }
            for (_, copy) in sessions {
                writeln!(out, "  {}", shown(&backup.join(copy)))?;
            }
        }
        Ok(())
    }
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

struct Guard {
    protected: Vec<PathBuf>,
    mounts: Vec<PathBuf>,
}

/// The agents' homes, `~/.agents` and the backup, where they really are, and what links in them lead to: a
/// skill or the rules of an agent may be a link into frag's old folders.
fn protected(paths: &Paths, backup: Option<&Path>) -> Result<Vec<PathBuf>> {
    let mut homes: Vec<PathBuf> = [".agents", ".claude", ".claude.json", ".codex", ".gemini"].map(|name| paths.home.join(name)).into();
    homes.extend(AgentKind::ALL.map(|agent| paths.agent_root(agent).to_path_buf()));
    // The homes of further accounts.
    homes.extend(children(&paths.home)?.into_iter().filter(|path| {
        path.file_name().and_then(|n| n.to_str()).is_some_and(|n| [".claude-", ".codex-", ".gemini-"].iter().any(|p| n.starts_with(p)))
    }));
    let mut places = homes.clone();
    for home in homes {
        links(&home, 2, &mut places)?;
    }
    places.extend(backup.map(Path::to_path_buf));
    Ok(places)
}

/// Where `path`, if it is a link, and the links in it down to `depth` lead to.
fn links(path: &Path, depth: usize, found: &mut Vec<PathBuf>) -> Result<()> {
    let Some(meta) = metadata(path)? else { return Ok(()) };
    if meta.is_symlink() {
        // A link to nothing protects nothing.
        let Ok(real) = path.canonicalize() else { return Ok(()) };
        found.push(real.clone());
        return if depth > 0 && real.is_dir() { links(&real, depth, found) } else { Ok(()) };
    }
    if meta.is_dir() && depth > 0 {
        for child in children(path)? {
            links(&child, depth - 1, found)?;
        }
    }
    Ok(())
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

/// The system lets nobody look into other users' processes and a few of the user's own (systemd, ssh-agent). They
/// are passed over unless they are a frag: `Database::hold` still notices whoever uses the database.
#[cfg(target_os = "linux")]
fn no_other_process(files: &[(PathBuf, Stamp)]) -> Result<()> {
    let unknown = "cannot tell whether another process has frag.db open";
    let own = std::process::id();
    ensure!(Path::new("/proc/self/fd").is_dir(), "{unknown}: no /proc");
    for process in children(Path::new("/proc")).context(unknown)? {
        let Some(pid) = process.file_name().and_then(|n| n.to_str()?.parse::<u32>().ok()).filter(|pid| *pid != own) else { continue };
        let name = || fs::read_to_string(process.join("comm")).unwrap_or_default().trim().to_string();
        let has_it = || -> io::Result<bool> {
            for fd in fs::read_dir(process.join("fd"))? {
                let meta = match fs::metadata(fd?.path()) {
                    // Closed meanwhile.
                    Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                    meta => meta?,
                };
                if files.iter().any(|(_, stamp)| (stamp.0, stamp.1) == (meta.dev(), meta.ino())) {
                    return Ok(true);
                }
            }
            Ok(false)
        };
        match has_it() {
            Ok(false) => {}
            Ok(true) => bail!("{} (process {pid}) has frag.db open; close it first", crate::cli::plain(&name())),
            // It ended meanwhile.
            Err(e) if e.kind() == io::ErrorKind::NotFound || e.raw_os_error() == Some(libc::ESRCH) => {}
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied && name() != "frag" => {}
            Err(e) => return Err(e).with_context(|| format!("{unknown}: {} (process {pid})", crate::cli::plain(&name()))),
        }
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn no_other_process(files: &[(PathBuf, Stamp)]) -> Result<()> {
    use std::time::{Duration, Instant};
    let unknown = "cannot tell whether another process has frag.db open";
    let mut lsof = std::process::Command::new("lsof");
    lsof.args(["-nP", "-Fp", "--"]).args(files.iter().map(|(path, _)| path));
    let out = crate::query_child::QueryChild::output(&mut lsof, &[], Instant::now() + Duration::from_secs(20)).context(unknown)?;
    let own = format!("p{}", std::process::id());
    let text = String::from_utf8_lossy(&out.stdout);
    if let Some(pid) = text.lines().find(|line| line.starts_with('p') && **line != own) {
        bail!("process {} has frag.db open; close it first", &pid[1..]);
    }
    // lsof ends with 1 when nobody has one of the files open, and says why when it could not look.
    ensure!(matches!(out.status.code(), Some(0 | 1)) && out.stderr.is_empty(), unknown);
    Ok(())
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
            .filter_map(|e| Some((session_id(&e.path)?, &e.copy))).collect();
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
