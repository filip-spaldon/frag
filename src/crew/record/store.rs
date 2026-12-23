//! Files as frag saw them, and their contents in a bare git repository of frag's own.

use super::{MAX_FILE, store_allowed};
use crate::fs_safe::{read_regular, rename_exclusive, safe_location};
use crate::git::{clear_git_env, run_git};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Contents given to git at once.
const BATCH: usize = 32 * 1024 * 1024;
pub(super) const KEPT: Duration = Duration::from_secs(30 * 24 * 3600);
const GONE: &str = "the snapshot is gone: frag keeps it for 30 days";

pub(super) type State = BTreeMap<PathBuf, Seen>;

/// Why a file is listed by name only.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum Hidden { Secret, Large, Unreadable, Listed, Submodule, Unseen, Missing }

impl Hidden {
    pub fn reason(self) -> &'static str {
        match self {
            Self::Secret => "it may hold a secret, so frag kept no content",
            Self::Large => "it is too large, so frag kept no content",
            Self::Unreadable => "frag cannot read it",
            Self::Listed => "frag kept only its name, size and time",
            Self::Submodule => "files inside this submodule changed",
            Self::Unseen => "frag did not see the file before the change",
            Self::Missing => "its content is not there any more",
        }
    }
}

/// A file at one moment. `oid` is its content; without it the numbers tell whether it changed.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(super) struct Seen {
    pub mode: u32,
    size: u64,
    mtime: i64,
    ino: u64,
    /// Written so shortly before frag looked that a further change could leave the same numbers.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    fresh: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden: Option<Hidden>,
}

impl Seen {
    fn of(meta: &fs::Metadata) -> Self {
        let age = meta.modified().ok().and_then(|time| time.elapsed().ok());
        Self { mode: meta.mode(), size: meta.size(), mtime: meta.mtime() * 1_000_000_000 + meta.mtime_nsec(), ino: meta.ino(),
            fresh: age.is_none_or(|age| age < Duration::from_secs(1)), ..Self::default() }
    }

    pub fn stored(mode: u32, oid: String) -> Self { Self { mode, oid: Some(oid), ..Self::default() } }

    pub fn hidden(mode: u32, hidden: Hidden) -> Self { Self { mode, hidden: Some(hidden), ..Self::default() } }

    fn numbers(&self) -> (u32, u64, i64, u64) { (self.mode, self.size, self.mtime, self.ino) }

    /// Whether these are the numbers of a file that was not written since.
    pub fn is(&self, meta: &fs::Metadata) -> bool { self.numbers() == Self::of(meta).numbers() }

    pub fn is_link(&self) -> bool { self.mode & 0o170000 == 0o120000 }

    pub fn is_submodule(&self) -> bool { self.mode & 0o170000 == 0o160000 }
}

/// The mode git knows for a file, link or submodule.
fn git_mode(mode: u32) -> u32 {
    match mode & 0o170000 {
        kind @ (0o120000 | 0o160000) => kind,
        _ if mode & 0o100 != 0 => 0o100755,
        _ => 0o100644,
    }
}

pub(super) fn same(a: Option<&Seen>, b: Option<&Seen>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => match (&a.oid, &b.oid) {
            (Some(old), Some(new)) => old == new && git_mode(a.mode) == git_mode(b.mode) && a.hidden == b.hidden,
            _ => a.numbers() == b.numbers(),
        },
        (a, b) => a.is_none() && b.is_none(),
    }
}

/// One change for the two sides of a diff.
pub(super) type Pair<'a> = (&'a Path, Option<&'a Seen>, Option<&'a Seen>);

pub(super) struct Lock(fs::File);

impl Drop for Lock {
    fn drop(&mut self) {
        // A child forked meanwhile would keep the lock if closing had to release it.
        unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN); }
    }
}

/// A private repository whose trees start at `root`.
#[derive(Clone)]
pub(super) struct Store { pub dir: PathBuf, pub root: PathBuf, pub objects: Option<PathBuf>, pub format: String, pub private: Vec<PathBuf> }

