use super::*;
use std::os::unix::fs::symlink;
use std::process::{Command, Stdio};

const OLD_CREW: &str = "0123456789ab";
const ONLY_IN_ENV: &str = "12345678-1234-1234-1234-123456789abc";
const IN_BOTH: &str = "22345678-1234-1234-1234-123456789abc";

/// A home as earlier versions of frag left it.
struct Fixture {
    dir: tempfile::TempDir,
    paths: Paths,
    hosts: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let paths = Paths::with_home(&root.join("home"));
        // Inside the data folder, where it must never be on the list.
        let hosts = paths.data_dir.join("hosts");
        let f = Self { dir, paths, hosts };
        for name in ["skills/one/SKILL.md", "memory/note.md", "AGENTS.md", "overlays/claude.md", "agents/lint.md", "roles/planner.md",
            "claude/settings.json", "codex/config.toml", "agy/settings.json", "mcp.toml", "mcp.local.toml",
            "workspaces.local.toml", ".git/HEAD", "mine/keep"] {
            f.put(&f.paths.config_dir.join(name));
        }
        fs::write(f.paths.config_dir.join("config.toml"), "[crew]\n[skills.one]\n[memory]\nepisodes_in_config = false\n").unwrap();
        for name in ["env/claude/settings.json", "env-ws/eng/x", "generated/claude/launch.md", "trash/a/manifest.json", "memory/episodes/e.md",
            "quarantine/q.md", "crew-images/s1/1.png", "snapshots/places.git/HEAD", "snapshots/abcabcabcabc/seen.json",
            "snapshots/ffffffffffff.git/HEAD", "workspaces/frag-team/cache", "workspaces/eng/cache", "workspaces/other/cache", "unknown"] {
            f.put(&f.paths.data_dir.join(name));
        }
        f.put(&f.paths.data_dir.join(format!("snapshots/{OLD_CREW}.git/HEAD")));
        for id in [ONLY_IN_ENV, IN_BOTH] {
            f.put(&f.paths.data_dir.join(format!("env/claude/projects/p/{id}.jsonl")));
            f.put(&f.paths.data_dir.join(format!("env/codex/sessions/2026/12/01/rollout-2026-12-01T10-00-00-{id}.jsonl")));
        }
        // The first as an old frag wrote it, the second after a join of this version.
        fs::write(f.paths.data_dir.join(TEAMS), r#"{"frag-team":{"actor":"ann"},"eng":{"joined_at":1,"server_id":"s"}}"#).unwrap();
        for name in [".claude/projects/p/x.txt", ".claude/skills/mine/SKILL.md", ".claude.json", ".codex/config.toml", ".gemini/settings.json",
            ".agents/memory/n.md", ".agents/skills/s/SKILL.md", ".claude-work/settings.json", "notes.txt"] {
            f.put(&f.paths.home.join(name));
        }
        f.put(&f.paths.home.join(format!(".claude/projects/p/{IN_BOTH}.jsonl")));
        f.put(&f.paths.home.join(format!(".codex/archived_sessions/rollout-2026-12-01T10-00-00-{IN_BOTH}.jsonl")));
        // The old agent homes are full of links; none is followed.
        fs::create_dir_all(f.paths.data_dir.join("env/claude/skills")).unwrap();
        symlink(f.paths.config_dir.join("skills/one"), f.paths.data_dir.join("env/claude/skills/one")).unwrap();
        symlink(f.paths.home.join(".claude/skills"), f.paths.data_dir.join("env/claude/native")).unwrap();
        symlink("nowhere", f.paths.data_dir.join("env/codex/broken")).unwrap();
        f.database();
        f
    }

