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
    assert!(out.contains(&format!("their backup: {}/data/env/claude/projects/p\n", backup.display())) && !out.contains(ONLY_IN_ENV) && !out.contains(IN_BOTH), "{out}");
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
    let [kept, _, _] = &kept[..] else { panic!("{kept:?}") };
    let epoch = kept.file_name().unwrap().to_str().unwrap().strip_prefix("frag.db.v9.").unwrap();
    assert!(epoch.parse::<i64>().is_ok_and(|secs| (crate::model::now_ms() / 1000 - secs).abs() < 600), "{epoch}");
    let ids = |path: &Path| crate::store::inspect(path, None).unwrap();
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
        native: None, cwd: f.paths.home.clone(), title: "my crew".into(), started_at: 1, attached: false, socket: None, schema: 10, state: crate::host::RunState::Idle,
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
    f.refused(&backup, "has open");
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
}

#[test]
fn mounts_and_locked_folders_are_no_place_to_delete() {
    #[cfg(target_os = "linux")]
    assert!(mounts().unwrap().contains(&PathBuf::from("/proc")));
    let f = Fixture::new();
    let (backup, env) = (f.backup(), f.paths.data_dir.join("env"));
    let guard = |mount: PathBuf| Guard { mounts: vec![mount], ..Guard::new(&f.paths, None).unwrap() };
    let list = |guard: Guard| List::default().add(&areas(&f.paths)[1], None, Path::new("env"), &guard);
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
fn only_an_answer_to_the_question_counts() {
    let (mut master, mut slave) = (0, 0);
    // SAFETY: two valid places for the descriptors, which get one owner each.
    let (mut master, slave) = unsafe {
        assert_eq!(libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut()), 0);
        (File::from_raw_fd(master), File::from_raw_fd(slave))
    };
    master.write_all(b"reset\n").unwrap();
    forget_typed(slave.as_fd()).unwrap();
    master.write_all(b"no\n").unwrap();
    let mut answer = String::new();
    io::BufRead::read_line(&mut io::BufReader::new(slave), &mut answer).unwrap();
    assert_eq!(answer, "no\n");
    assert!(["frag", "claude", "codex", "codex-linux-san", "agy"].iter().all(|name| is_agent(name)) && !is_agent("systemd"));
}

fn at(hook: impl FnMut(&str) -> Result<()> + 'static) {
    AT.set(Some(Box::new(hook)));
}

/// What a reset left aside: the files in `reset-<epoch>` below `root`.
fn aside(root: &Path) -> Vec<PathBuf> {
    let folders = children(root).unwrap().into_iter().filter(|p| p.file_name().unwrap().to_str().unwrap().starts_with("reset-"));
    folders.flat_map(|folder| tree(&folder).into_keys().filter(|p| !p.symlink_metadata().unwrap().is_dir()).collect::<Vec<_>>()).collect()
}

/// A shell that runs `script` in `folder` and then lives until its input ends.
fn shell_in(folder: &Path, script: &str) -> std::process::Child {
    let mut child = Command::new("sh").args(["-c", &format!("cd \"$1\"; {script}\ncd /; echo ready; read stop"), "sh"]).arg(folder)
        .stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    child.stdout.as_mut().unwrap().read_exact(&mut [0; 6]).unwrap();
    child
}

