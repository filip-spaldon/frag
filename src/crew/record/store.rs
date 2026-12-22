//! Files as frag saw them, and their contents in a bare git repository of frag's own.

use super::store_allowed;
use crate::fs_safe::{rename_exclusive, safe_location};
use crate::git::{clear_git_env, run_git};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs;
use std::io::{Read, Write};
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
            Self::Missing => "git does not have its content here",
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

    /// An entry of a git tree. A name that is never stored is not shown either.
    pub fn in_git(path: &Path, mode: u32, oid: &str) -> Option<Self> {
        let hidden = (!store_allowed(path, path, b"")).then_some(Hidden::Secret);
        (mode != 0).then(|| Self { hidden, ..Self::stored(mode, oid.into()) })
    }

    pub fn stored(mode: u32, oid: String) -> Self { Self { mode, oid: Some(oid), ..Self::default() } }

    pub fn hidden(mode: u32, hidden: Hidden) -> Self { Self { mode, hidden: Some(hidden), ..Self::default() } }

    fn numbers(&self) -> (u32, u64, i64, u64) { (self.mode, self.size, self.mtime, self.ino) }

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

/// Reads a file or link of at most `max` bytes. The content comes back only if it may be stored.
fn look(path: &Path, meta: &fs::Metadata, max: u64) -> (Seen, Option<Vec<u8>>) {
    let mut seen = Seen::of(meta);
    let read = if meta.is_symlink() {
        fs::read_link(path).map(|target| target.as_os_str().as_bytes().to_vec())
    } else {
        let mut bytes = Vec::new();
        fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path)
            .and_then(|file| { seen = Seen::of(&file.metadata()?); file.take(max + 1).read_to_end(&mut bytes) }).map(|_| bytes)
    };
    seen.hidden = match &read {
        Err(_) => Some(Hidden::Unreadable),
        Ok(bytes) if bytes.len() as u64 > max => Some(Hidden::Large),
        Ok(bytes) => (!store_allowed(path, &path.canonicalize().unwrap_or_else(|_| path.into()), bytes)).then_some(Hidden::Secret),
    };
    let bytes = read.ok().filter(|_| seen.hidden.is_none());
    (seen, bytes)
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
pub(super) struct Store { pub dir: PathBuf, pub root: PathBuf, pub objects: Option<PathBuf>, pub format: String }

impl Store {
    fn git(&self, args: &[&str], paths: &[&OsStr], input: Option<&[u8]>) -> Result<Vec<u8>> {
        let mut cmd = Command::new("git");
        clear_git_env(&mut cmd);
        cmd.current_dir("/").env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1").env("GIT_ATTR_NOSYSTEM", "1")
            .env("GIT_NO_LAZY_FETCH", "1").args(["--literal-pathspecs", "-c", "core.compression=1", "-c", "core.quotePath=false",
                "-c", "core.attributesFile=/dev/null", "-c", "gc.auto=0", "-c", "fastimport.unpackLimit=1000000000", "--git-dir"]).arg(&self.dir);
        run_git(cmd, args, paths, input)
    }