impl Store {
    fn git(&self, args: &[&str], paths: &[&OsStr], input: Option<&[u8]>) -> Result<Vec<u8>> {
        let mut cmd = Command::new("git");
        clear_git_env(&mut cmd);
        cmd.current_dir("/").env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1").env("GIT_ATTR_NOSYSTEM", "1")
            .env("GIT_NO_LAZY_FETCH", "1").args(["--literal-pathspecs", "-c", "core.compression=1", "-c", "core.quotePath=false",
                "-c", "core.attributesFile=/dev/null", "-c", "gc.auto=0", "-c", "fastimport.unpackLimit=1000000000", "--git-dir"]).arg(&self.dir);
        run_git(cmd, args, paths, input)
    }

    fn ready(&self) -> bool { self.dir.join("HEAD").exists() }

    /// Makes the repository under another name first, so that none is ever half done. Needs the lock.
    fn create(&self) -> Result<()> {
        if self.ready() { return Ok(()); }
        let new = Self { dir: self.dir.with_extension("new"), ..self.clone() };
        if new.dir.exists() { fs::remove_dir_all(&new.dir)?; }
        fs::DirBuilder::new().mode(0o700).create(&new.dir)?;
        new.git(&["init", "--quiet", "--bare", "--template=", &format!("--object-format={}", self.format)], &[], None)?;
        if let Some(objects) = &self.objects {
            let mut line = Vec::new();
            quote(&mut line, objects);
            fs::create_dir_all(new.dir.join("objects/info"))?;
            fs::write(new.dir.join("objects/info/alternates"), line)?;
        }
        fs::rename(&new.dir, &self.dir).with_context(|| format!("{} is no repository", self.dir.display()))
    }

    /// Reads a file or link of at most `max` bytes. The content comes back only if it may be stored.
    pub fn look(&self, path: &Path, meta: &fs::Metadata, max: u64) -> (Seen, Option<Vec<u8>>) {
        let read = if meta.is_symlink() {
            fs::read_link(path).map(|target| (meta.clone(), target.as_os_str().as_bytes().to_vec()))
        } else {
            read_regular(path, max)
        };
        let Ok((meta, bytes)) = read else { return (Seen { hidden: Some(Hidden::Unreadable), ..Seen::of(meta) }, None) };
        let real = path.canonicalize().unwrap_or_else(|_| path.into());
        let hidden = if bytes.len() as u64 > max { Some(Hidden::Large) } else { self.secret(path, &real, &bytes) };
        (Seen { hidden, ..Seen::of(&meta) }, hidden.is_none().then_some(bytes))
    }

    fn secret(&self, path: &Path, real: &Path, bytes: &[u8]) -> Option<Hidden> {
        (!store_allowed(path, real, bytes, &self.private)).then_some(Hidden::Secret)
    }