#[test]
fn who_opens_the_database_meanwhile_stops_the_reset() {
    // Before the first rename; then before the main file is renamed, which is the third step: once only the file that
    // was there, once also a new WAL at the old name, once a WAL that nobody has open.
    for (step, nth, script, back) in [("checked", 1, "exec 3<>frag.db", true), ("database", 1, "exec 3<>frag.db", true), ("database", 3, "exec 3<>frag.db", true),
        ("database", 3, "exec 3<>frag.db 4>frag.db-wal", false), ("database", 3, "echo late > frag.db-wal", false)] {
        let f = Fixture::new();
        let (backup, data) = (f.backup(), f.paths.data_dir.clone());
        let mut before = tree(&f.root());
        let child = std::rc::Rc::new(std::cell::RefCell::new(None));
        let (slot, place, mut seen) = (child.clone(), data.clone(), 0);
        at(move |name| {
            assert!(crate::host::reset_lock(&place).is_err(), "a new frag could start at {name}");
            assert!(name != "move", "a folder is moved before the database is safe");
            seen += usize::from(name == step);
            if name == step && seen == nth {
                *slot.borrow_mut() = Some(shell_in(&place, script));
            }
            Ok(())
        });
        let case = format!("{step} {nth} {script}");
        let result = f.reset(&backup, || "reset".into());
        AT.set(None);
        let mut child = child.take().unwrap();
        let mut after = tree(&f.root());
        let err = format!("{:#}", result.expect_err(&case));
        assert!(!script.starts_with("exec") || err.contains(&format!("sh (process {}) has open", child.id())), "{case}: {err}");
        assert!(err.contains("frag.db"), "{case}: {err}");
        after.remove(&data.join("upgrade.lock"));
        if !back {
            assert!(after.remove(&data.join("frag.db-wal")).is_some() && err.contains("/frag.db.v9."), "{case}: {err}");
            for suffix in ["", "-wal", "-shm"] {
                let kept = after.keys().find(|p| p.to_str().unwrap().contains("/frag.db.v9.") && p.to_str().unwrap().trim_end_matches(suffix).ends_with(|c: char| c.is_ascii_digit())
                    && p.to_str().unwrap().ends_with(suffix)).unwrap().clone();
                assert!(after.remove(&kept) == before.remove(&data.join(format!("frag.db{suffix}"))), "{case} {suffix}");
            }
            after.retain(|path, _| !path.to_str().unwrap().contains("/reset-"));
        }
        assert_same(&before, &after, &case);
        drop(child.stdin.take());
        child.wait().unwrap();
        // SQLite deletes its WAL when the last program closes the database.
        if !back {
            fs::remove_file(data.join("frag.db-wal")).unwrap();
        }
        f.reset(&backup, || "reset".into()).unwrap();
        assert!(!data.join("env").exists() && !data.join(format!("snapshots/{OLD_CREW}.git")).exists() && aside(&data).is_empty(), "{case}");
        assert_eq!(children(&data).unwrap().iter().filter(|p| p.to_str().unwrap().contains("/frag.db")).count(), 3, "{case}");
    }
}

/// The old database that a stop left under its new name is still in use there.
#[test]
fn a_database_set_aside_by_a_stopped_run_is_still_watched() {
    let f = Fixture::new();
    let backup = f.backup();
    at(|name| if name == "move" { bail!("stopped here") } else { Ok(()) });
    f.reset(&backup, || "reset".into()).unwrap_err();
    AT.set(None);
    let kept = children(&f.paths.data_dir).unwrap().into_iter().find(|p| p.to_str().unwrap().contains("/frag.db.v9.")).unwrap();
    while_running(Command::new("sh").env("DB", kept), "exec 3<>\"$DB\"", || f.refused(&backup, "sh (process "));
    f.reset(&backup, || "reset".into()).unwrap();
}