    fn create(&self) -> Result<()> {
        if self.dir.exists() { return Ok(()); }
        fs::DirBuilder::new().recursive(true).mode(0o700).create(&self.dir)?;
        self.git(&["init", "--quiet", "--bare", "--template=", &format!("--object-format={}", self.format)], &[], None)?;
        if let Some(objects) = &self.objects {
            let mut line = objects.as_os_str().as_bytes().to_vec();
            line.push(b'\n');
            fs::create_dir_all(self.dir.join("objects/info"))?;
            fs::write(self.dir.join("objects/info/alternates"), line)?;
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
            let Some(meta) = path.symlink_metadata().ok().filter(|meta| meta.is_file() || meta.is_symlink()) else {
                out.push((path, None));
                continue;
            };
            let numbers = Seen::of(&meta);
            let old = known.get(&path).filter(|old| !old.fresh && old.numbers() == numbers.numbers()
                && (max.is_none() || old.hidden != Some(Hidden::Listed)));
            let seen = match (old, max) {
                (Some(old), _) => old.clone(),
                (None, None) => Seen { hidden: Some(Hidden::Listed), ..numbers },
                (None, Some(max)) if meta.is_file() && meta.len() > max => Seen { hidden: Some(Hidden::Large), ..numbers },
                (None, Some(max)) => {
                    let (seen, bytes) = look(&path, &meta, max);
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
        if !self.dir.exists() { return Ok(true); }
        let _lock = self.lock()?;
        let list = self.git(&["for-each-ref", "--format=%(committerdate:unix) %(refname)"], &[], None)?;
        let limit = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().saturating_sub(KEPT).as_secs();
        let old: String = String::from_utf8_lossy(&list).lines().filter_map(|line| line.split_once(' '))
            .filter(|(time, _)| time.parse::<u64>().is_ok_and(|time| time < limit)).map(|(_, name)| format!("delete {name}\n")).collect();
        if !old.is_empty() { self.git(&["update-ref", "--stdin"], &[], Some(old.as_bytes()))?; }
        if always || !old.is_empty() { self.git(&["prune", "--expire=now"], &[], None)?; }
        Ok(!old.is_empty())
    }

    /// Which of some objects neither frag nor the user's repository has, as in a partial clone.
    pub fn missing(&self, oids: &[&str]) -> Result<BTreeSet<String>> {
        if oids.is_empty() { return Ok(BTreeSet::new()); }
        let _lock = self.lock()?;
        self.create()?;
        let out = self.git(&["cat-file", "--batch-check=%(objectname)"], &[], Some((oids.join("\n") + "\n").as_bytes()))?;
        Ok(String::from_utf8_lossy(&out).lines().filter_map(|line| line.strip_suffix(" missing")).map(str::to_owned).collect())
    }

    fn import(&self, input: &[u8]) -> Result<Vec<u8>> {
        self.git(&["fast-import", "--quiet", "--force", "--date-format=raw"], &[], Some(input))
    }

    fn entry(&self, input: &mut Vec<u8>, mode: u32, oid: &str, path: &Path) {
        input.extend_from_slice(format!("M {:o} {oid} ", git_mode(mode)).as_bytes());
        self.name(input, path);
    }

    fn name(&self, input: &mut Vec<u8>, path: &Path) {
        input.push(b'"');
        for byte in path.strip_prefix(&self.root).unwrap_or(path).as_os_str().as_bytes() {
            match byte {
                b'\n' => input.extend_from_slice(b"\\n"),
                b'"' | b'\\' => input.extend_from_slice(&[b'\\', *byte]),
                _ => input.push(*byte),
            }
        }
        input.extend_from_slice(b"\"\n");
    }

    fn id(&self, name: &str) -> Option<String> {
        let id = self.git(&["rev-parse", "--quiet", "--verify", name], &[], None).ok()?;
        String::from_utf8(id).ok().map(|id| id.trim_end().to_owned())
    }

    /// Lets `reference` hold only the contents of `known`, without its history. False if it is gone.
    pub fn renew(&self, reference: &str, known: &State) -> Result<bool> {
        let _lock = self.lock()?;
        let Some(tree) = self.dir.exists().then(|| self.id(&format!("{reference}^{{tree}}"))).flatten() else { return Ok(false) };
        let mut input = Vec::new();
        commit(&mut input, reference, None);
        writeln!(input, "M 040000 {tree} \"\"")?;
        for path in paths(&self.git(&["ls-tree", "-r", "-z", "--name-only", &tree], &[], None)?).map(|path| self.root.join(path)) {
            if known.get(&path).is_none_or(|seen| seen.oid.is_none()) {
                input.extend_from_slice(b"D ");
                self.name(&mut input, &path);
            }
        }
        self.import(&input)?;
        Ok(true)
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

/// Gives a file its old mode and content back, or takes it away if there was none. `verify` must accept the live
/// file twice: in its place, and again once nobody else can reach it by its name.
pub(super) fn restore(path: &Path, old: Option<(u32, Vec<u8>)>, mut verify: impl FnMut(&Path) -> Result<()>) -> Result<()> {
    safe_location(path)?;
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
    verify(path)?;
    if path.symlink_metadata().is_err() { return install().map(drop).map_err(Into::into); }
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