    fn put(&self, path: &Path) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, path.to_str().unwrap()).unwrap();
    }

    /// An old database with its last writes still in the WAL, as a crash leaves it.
    fn database(&self) {
        let live = self.root().join("live.db");
        let conn = rusqlite::Connection::open(&live).unwrap();
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; CREATE TABLE sessions (id TEXT);
            INSERT INTO sessions VALUES ('../../../home/.claude'), (''); PRAGMA user_version=9;").unwrap();
        conn.execute("INSERT INTO sessions VALUES (?1)", [OLD_CREW]).unwrap();
        for suffix in ["", "-wal", "-shm"] {
            fs::copy(format!("{}{suffix}", live.display()), format!("{}{suffix}", self.paths.db.display())).unwrap();
        }
        drop(conn);
        fs::remove_file(live).unwrap();
    }

    fn root(&self) -> PathBuf {
        self.dir.path().canonicalize().unwrap()
    }

    fn backup(&self) -> PathBuf {
        let backup = self.root().join("backup");
        fs::create_dir_all(&backup).unwrap();
        for (from, to) in [(&self.paths.config_dir, "config"), (&self.paths.data_dir, "data")] {
            assert!(Command::new("cp").arg("-a").arg(from).arg(backup.join(to)).status().unwrap().success());
        }
        backup
    }

    fn plan(&self) -> Result<String> {
        let mut out = Vec::new();
        run(&self.paths, &self.hosts, true, None, false, &mut out, || panic!("the plan asked"))?;
        Ok(String::from_utf8(out)?)
    }

    fn reset(&self, backup: &Path, answer: impl FnOnce() -> String) -> Result<String> {
        let mut out = Vec::new();
        run(&self.paths, &self.hosts, false, Some(backup), true, &mut out, || Ok(answer()))?;
        Ok(String::from_utf8(out)?)
    }

    /// Resetting is refused for `why` and changes nothing.
    fn refused(&self, backup: &Path, why: &str) {
        let mut before = tree(&self.root());
        let err = format!("{:#}", self.reset(backup, || "reset".into()).unwrap_err());
        assert!(err.contains(why), "{why}: {err}");
        let mut after = tree(&self.root());
        for files in [&mut before, &mut after] {
            files.retain(|path, _| !path.ends_with("upgrade.lock"));
        }
        assert_same(&before, &after, why);
    }
}

/// Every file, folder and link below `root` with what it holds.
fn tree(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut found = BTreeMap::new();
    let mut open = vec![root.to_path_buf()];
    while let Some(folder) = open.pop() {
        for path in children(&folder).unwrap() {
            let meta = fs::symlink_metadata(&path).unwrap();
            let content = if meta.is_symlink() {
                fs::read_link(&path).unwrap().into_os_string().into_encoded_bytes()
            } else if meta.is_dir() {
                open.push(path.clone());
                Vec::new()
            } else {
                fs::read(&path).unwrap()
            };
            found.insert(path, content);
        }
    }
    found
}

/// Names only the paths that differ.
fn assert_same(before: &BTreeMap<PathBuf, Vec<u8>>, after: &BTreeMap<PathBuf, Vec<u8>>, what: &str) {
    let differ: Vec<_> = before.keys().chain(after.keys()).filter(|path| before.get(*path) != after.get(*path)).collect();
    assert!(differ.is_empty(), "{what}: {differ:?}");
}