#[test]
fn links_behind_a_linked_skills_folder_count() {
    let f = Fixture::new();
    let (skills, dot) = (f.paths.home.join(".claude/skills"), f.paths.home.join("dot"));
    fs::remove_dir_all(&skills).unwrap();
    fs::create_dir(&dot).unwrap();
    symlink(&dot, &skills).unwrap();
    symlink(f.paths.config_dir.join("skills/one"), dot.join("one")).unwrap();
    f.refused(&f.backup(), dot.join("one").to_str().unwrap());
    // Nobody can use what lies in a closed folder.
    fs::set_permissions(&dot, std::os::unix::fs::PermissionsExt::from_mode(0o000)).unwrap();
    let plan = f.plan();
    fs::set_permissions(&dot, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
    plan.unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn processes_of_others_are_only_counted() {
    let hidden = fs::read_dir("/proc/1/fd").is_err();
    let plan = Fixture::new().plan().unwrap();
    assert_eq!(plan.lines().filter(|line| line.contains("processes of other users")).count(), usize::from(hidden), "{plan}");
    let (mut unknown, mut out) = (Unknown::default(), Vec::new());
    for (program, own) in [("sshd", false), ("codex", false), ("cron", false), ("systemd", true)] {
        unknown.add(program, format!("{program} (process 7)"), own);
    }
    unknown.print(&mut out).unwrap();
    assert_eq!(String::from_utf8(out).unwrap(), "The system lets nobody look into these processes: codex (process 7) of another user, systemd (process 7)
Nor into 2 processes of other users.\n");
}

/// Runs `then` while a shell that ran `script` lives.
fn while_running(shell: &mut Command, script: &str, then: impl FnOnce()) {
    let mut child = shell.args(["-c", &format!("{script}\necho ready; read stop")]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    child.stdout.as_mut().unwrap().read_exact(&mut [0; 6]).unwrap();
    then();
    drop(child.stdin.take());
    child.wait().unwrap();
}

#[test]
fn a_process_in_a_listed_place_stops_the_reset() {
    let f = Fixture::new();
    let env = f.paths.data_dir.join("env");
    symlink(&f.paths.data_dir, f.root().join("alias")).unwrap();
    let backup = f.backup();
    let log = env.join(format!("codex/sessions/2026/12/01/rollout-2026-12-01T10-00-00-{ONLY_IN_ENV}.jsonl"));
    let sh = || Command::new("sh");
    let refused = || {
        f.refused(&backup, "sh (process ");
        // The sh of macOS calls itself bash.
        let plan = f.plan().unwrap();
        assert!(plan.contains("Not possible now: ") && plan.contains("sh (process "), "{plan}");
    };
    while_running(sh().env("LOG", &log), "exec 3>>\"$LOG\"", refused);
    while_running(sh().current_dir(env.join("claude")), "", refused);
    // macOS shows nobody the environment of its own programs, such as sh.
    let homes = [("CLAUDE_CONFIG_DIR", env.join("claude")), ("CODEX_HOME", f.root().join("alias/env/codex")), ("HOME", env.join("agy"))];
    for (var, place) in homes.into_iter().filter(|_| cfg!(target_os = "linux")) {
        while_running(sh().env(var, place), "", refused);
    }
    // One that comes between the last check and the renames is found before anything is deleted.
    let (data, before) = (f.paths.data_dir.clone(), tree(&env).len());
    let child = std::rc::Rc::new(std::cell::RefCell::new(None));
    let slot = child.clone();
    at(move |name| {
        if name == "move" && slot.borrow().is_none() {
            *slot.borrow_mut() = Some(Command::new("sleep").arg("60").current_dir(data.join("env/claude")).spawn()?);
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        Ok(())
    });
    let err = format!("{:#}", f.reset(&backup, || "reset".into()).unwrap_err());
    AT.set(None);
    let mut child = child.take().unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(err.contains("run it again") && err.contains("sleep (process "), "{err}");
    let moved = children(&f.paths.data_dir).unwrap().into_iter().find(|p| p.to_str().unwrap().contains("/reset-")).unwrap();
    assert_eq!(tree(&moved.join("env")).len(), before);
    f.reset(&backup, || "reset".into()).unwrap();
    assert!(!moved.exists());
}

#[test]
fn the_wal_is_set_aside_as_it_is() {
    for broken in [false, true] {
        let f = Fixture::new();
        let wal = f.paths.data_dir.join("frag.db-wal");
        if broken {
            let mut bytes = fs::read(&wal).unwrap();
            let middle = bytes.len() / 2;
            bytes[middle] ^= 0xff;
            fs::write(&wal, bytes).unwrap();
        } else {
            fs::write(&f.paths.db, "").unwrap();
        }
        fs::write(f.paths.data_dir.join("frag.db-journal"), "journal").unwrap();
        let before = tree(&f.root());
        f.plan().unwrap();
        assert_same(&before, &tree(&f.root()), "plan");
        f.reset(&f.backup(), || "reset".into()).unwrap();
        let after = tree(&f.paths.data_dir);
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let kept: Vec<_> = after.iter().filter(|(p, _)| p.to_str().unwrap().contains("/frag.db.v")
                && p.to_str().unwrap().rsplit_once('.').unwrap().1.trim_start_matches(|c: char| c.is_ascii_digit()) == suffix).collect();
            assert_eq!(kept.len(), 1, "{suffix}");
            assert!(*kept[0].1 == before[&f.paths.data_dir.join(format!("frag.db{suffix}"))], "{suffix} {broken}");
        }
        assert!(!f.paths.db.exists());
    }
}

#[test]
fn a_backup_that_leads_back_is_none() {
    let f = Fixture::new();
    fs::create_dir(f.paths.data_dir.join("generated/empty")).unwrap();
    let backup = f.backup();
    for name in ["env/claude/skills", "generated/empty"] {
        let copy = backup.join("data").join(name);
        let aside = f.root().join("aside");
        fs::rename(&copy, &aside).unwrap();
        f.refused(&backup, name);
        symlink(f.paths.data_dir.join(name), &copy).unwrap();
        f.refused(&backup, name);
        fs::remove_file(&copy).unwrap();
        fs::rename(&aside, &copy).unwrap();
    }
    f.reset(&backup, || "reset".into()).unwrap();
}

#[test]
fn an_active_home_is_known_under_any_spelling() {
    let f = Fixture::new();
    symlink(&f.paths.data_dir, f.root().join("alias")).unwrap();
    fs::create_dir(f.root().join("x")).unwrap();
    for home in [f.root().join("alias/env/claude"), f.root().join("x/../home/.local/share/frag/env/claude"), f.root().join("alias/env")] {
        let paths = Paths::with_home(&f.paths.home).with_agent_root(AgentKind::Claude, home.clone());
        let err = format!("{:#}", run(&paths, &f.hosts, true, None, false, &mut Vec::new(), || panic!("asked")).unwrap_err());
        assert!(err.contains("in use or protected"), "{home:?}: {err}");
    }
    let mut paths = Paths::with_home(&f.paths.home);
    paths.home = "home".into();
    let err = run(&paths, &f.hosts, true, None, false, &mut Vec::new(), || panic!("asked")).unwrap_err();
    assert!(err.to_string().contains("HOME"), "{err:#}");
}

#[test]
fn what_the_backup_does_not_have_stays() {
    let f = Fixture::new();
    let backup = f.backup();
    let env = f.paths.data_dir.join("env/claude");
    let skills = f.paths.config_dir.join("skills");
    let (place, linked, outside) = (env.clone(), skills.clone(), f.root().join("outside"));
    let target = outside.clone();
    // Later than the last check: a new version of a file, a new file, and a folder that becomes a link.
    at(move |name| {
        if name == "checked" {
            fs::write(place.join("new"), "second version")?;
            fs::rename(place.join("new"), place.join("settings.json"))?;
            fs::write(place.join("projects/p/new.jsonl"), "new")?;
            fs::rename(&linked, &target)?;
            symlink(&target, &linked)?;
        }
        Ok(())
    });
    let out = f.reset(&backup, || "reset".into()).unwrap();
    AT.set(None);
    let kept = [aside(&f.paths.config_dir), aside(&f.paths.data_dir)].concat();
    assert_eq!(kept.len(), 3, "{kept:?}");
    for path in &kept {
        assert!(out.contains(path.to_str().unwrap()), "{path:?}: {out}");
    }
    let settings = kept.iter().find(|p| p.ends_with("env/claude/settings.json")).unwrap();
    assert!(fs::read(settings).unwrap() == b"second version" && outside.join("one/SKILL.md").exists());
    assert!(!env.exists() && !f.paths.db.exists() && skills.symlink_metadata().is_err());

    // Another run has nothing to ask, but names them; it takes them once the backup has them, also as a copy of today.
    let again = f.reset(&backup, || panic!("nothing to ask")).unwrap();
    assert!(again.contains(settings.to_str().unwrap()) && again.contains("Nothing to reset."), "{again}");
    fs::copy(settings, backup.join("data/env/claude/settings.json")).unwrap();
    let today = backup.join("data").join(kept[1].strip_prefix(&f.paths.data_dir).unwrap());
    f.put(&today);
    fs::copy(&kept[1], &today).unwrap();
    f.reset(&backup, || "reset".into()).unwrap();
    assert!(aside(&f.paths.data_dir).is_empty() && aside(&f.paths.config_dir).len() == 1);
}

#[test]
fn hard_links_go_in_one_run() {
    let f = Fixture::new();
    let one = f.paths.data_dir.join("env/claude/settings.json");
    for n in 0..4 {
        fs::hard_link(&one, f.paths.data_dir.join(format!("env/claude/link{n}"))).unwrap();
    }
    f.reset(&f.backup(), || "reset".into()).unwrap();
    assert!(!f.paths.data_dir.join("env").exists() && aside(&f.paths.data_dir).is_empty());
}

#[test]
fn sockets_and_pipes_are_named_and_go() {
    let f = Fixture::new();
    let backup = f.backup();
    let (socket, pipe) = (f.paths.data_dir.join("env/s.sock"), f.paths.data_dir.join("env/codex/pipe"));
    drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
    assert!(Command::new("mkfifo").arg(&pipe).status().unwrap().success());
    let out = f.reset(&backup, || "reset".into()).unwrap();
    assert!(out.contains(socket.to_str().unwrap()) && out.contains(pipe.to_str().unwrap()), "{out}");
    assert!(!f.paths.data_dir.join("env").exists() && aside(&f.paths.data_dir).is_empty());
}

#[test]
fn links_deep_in_the_homes_count() {
    for (link, target) in [
        (".claude/projects/-home-u-app/memory", "memory"),
        (".agents/skills/foo/SKILL.md", "skills/one/SKILL.md"),
        (".codex/a/b/c/d/e/rules.md", "AGENTS.md"),
    ] {
        let f = Fixture::new();
        let link = f.paths.home.join(link);
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        symlink(f.paths.config_dir.join(target), &link).unwrap();
        f.refused(&f.backup(), link.to_str().unwrap());
    }
}

#[test]
fn links_in_a_circle_and_up_end() {
    let f = Fixture::new();
    let far = f.root().join("far/a/b/c");
    fs::create_dir_all(&far).unwrap();
    symlink(f.root().join("far"), far.join("again")).unwrap();
    symlink(f.root().join("far"), f.paths.home.join(".claude/skills/mine/far")).unwrap();
    symlink("loop", f.paths.home.join(".codex/loop")).unwrap();
    f.plan().unwrap();
    // Also what lies deep behind a link is in use.
    symlink(f.paths.config_dir.join("memory"), far.join("memory")).unwrap();
    f.refused(&f.backup(), far.join("memory").to_str().unwrap());
}

#[test]
fn without_a_whole_look_nothing_is_deleted() {
    let f = Fixture::new();
    let home = f.paths.home.join(".claude");
    let look = |limit| links(vec![home.clone()], HashSet::new(), limit);
    assert!(look(Duration::from_secs(30)).is_ok());
    // Folders that never end, as in /proc: more than there is time for.
    let far = f.root().join("far");
    for n in 0..200 { fs::create_dir_all(far.join(format!("{n}/a/b/c"))).unwrap(); }
    symlink(&far, home.join("far")).unwrap();
    let at = Mutex::new(PathBuf::new());
    assert!(follow(std::slice::from_ref(&home), HashSet::new(), Instant::now(), &at).unwrap().is_none());
    let err = look(Duration::ZERO).err().unwrap().to_string();
    assert!(err.contains("nothing is deleted") && err.contains("until after the reset"), "{err}");
}

#[test]
fn a_refusal_names_the_link_and_the_folder() {
    let f = Fixture::new();
    let up = f.paths.home.join(".claude/up");
    symlink(f.root(), &up).unwrap();
    f.refused(&f.backup(), up.to_str().unwrap());
    fs::remove_file(up).unwrap();
    let locked = f.paths.home.join(".claude/locked");
    fs::create_dir(&locked).unwrap();
    fs::set_permissions(&locked, std::os::unix::fs::PermissionsExt::from_mode(0o000)).unwrap();
    let err = format!("{:#}", f.plan().unwrap_err());
    fs::set_permissions(&locked, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
    assert!(err.contains("links") && err.contains(locked.to_str().unwrap()), "{err}");
}

/// Stops at every rename and at some of the deletions; the next run always ends as one that was never stopped.
#[test]
fn a_run_after_a_stop_ends_the_same() {
    let names = |f: &Fixture| -> Vec<String> {
        let digits = |p: &Path| p.strip_prefix(f.root()).unwrap().to_str().unwrap().split("v9.").map(|s| s.trim_start_matches(|c: char| c.is_ascii_digit())).collect();
        tree(&f.root()).into_keys().map(|p| digits(&p)).collect()
    };
    let mut ends: Vec<Vec<String>> = Vec::new();
    for stop in (0..26).chain((26..).step_by(11)) {
        let f = Fixture::new();
        let backup = f.backup();
        let (mut left, reached) = (stop, std::rc::Rc::new(std::cell::Cell::new(false)));
        let flag = reached.clone();
        at(move |_| {
            left -= 1;
            flag.set(left < 0);
            ensure!(left >= 0, "stopped here");
            Ok(())
        });
        let first = f.reset(&backup, || "reset".into());
        AT.set(None);
        if reached.get() {
            let err = format!("{:#}", first.unwrap_err());
            assert!(err.contains("run it again") && err.contains("stopped here"), "{stop}: {err}");
            f.reset(&backup, || "reset".into()).unwrap();
        } else {
            first.unwrap();
        }
        let kept: Vec<_> = children(&f.paths.data_dir).unwrap().into_iter().filter(|p| p.to_str().unwrap().contains("/frag.db")).collect();
        assert!(kept.len() == 3 && kept.iter().all(|p| p.to_str().unwrap().starts_with(kept[0].to_str().unwrap())), "{stop}: {kept:?}");
        ends.push(names(&f));
        assert_eq!(ends.first(), ends.last(), "{stop}");
        if !reached.get() {
            assert!(stop > 40);
            break;
        }
    }
}