    /// Notes which sides of some changes cannot be shown. What comes from the user's repository has passed no filter
    /// yet, and a partial clone or a lost snapshot does not have the content.
    pub fn check<'a>(&self, sides: impl Iterator<Item = (&'a Path, &'a mut Seen)>) -> Result<()> {
        let mut sides: Vec<_> = sides.filter(|(_, seen)| seen.oid.is_some() && seen.hidden.is_none() && !seen.is_submodule()).collect();
        if sides.is_empty() { return Ok(()); }
        let _lock = self.lock()?;
        self.create()?;
        let ask = |what: &str, sides: &[(&Path, &mut Seen)]| {
            let oids: String = sides.iter().filter_map(|(_, seen)| seen.oid.as_ref()).map(|oid| format!("{oid}\n")).collect();
            self.git(&["cat-file", what], &[], Some(oids.as_bytes()))
        };
        let sizes = String::from_utf8(ask("--batch-check=%(objectsize)", &sides)?)?;
        for ((_, seen), size) in sides.iter_mut().zip(sizes.lines()) {
            seen.hidden = match size.parse::<u64>() {
                Err(_) => Some(Hidden::Missing),
                Ok(size) => (size > MAX_FILE).then_some(Hidden::Large),
            };
        }
        sides.retain(|(_, seen)| seen.hidden.is_none());
        for sides in sides.chunks_mut(32) {
            let out = ask("--batch=%(objectsize)", sides)?;
            let mut rest = &out[..];
            for (path, seen) in sides {
                let start = 1 + rest.iter().position(|byte| *byte == b'\n').context("git gave no size")?;
                let end = start + std::str::from_utf8(&rest[..start - 1])?.parse::<usize>()?;
                seen.hidden = self.secret(path, path, rest.get(start..end).context("git gave no content")?);
                rest = rest.get(end + 1..).unwrap_or_default();
            }
        }
        Ok(())
    }

    /// Looks at files again; `None` stands for the content limit of files that are only listed. A file with the
    /// numbers it had keeps what is known of it. New contents are stored and stay reachable from `reference`.
    pub fn observe(&self, reference: Option<&str>, files: BTreeMap<PathBuf, Option<u64>>, known: &State)
                   -> Result<Vec<(PathBuf, Option<Seen>)>> {
        let mut out = Vec::with_capacity(files.len());
        let (mut contents, mut size) = (Vec::new(), 0);
        for (path, max) in files {
            let meta = match path.symlink_metadata() {
                Ok(meta) if meta.is_file() || meta.is_symlink() => meta,
                // A file in a folder that was closed is not deleted.
                Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                    out.push((path, Some(Seen::hidden(0, Hidden::Unreadable))));
                    continue;
                }
                _ => { out.push((path, None)); continue; }
            };
            let numbers = Seen::of(&meta);
            let old = known.get(&path).filter(|old| !old.fresh && old.numbers() == numbers.numbers()
                && (max.is_none() || old.hidden != Some(Hidden::Listed)));
            let seen = match (old, max) {
                (Some(old), _) => old.clone(),
                (None, None) => Seen { hidden: Some(Hidden::Listed), ..numbers },
                (None, Some(max)) if meta.is_file() && meta.len() > max => Seen { hidden: Some(Hidden::Large), ..numbers },
                (None, Some(max)) => {
                    let (seen, bytes) = self.look(&path, &meta, max);
                    if let Some(bytes) = bytes {
                        size += bytes.len();
                        contents.push((out.len(), bytes));
                    }
                    seen
                }
            };
            out.push((path, Some(seen)));
            if size > BATCH { self.fill(reference, &mut out, std::mem::take(&mut contents))?; size = 0; }
        }
        self.fill(reference, &mut out, contents)?;
        Ok(out)
    }

    fn fill(&self, reference: Option<&str>, out: &mut [(PathBuf, Option<Seen>)], contents: Vec<(usize, Vec<u8>)>) -> Result<()> {
        let files: Vec<_> = contents.iter().filter_map(|(at, bytes)| {
            let (path, seen) = &out[*at];
            Some((path.as_path(), seen.as_ref()?.mode, bytes.as_slice()))
        }).collect();
        let ids = self.add(reference, &files)?;
        for ((at, _), oid) in contents.iter().zip(ids) {
            if let Some(seen) = &mut out[*at].1 { seen.oid = Some(oid); }
        }
        Ok(())
    }

    /// Stores contents the filter has let through and gives their object ids.
    pub fn add(&self, reference: Option<&str>, files: &[(&Path, u32, &[u8])]) -> Result<Vec<String>> {
        if files.is_empty() { return Ok(Vec::new()); }
        let _lock = self.lock()?;
        self.create()?;
        let mut input = Vec::new();
        for (mark, (_, _, bytes)) in files.iter().enumerate() {
            write!(input, "blob\nmark :{}\ndata {}\n", mark + 1, bytes.len())?;
            input.extend_from_slice(bytes);
            write!(input, "\nget-mark :{}\n", mark + 1)?;
        }
        if let Some(reference) = reference {
            commit(&mut input, reference, self.id(reference).as_deref());
            for (mark, (path, mode, _)) in files.iter().enumerate() { self.entry(&mut input, *mode, &format!(":{}", mark + 1), path); }
        }
        let out = String::from_utf8(self.import(&input)?)?;
        let ids: Vec<_> = out.lines().map(str::to_owned).collect();
        ensure!(ids.len() == files.len(), "git stored {} of {} files", ids.len(), files.len());
        Ok(ids)
    }

    /// Holds other crews back: no new object may be pruned before a ref leads to it.
    pub fn lock(&self) -> Result<Lock> {
        if let Some(folder) = self.dir.parent() { fs::DirBuilder::new().recursive(true).mode(0o700).create(folder)?; }
        let file = fs::OpenOptions::new().create(true).append(true).mode(0o600).open(self.dir.with_extension("lock"))?;
        // SAFETY: the descriptor is open for as long as the call lasts.
        ensure!(unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0, std::io::Error::last_os_error());
        Ok(Lock(file))
    }

    /// Deletes snapshots older than 30 days, and all contents nothing leads to; without `always` only after an old
    /// one. True if contents that were known may be gone.
    pub fn expire(&self, always: bool) -> Result<bool> {
        if !self.ready() { return Ok(true); }
        let _lock = self.lock()?;
        let list = self.git(&["for-each-ref", "--format=%(committerdate:unix) %(refname)"], &[], None)?;
        let limit = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().saturating_sub(KEPT).as_secs();
        let old: String = String::from_utf8_lossy(&list).lines().filter_map(|line| line.split_once(' '))
            .filter(|(time, _)| time.parse::<u64>().is_ok_and(|time| time < limit)).map(|(_, name)| format!("delete {name}\n")).collect();
        if !old.is_empty() { self.git(&["update-ref", "--stdin"], &[], Some(old.as_bytes()))?; }
        if always || !old.is_empty() { self.git(&["prune", "--expire=now"], &[], None)?; }
        Ok(!old.is_empty())
    }

    fn import(&self, input: &[u8]) -> Result<Vec<u8>> {
        self.git(&["fast-import", "--quiet", "--force", "--date-format=raw"], &[], Some(input))
    }

    fn entry(&self, input: &mut Vec<u8>, mode: u32, oid: &str, path: &Path) {
        input.extend_from_slice(format!("M {:o} {oid} ", git_mode(mode)).as_bytes());
        quote(input, path.strip_prefix(&self.root).unwrap_or(path));
    }

    fn id(&self, name: &str) -> Option<String> {
        let id = self.git(&["rev-parse", "--quiet", "--verify", name], &[], None).ok()?;
        String::from_utf8(id).ok().map(|id| id.trim_end().to_owned())
    }

    /// Lets `reference` hold exactly the contents of `known`, without its history. False if one of them is gone.
    pub fn renew(&self, reference: &str, known: &State) -> Result<bool> {
        let _lock = self.lock()?;
        let mut input = Vec::new();
        commit(&mut input, reference, None);
        for (path, seen) in known { if let Some(oid) = &seen.oid { self.entry(&mut input, seen.mode, oid, path); } }
        Ok(self.ready() && self.import(&input).is_ok())
    }

    /// Keeps the two sides of some changes as `<base>/before` and `<base>/after`.
    pub fn save(&self, base: &str, pairs: &[Pair]) -> Result<()> {
        let _lock = self.lock()?;
        self.create()?;
        let mut input = Vec::new();
        for side in ["before", "after"] {
            commit(&mut input, &format!("{base}/{side}"), None);
            for (path, before, after) in pairs {
                let seen = if side == "before" { before } else { after };
                if let Some(seen) = seen && let Some(oid) = &seen.oid { self.entry(&mut input, seen.mode, oid, path); }
            }
        }
        self.import(&input).context(GONE).map(drop)
    }

    /// Lines added and removed per file.
    pub fn counts(&self, base: &str) -> Result<BTreeMap<PathBuf, (u32, u32)>> {
        let out = self.compare(base, &["-z", "--numstat"], None)?;
        Ok(out.split(|byte| *byte == 0).filter_map(|line| {
            let mut fields = line.splitn(3, |byte| *byte == b'\t');
            let mut count = || Some(std::str::from_utf8(fields.next()?).ok()?.parse().unwrap_or(0));
            let counts = (count()?, count()?);
            Some((self.root.join(OsStr::from_bytes(fields.next()?)), counts))
        }).collect())
    }

    /// The unified diff of what `save` kept. Files outside a project have their absolute path.
    pub fn diff(&self, base: &str, path: Option<&Path>) -> Result<String> {
        let absolute = ["--src-prefix=/", "--dst-prefix=/"];
        let options = if self.objects.is_none() { &absolute[..] } else { &[] };
        let out = self.compare(base, &[&["-p", "--no-ext-diff", "--no-textconv"], options].concat(), path)
            .context(GONE)?;
        Ok(String::from_utf8_lossy(&out).into_owned())
    }

    fn compare(&self, base: &str, options: &[&str], path: Option<&Path>) -> Result<Vec<u8>> {
        let (before, after) = (format!("{base}/before"), format!("{base}/after"));
        let path = path.map(|path| path.strip_prefix(&self.root).unwrap_or(path).as_os_str());
        self.git(&[&["diff-tree", "-r", "--no-renames"], options, &[&before, &after, "--"]].concat(), path.as_slice(), None)
    }

    pub fn read(&self, oid: &str) -> Result<Vec<u8>> {
        self.git(&["cat-file", "blob", oid], &[], None).context(GONE)
    }
}