#[test]
fn reset_deletes_only_listed_paths() {
    let f = Fixture::new();
    let (config, data) = (&f.paths.config_dir, &f.paths.data_dir);
    let mut gone: Vec<PathBuf> = CONFIG.iter().map(|name| config.join(name)).collect();
    gone.extend(["env", "env-ws", "generated", "workspaces/frag-team", "workspaces/eng", TEAMS].map(|name| data.join(name)));
    gone.push(data.join(format!("snapshots/{OLD_CREW}.git")));

    let plan = f.plan().unwrap();
    let mut listed: Vec<_> = plan.lines().filter_map(|l| l.strip_prefix("delete ")?.split_once("  /")?.1.rsplit_once(" (")).map(|(p, _)| PathBuf::from(format!("/{p}"))).collect();
    listed.sort();
    gone.sort();
    assert_eq!(listed, gone, "{plan}");
    for name in ["trash", "memory", "crew-images", "quarantine", "unknown", "snapshots/places.git", "snapshots/abcabcabcabc", "snapshots/ffffffffffff.git", "workspaces/other"] {
        assert!(plan.lines().any(|l| l.starts_with("left alone") && l.ends_with(&format!(" {}", data.join(name).display()))), "{name}: {plan}");
    }
    assert!(plan.contains("left alone: [crew], [skills]\n") && plan.contains("join): eng, frag-team\n"), "{plan}");

    let backup = f.backup();
    let before = tree(&f.root());
    let out = f.reset(&backup, || "reset".into()).unwrap();
    assert!(out.contains("1 claude sessions are only in env/") && out.contains("1 codex sessions are only in env/"), "{out}");
    assert!(out.contains(&format!("  {}/data/env/claude/projects/p/{ONLY_IN_ENV}.jsonl", backup.display())) && !out.contains(IN_BOTH), "{out}");
    let mut after = tree(&f.root());
    let mut expected = before;
    expected.retain(|path, _| !gone.iter().any(|g| path.starts_with(g)));
    // The database has its own test.
    for files in [&mut after, &mut expected] {
        files.retain(|path, _| path.parent() != Some(data) || !path.file_name().unwrap().to_str().unwrap().starts_with("frag.db"));
    }
    assert!(after.remove(&data.join("upgrade.lock")).is_some());
    assert_same(&expected, &after, "reset");
}

#[test]
fn the_plan_changes_nothing() {
    let f = Fixture::new();
    let before = tree(&f.root());
    let plan = f.plan().unwrap();
    assert!(plan.contains("frag.db as frag.db.v9.<epoch>") && plan.contains("--backup DIR") && !plan.contains("Not possible"), "{plan}");
    assert_same(&before, &tree(&f.root()), "plan");
}

#[test]
fn old_database_is_kept_aside() {
    let f = Fixture::new();
    f.reset(&f.backup(), || "reset".into()).unwrap();
    let kept: Vec<_> = children(&f.paths.data_dir).unwrap().into_iter().filter(|p| p.to_str().unwrap().contains("frag.db")).collect();
    let [kept] = &kept[..] else { panic!("{kept:?}") };
    let epoch = kept.file_name().unwrap().to_str().unwrap().strip_prefix("frag.db.v9.").unwrap();
    assert!(epoch.parse::<i64>().is_ok_and(|secs| (crate::model::now_ms() / 1000 - secs).abs() < 600), "{epoch}");
    let ids = |path: &Path| crate::store::inspect(path).unwrap();
    let (version, sessions) = ids(kept);
    assert!(version == 9 && sessions.contains(&OLD_CREW.to_string()), "{sessions:?}");
    drop(crate::store::Store::open(&f.paths.db).unwrap());
    assert_eq!(ids(&f.paths.db), (crate::store::SCHEMA_VERSION, Vec::new()));
}

#[test]
fn reset_refuses() {
    let f = Fixture::new();
    let backup = f.backup();
    let before = tree(&f.root());
    let refused = |backup: Option<&Path>, terminal: bool| {
        let err = run(&f.paths, &f.hosts, false, backup, terminal, &mut Vec::new(), || panic!("asked")).unwrap_err();
        assert_same(&before, &tree(&f.root()), "refused");
        format!("{err:#}")
    };
    assert!(refused(None, true).contains("--backup DIR"));
    assert!(refused(Some(&backup), false).contains("terminal"));
    assert!(refused(Some(&f.root().join("none")), true).contains("opening the backup"));
    for word in ["", "y", "Reset", "reset "] {
        assert!(f.reset(&backup, || word.into()).unwrap_err().to_string().contains("nothing was changed"));
    }
    assert_same(&before, &tree(&f.root()), "another word");

    // The backup: one that is above or in what goes, a missing file, another content, another link, a link to the original.
    f.refused(f.paths.data_dir.parent().unwrap(), "protected place");
    f.refused(&f.paths.data_dir.join("env"), "protected");
    let copy = backup.join("data/generated/claude/launch.md");
    let content = fs::read(&copy).unwrap();
    fs::remove_file(&copy).unwrap();
    f.refused(&backup, "backup/data/generated/claude/launch.md");
    fs::write(&copy, vec![b'x'; content.len()]).unwrap();
    f.refused(&backup, "backup/data/generated/claude/launch.md");
    fs::remove_file(&copy).unwrap();
    symlink(f.paths.data_dir.join("generated/claude/launch.md"), &copy).unwrap();
    f.refused(&backup, "backup/data/generated/claude/launch.md");
    fs::remove_file(&copy).unwrap();
    fs::hard_link(f.paths.data_dir.join("generated/claude/launch.md"), &copy).unwrap();
    f.refused(&backup, "backup/data/generated/claude/launch.md");
    fs::remove_file(&copy).unwrap();
    fs::write(&copy, content).unwrap();
    let link = backup.join("data/env/codex/broken");
    fs::remove_file(&link).unwrap();
    symlink("elsewhere", &link).unwrap();
    f.refused(&backup, "backup/data/env/codex/broken");
    fs::remove_file(&link).unwrap();
    symlink("nowhere", &link).unwrap();

    // A skill of an agent that is a link into the old shared layer is in use.
    let used = f.paths.home.join(".agents/skills/one");
    symlink(f.paths.config_dir.join("skills/one"), &used).unwrap();
    f.refused(&backup, "in use or protected");
    fs::remove_file(used).unwrap();
    // As is an old agent home that the environment still names.
    let env = Paths::with_home(&f.paths.home).with_agent_root(AgentKind::Claude, f.paths.data_dir.join("env/claude"));
    assert!(Plan::build(&env, None).unwrap_err().to_string().contains("in use or protected"));

    let (pid, start_ticks) = crate::host::own_process().unwrap();
    let host = crate::host::HostInfo {
        id: "a1".into(), kind: crate::host::HostKind::Crew, pid, start_ticks, session: Some(OLD_CREW.into()), link: None, agent: None,
        native: None, cwd: f.paths.home.clone(), title: "my crew".into(), started_at: 1, attached: false, schema: 10, state: crate::host::RunState::Idle,
    };
    fs::create_dir_all(&f.hosts).unwrap();
    let state = f.hosts.join("a1.json");
    fs::write(&state, serde_json::to_vec(&host).unwrap()).unwrap();
    f.refused(&backup, "'my crew' is running");
    let plan = f.plan().unwrap();
    assert!(plan.contains("Not possible now: 'my crew' is running"), "{plan}");
    assert!(plan.lines().any(|l| l.starts_with("left alone") && l.ends_with(f.hosts.to_str().unwrap())), "{plan}");
    fs::write(&state, "{}").unwrap();
    f.refused(&backup, "cannot tell");
    fs::remove_dir_all(&f.hosts).unwrap();
    // A host that is just starting has no state file yet, only the lock.
    let starting = crate::host::upgrade_guard(&f.paths.data_dir).unwrap();
    f.refused(&backup, "host or a database upgrade is running");
    drop(starting);
    fs::remove_file(f.paths.data_dir.join("upgrade.lock")).unwrap();

    let mut other = Command::new("sh").args(["-c", "exec 3<\"$1\"; echo ready; read stop", "sh"]).arg(&f.paths.db)
        .stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    other.stdout.as_mut().unwrap().read_exact(&mut [0; 6]).unwrap();
    f.refused(&backup, "frag.db open");
    drop(other.stdin.take());
    other.wait().unwrap();
    assert_same(&before, &tree(&f.root()), "at the end");
    f.reset(&backup, || "reset".into()).unwrap();
}

#[test]
fn a_change_while_it_asks_stops_the_reset() {
    let f = Fixture::new();
    let backup = f.backup();
    let new = f.paths.data_dir.join("env/claude/projects/p/new.jsonl");
    let err = f.reset(&backup, || { f.put(&new); "reset".into() }).unwrap_err();
    assert!(format!("{err:#}").contains("p/new.jsonl"), "{err:#}");
    fs::remove_file(&new).unwrap();
    // The same bytes again are still another file than the one that was shown.
    let skill = f.paths.config_dir.join("skills/one/SKILL.md");
    let err = f.reset(&backup, || { f.put(&skill); "reset".into() }).unwrap_err();
    assert!(err.to_string().contains("something changed"), "{err:#}");
    assert!(skill.exists() && f.paths.db.exists() && f.paths.data_dir.join("env-ws/eng/x").exists());

    // Later than the last check: the new file and its folder stay.
    let plan = Plan::build(&f.paths, Some(&backup)).unwrap();
    f.put(&new);
    fs::write(&skill, "mine").unwrap();
    let failed: Vec<_> = plan.entries.iter().filter(|e| e.remove().is_err()).map(|e| e.path.clone()).collect();
    assert!(failed.contains(&skill) && failed.contains(&new.parent().unwrap().to_path_buf()), "{failed:?}");
    assert!(new.exists() && fs::read_to_string(&skill).unwrap() == "mine");
}