/// The names in git's output with `-z`.
pub(super) fn paths(bytes: &[u8]) -> impl Iterator<Item = &Path> {
    bytes.split(|byte| *byte == 0).filter(|name| !name.is_empty()).map(|name| Path::new(OsStr::from_bytes(name)))
}

fn commit(input: &mut Vec<u8>, reference: &str, parent: Option<&str>) {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let from = parent.map(|id| format!("from {id}\n")).unwrap_or_default();
    input.extend_from_slice(format!("commit {reference}\ncommitter frag <frag> {now} +0000\ndata 0\n{from}").as_bytes());
}

/// A path as git's input formats take it.
fn quote(out: &mut Vec<u8>, path: &Path) {
    out.push(b'"');
    for byte in path.as_os_str().as_bytes() {
        match byte {
            b'\n' => out.extend_from_slice(b"\\n"),
            b'"' | b'\\' => out.extend_from_slice(&[b'\\', *byte]),
            _ => out.push(*byte),
        }
    }
    out.extend_from_slice(b"\"\n");
}

/// Gives a file its old mode and content back, or takes it away if there was none. `verify` must accept the live
/// file twice: in its place before anything is written, and again once nobody else can reach it by its name.
pub(super) fn restore(path: &Path, old: Option<(u32, Vec<u8>)>, mut verify: impl FnMut(&Path) -> Result<()>) -> Result<()> {
    safe_location(path)?;
    verify(path)?;
    let folder = path.parent().context("file has no folder")?;
    if !folder.exists() { fs::DirBuilder::new().recursive(true).mode(0o700).create(folder)?; }
    let replacement = old.map(|(mode, bytes)| -> Result<_> {
        let mut file = tempfile::Builder::new().prefix(".frag-undo-").tempfile_in(folder)?;
        file.write_all(&bytes)?;
        file.as_file().set_permissions(fs::Permissions::from_mode(mode & 0o7777))?;
        file.as_file().sync_all()?;
        Ok(file)
    }).transpose()?;
    let install = || replacement.map(|file| file.persist_noclobber(path)).transpose();
    if path.symlink_metadata().is_err() {
        // It may have gone while the replacement was written.
        verify(path)?;
        return install().map(drop).map_err(Into::into);
    }
    let aside = tempfile::Builder::new().prefix(".frag-displaced-").tempdir_in(folder)?;
    let displaced = aside.path().join("original");
    fs::rename(path, &displaced)?;
    if let Err(error) = verify(&displaced).and_then(|()| install().map(drop).map_err(Into::into)) {
        if let Err(recovery) = rename_exclusive(&displaced, path) {
            let kept = aside.keep();
            return Err(error.context(format!("cannot put the file back ({recovery}); it is in {}", kept.display())));
        }
        return Err(error);
    }
    Ok(())
}