#[test]
fn a_symlinked_frag_folder_is_not_followed() {
    let f = Fixture::new();
    let backup = f.backup();
    let (env, outside) = (f.paths.data_dir.join("env"), f.root().join("outside"));
    // A listed folder.
    fs::rename(&env, &outside).unwrap();
    symlink(&outside, &env).unwrap();
    assert!(f.plan().unwrap_err().to_string().contains("env is a link"));
    f.refused(&backup, "env is a link");
    // A folder on the way to a listed one.
    fs::remove_file(&env).unwrap();
    let workspaces = f.paths.data_dir.join("workspaces");
    fs::rename(&workspaces, f.root().join("outside2")).unwrap();
    symlink(f.root().join("outside2"), &workspaces).unwrap();
    f.refused(&backup, "is a link or lies behind one");
    // frag's own folder.
    let (config, dotfiles) = (&f.paths.config_dir, f.root().join("dotfiles"));
    fs::rename(config, &dotfiles).unwrap();
    symlink(&dotfiles, config).unwrap();
    f.refused(&backup, "frag is a link");

    // A folder that becomes a link after the last check.
    let f = Fixture::new();
    let plan = Plan::build(&f.paths, None).unwrap();
    let (skills, moved) = (f.paths.config_dir.join("skills"), f.root().join("moved"));
    fs::rename(&skills, &moved).unwrap();
    symlink(&moved, &skills).unwrap();
    for entry in plan.entries.iter().filter(|e| e.path.starts_with(&skills)) {
        assert!(entry.remove().is_err());
    }
    assert!(moved.join("one/SKILL.md").exists());
}

#[test]
fn mounts_and_locked_folders_are_no_place_to_delete() {
    #[cfg(target_os = "linux")]
    assert!(mounts().unwrap().contains(&PathBuf::from("/proc")));
    let f = Fixture::new();
    let (backup, env) = (f.backup(), f.paths.data_dir.join("env"));
    let guard = |mount: PathBuf| Guard { protected: Vec::new(), mounts: vec![mount] };
    let list = |guard: Guard| Plan::default().list(&f.paths.data_dir, "data", Path::new("env"), &guard);
    list(guard(f.root())).unwrap();
    for mount in [env.clone(), env.join("claude/projects")] {
        assert!(list(guard(mount)).unwrap_err().to_string().contains("mounted"));
    }
    let locked = env.join("claude/projects");
    fs::set_permissions(&locked, std::os::unix::fs::PermissionsExt::from_mode(0o555)).unwrap();
    f.refused(&backup, "write-protected");
    fs::set_permissions(&locked, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
}

#[test]
fn a_second_run_finishes_after_a_stop() {
    let f = Fixture::new();
    let backup = f.backup();
    let count = Plan::build(&f.paths, None).unwrap().entries.len();
    for stop in [1, count / 2, count - 1] {
        let plan = Plan::build(&f.paths, Some(&backup)).unwrap();
        let already = count - plan.entries.len();
        for entry in &plan.entries[..stop - already] {
            entry.remove().unwrap();
        }
    }
    f.reset(&backup, || "reset".into()).unwrap();
    assert!(!f.paths.db.exists() && !f.paths.data_dir.join(format!("snapshots/{OLD_CREW}.git")).exists());
    let again = f.reset(&backup, || panic!("nothing to ask")).unwrap();
    assert!(again.contains("Nothing to reset."), "{again}");
}
