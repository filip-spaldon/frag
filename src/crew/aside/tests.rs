use super::*;
use crate::crew::{db::{Entry, Kind}, def::CrewDef, driver::mock::{Agents, Step, done}, runner::Runner};
use tempfile::tempdir;

fn fixture() -> Result<(tempfile::TempDir, Paths, Store, String, Agents)> {
    let dir = tempdir()?;
    let paths = Paths::with_home(dir.path());
    paths.ensure()?;
    let runner = Runner::create(Store::open(&paths.db)?, &paths, CrewDef::built_in(), "default", None, dir.path())?;
    let agents = Agents::new(&paths.db);
    Ok((dir, paths.clone(), Store::open(&paths.db)?, runner.session().into(), agents))
}

#[test]
fn old_database_queue_read_policy_and_resume() -> Result<()> {
    let (_dir, paths, store, session, agents) = fixture()?;
    let conn = &store.conn;
    conn.execute_batch("DROP TABLE aside_messages; DROP TABLE asides")?;
    assert!(list(conn, &session)?.is_empty());
    assert!(!store.is_crew_native(AgentKind::Claude, "other")?);
    assert!(!installed(conn)?);
    let mut cfg = Config::default();
    std::fs::create_dir_all(&paths.config_dir)?;
    std::fs::write(paths.config_dir.join("config.toml"), "[memory]\nredact_patterns=['XYZ-[0-9]+']\n")?;
    db::event(conn, &session, Entry::new(Kind::User, "original goal XYZ-123"))?;
    db::event(conn, &session, Entry::new(Kind::Said, "checking store").role("executor"))?;
    let tables = ["crews", "crew_events", "crew_inbox", "crew_jobs", "crew_roles", "crew_native_sessions"];
    for table in tables { conn.execute_batch(&format!("CREATE TEMP TABLE saved_{table} AS SELECT * FROM {table}"))?; }
    let id = enqueue(&store, &session, None, "why?", &cfg)?;
    enqueue(&store, &session, Some(id), "how? @store.js", &cfg)?;
    std::fs::write(paths.home.join("store.js"), "private file contents")?;
    let agent = list(conn, &session)?[0].agent;
    assert_eq!(agent, CrewDef::built_in().roles[COORDINATOR].agent);
    agents.turn("btw", [Step::Ask(policy::OwnedKind::Edit(vec![paths.home.join("x")]), vec![done("oops")]), done("first")]);
    agents.turn("btw", [done("second")]);
    work(&store, &paths, id, Duration::ZERO, |role| {
        assert_ne!(role.session, session);
        assert_eq!(role.def.access, Access::Read);
        assert!(role.prompt.chars().count() <= 900);
        let servers = driver::RoleServers { program: "/stub".into() }.stdio(&role);
        assert!(servers.get("frag-crew").is_none());
        assert!(servers["frag"]["env"].get("FRAG_CREW").is_none());
        assert!(servers["frag"]["env"].get("FRAG_ROLE").is_none());
        agents.start(role)
    })?;
    assert!(matches!(agents.world().decisions.as_slice(), [Decision::Deny { .. }]));
    assert_eq!(agents.world().started.len(), 1);
    let native = "mock-btw-1";
    assert!(store.is_crew_native(agent, native)?);
    db::event(conn, &session, Entry::new(Kind::Answer, "new finding").role(COORDINATOR))?;
    cfg.btw = Some(Settings { agent: AgentKind::Agy, model: "model".into(), effort: "high".into() });
    enqueue(&store, &session, Some(id), "next?", &cfg)?;
    agents.turn("btw", [done("third")]);
    work(&store, &paths, id, Duration::ZERO, |role| agents.start(role))?;
    let sent = agents.sent("btw");
    assert!(sent[0].contains("original goal") && sent[0].contains("checking store") && sent[0].contains("<frag-note>"));
    assert!(!sent[0].contains("XYZ-123"));
    assert!(!sent[1].contains("original goal"));
    assert!(sent[1].contains("Paths the user named") && sent[1].contains("/store.js"));
    assert!(!sent[1].contains("private file contents"));
    assert!(sent[2].contains("new finding") && !sent[2].contains("checking store"));
    assert_eq!(agents.world().started[1].resume.as_deref(), Some(native));
    assert_eq!(agents.world().started[1].def.agent, agent);
    let texts = messages(conn, id)?.into_iter().map(|m| m.text).collect::<Vec<_>>();
    assert_eq!(texts, ["why?", "first", "how? @store.js", "second", "next?", "third"]);
    assert_eq!(conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))?, 10);
    for table in tables {
        let filter = if table == "crew_events" { " WHERE text != 'new finding'" } else { "" };
        for (a, b) in [(table, &format!("saved_{table}")[..]), (&format!("saved_{table}")[..], table)] {
            let sql = format!("SELECT count(*) FROM (SELECT * FROM {a}{filter} EXCEPT SELECT * FROM {b}{filter})");
            assert_eq!(conn.query_row(&sql, [], |r| r.get::<_, i64>(0))?, 0, "{table}");
        }
    }
    let another = enqueue(&store, &session, None, "different", &cfg)?;
    assert_eq!(list(conn, &session)?[0].id, another);
    assert_eq!(list(conn, &session)?[0].agent, AgentKind::Agy);
    Ok(())
}

/// Nobody can be asked here: what only shows something runs, and an agent that ends at a refusal is told to go on.
#[test]
fn it_looks_around_and_goes_on_after_a_refusal() -> Result<()> {
    use driver::mock::command;
    let (_dir, paths, store, session, agents) = fixture()?;
    let conn = &store.conn;
    std::fs::create_dir_all(paths.home.join("other"))?;
    std::fs::write(paths.home.join("other/Cargo.toml"), "")?;
    let mut cfg = Config::default();
    cfg.btw = Some(Settings { agent: AgentKind::Agy, model: "model".into(), effort: "high".into() });
    let id = enqueue(&store, &session, None, "could it be rewritten?", &cfg)?;
    let other = paths.home.join("other");
    let look = format!("ls -la {0} && for d in {0}*; do [ -d \"$d\" ] && echo \"=== $d ===\" && ls \"$d\" && [ -f \"$d/Cargo.toml\" ] && cat \"$d/Cargo.toml\"; done", other.display());
    agents.turn("btw", [Step::Ask(command(&look), vec![Step::Ask(command("touch x"), vec![done("oops")])])]);
    agents.turn("btw", [done("It could.")]);
    work(&store, &paths, id, Duration::ZERO, |role| agents.start(role))?;
    assert!(matches!(agents.world().decisions.as_slice(), [Decision::Allow, Decision::Deny { .. }]), "{:?}", agents.world().decisions);
    assert_eq!(messages(conn, id)?.last().unwrap().text, "It could.");
    assert!(agents.sent("btw")[1].contains(super::super::prompts::AFTER_REFUSAL));

    // One that wants nothing else gave no answer, and frag's own words are none.
    enqueue(&store, &session, Some(id), "and now?", &cfg)?;
    for _ in 0..=super::super::prompts::REFUSALS { agents.turn("btw", [Step::Ask(command("sudo ls"), vec![done("oops")])]); }
    work(&store, &paths, id, Duration::ZERO, |role| agents.start(role))?;
    let last = messages(conn, id)?.pop().unwrap();
    assert_eq!((last.text.as_str(), last.state.as_str()), ("and now?", "failed"));
    assert!(last.error.contains("btw only reads"), "{}", last.error);
    Ok(())
}

#[test]
fn competing_workers_and_interrupted_answer() -> Result<()> {
    let (_dir, paths, store, session, agents) = fixture()?;
    let id = enqueue(&store, &session, None, "test", &Config::default())?;
    let other = Store::open(&paths.db)?;
    agents.turn("btw", [done("only once")]);
    work(&store, &paths, id, Duration::ZERO, |role| {
        work(&other, &paths, id, Duration::ZERO, |_| panic!("second owner"))?;
        recover(&other, &paths, id)?;
        assert_eq!(messages(&other.conn, id)?[0].state, "running");
        agents.start(role)
    })?;
    assert_eq!(messages(&store.conn, id)?.len(), 2);
    enqueue(&store, &session, Some(id), "lost", &Config::default())?;
    store.conn.execute("UPDATE aside_messages SET state='running' WHERE state='waiting'", [])?;
    recover(&other, &paths, id)?;
    let lost = messages(&store.conn, id)?.pop().unwrap();
    assert_eq!(lost.state, "failed");
    assert!(!lost.error.is_empty());
    Ok(())
}

#[test]
fn separate_processes_one_answer_then_crash() -> Result<()> {
    const WORKER: &str = "FRAG_TEST_BTW";
    if let Some(id) = std::env::var_os(WORKER) {
        let paths = Paths::from_env()?;
        let _guard = crate::host::upgrade_guard(&paths.data_dir)?;
        let store = Store::open(&paths.db)?;
        return work(&store, &paths, id.to_string_lossy().parse()?, Duration::ZERO, driver::start);
    }
    let (_dir, paths, store, session, _) = fixture()?;
    let root = &paths.home;
    let stub = root.join("claude-stub");
    std::fs::write(&stub, r#"#!/usr/bin/python3
import sys, json, os, time
args = sys.argv
assert '--strict-mcp-config' in args and 'manual' in args
assert not any(k in os.environ for k in ('FRAG_CREW','FRAG_CREW_DRIVER','FRAG_ROLE'))
servers = json.load(open(args[args.index('--mcp-config')+1]))['mcpServers']
assert list(servers) == ['frag']
for line in sys.stdin:
    frame = json.loads(line)
    if frame['type'] == 'control_request':
        print(json.dumps(dict(type='control_response', response=dict(request_id=frame['request_id'],subtype='success',response={}))),flush=True)
    elif frame['type'] == 'user':
        with open('turns', 'a') as f: print('resume' if '--resume' in args else 'new', file=f)
        if 'crash' in frame['message']['content']: time.sleep(20)
        time.sleep(0.1)
        print(json.dumps(dict(type='result',subtype='success',result='private answer')),flush=True)
"#)?;
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o700))?;
    std::fs::create_dir_all(&paths.config_dir)?;
    std::fs::write(paths.config_dir.join("config.toml"), format!("[agents.claude]\nbinary='{}'\n", stub.display()))?;
    let id = enqueue(&store, &session, None, "answer", &Config::default())?;
    let spawn = || -> Result<_> {
        Ok(Command::new(std::env::current_exe()?).args(["--exact", std::thread::current().name().unwrap()])
            .env_clear().env("HOME", root).env("PATH", root).env(WORKER, id.to_string()).current_dir(root).stdout(Stdio::null()).spawn()?)
    };
    let (mut first, mut second) = (spawn()?, spawn()?);
    assert!(first.wait()?.success() && second.wait()?.success());
    let history = messages(&store.conn, id)?;
    assert_eq!(history[0].error, "");
    assert_eq!(history.len(), 2);
    assert_eq!(history[1].text, "private answer");
    enqueue(&store, &session, Some(id), "crash", &Config::default())?;
    let mut child = spawn()?;
    let end = Instant::now() + Duration::from_secs(8);
    while std::fs::read_to_string(root.join("turns"))?.lines().count() < 2 && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
    }
    child.kill()?;
    child.wait()?;
    driver::wait_for_groups(&paths, &format!("btw-{id}"))?;
    assert_eq!(std::fs::read_to_string(root.join("turns"))?, "new\nresume\n");
    recover(&store, &paths, id)?;
    assert_eq!(messages(&store.conn, id)?[2].state, "failed");
    Ok(())
}

#[test]
fn the_latest_crew_news_fits_even_with_multibyte_text() -> Result<()> {
    let (_dir, _, store, session, _) = fixture()?;
    let scrubber = Scrubber::new(&[]);
    let mut seen = 0;
    for limit in [12_000, 6_000] {
        let content = format!("{} recent", "Ω".repeat(14_000));
        db::event(&store.conn, &session, Entry::new(Kind::User, &content))?;
        let (text, last) = context(&store, &session, seen, seen == 0, &scrubber)?;
        assert_eq!(text.chars().count(), limit);
        assert!(text.contains("recent"));
        seen = last;
    }
    Ok(())
}

#[test]
fn news_has_job_files_and_live_activity_but_no_thinking_or_tool_output() -> Result<()> {
    use crate::crew::{flow::NewJob, record::ChangedFile, report::Report};
    let (_dir, _, store, session, _) = fixture()?;
    let conn = &store.conn;
    db::add_job(conn, &session, 1, &NewJob { role: "executor".into(), instruction: "priority".into(), files: vec![] })?;
    db::set_report(conn, &session, 1, &Report::from_last_message("added a field"))?;
    let mut seen = db::Seen::default();
    seen.facts.changed.push(ChangedFile { path: "store.js".into(), status: 'M', added: 2, removed: 0 });
    db::set_seen(conn, &session, 1, &seen)?;
    db::event(conn, &session, Entry::new(Kind::Result, "added a field").role("executor").job(Some(1)))?;
    let turn = db::event(conn, &session, Entry::new(Kind::Turn, "private prompt").role(COORDINATOR))?;
    db::event(conn, &session, Entry::new(Kind::Thinking, "private thoughts").role(COORDINATOR).parent(turn))?;
    db::event(conn, &session, Entry::new(Kind::Tool, "store.js").role(COORDINATOR).parent(turn).with(serde_json::json!({"name":"Read"})))?;
    let (text, _) = context(&store, &session, 0, true, &Scrubber::new(&[]))?;
    assert!(text.contains("added a field") && text.contains("store.js +2 -0") && text.contains("coordinator: reads"), "{text}");
    assert!(!text.contains("private"));
    Ok(())
}

#[test]
fn a_first_question_that_failed_begins_a_new_native_session() -> Result<()> {
    let (_dir, paths, store, session, agents) = fixture()?;
    let id = enqueue(&store, &session, None, "why?", &Config::default())?;
    let agent = list(&store.conn, &session)?[0].agent;
    agents.turn("btw", [Step::Event(DriverEvent::Exited { code: Some(1), error: Some("no login".into()) })]);
    work(&store, &paths, id, Duration::ZERO, |role| agents.start(role))?;
    assert!(messages(&store.conn, id)?[0].error.contains("no login"));
    // The transcript of the first try stays out of the list.
    let first = agents.world().started.len();
    assert!(store.is_crew_native(agent, "mock-btw-1")?);
    enqueue(&store, &session, Some(id), "again?", &Config::default())?;
    agents.turn("btw", [done("because")]);
    work(&store, &paths, id, Duration::ZERO, |role| agents.start(role))?;
    assert_eq!(agents.world().started[first].resume, None);
    // One that has answered goes on, also after a failure.
    enqueue(&store, &session, Some(id), "and?", &Config::default())?;
    agents.turn("btw", [Step::Event(DriverEvent::Exited { code: Some(1), error: None })]);
    work(&store, &paths, id, Duration::ZERO, |role| agents.start(role))?;
    enqueue(&store, &session, Some(id), "so?", &Config::default())?;
    agents.turn("btw", [done("so")]);
    work(&store, &paths, id, Duration::ZERO, |role| agents.start(role))?;
    assert!(agents.world().started.last().unwrap().resume.is_some());
    Ok(())
}

#[test]
fn the_agent_leaves_with_its_crew_and_its_transcript_stays_hidden() -> Result<()> {
    let (_dir, paths, store, session, agents) = fixture()?;
    let id = enqueue(&store, &session, None, "why?", &Config::default())?;
    let agent = list(&store.conn, &session)?[0].agent;
    let other = Store::open(&paths.db)?;
    // Deleted while the agent starts: the worker does not wait for more questions.
    let ended = work(&store, &paths, id, Duration::from_secs(60), |role| {
        other.conn.execute("DELETE FROM asides", [])?;
        agents.start(role)
    });
    ended?;
    assert!(store.is_crew_native(agent, "mock-btw-1")?);
    Ok(())
}

#[test]
fn a_worker_that_cannot_start_says_why_and_old_databases_have_none() -> Result<()> {
    let (_dir, paths, store, session, _) = fixture()?;
    let id = enqueue(&store, &session, None, "why?", &Config::default())?;
    let lock = owner(&paths, id)?;
    no_worker(&paths, id, "Error: nothing")?;
    assert_eq!(messages(&store.conn, id)?[0].state, "waiting");
    drop(lock);
    no_worker(&paths, id, "Error: nothing")?;
    assert_eq!((&*messages(&store.conn, id)?[0].state, &*messages(&store.conn, id)?[0].error), ("failed", "Error: nothing"));
    store.conn.execute_batch("DELETE FROM aside_messages")?;
    assert_eq!(list(&store.conn, &session)?[0].first, "");
    store.conn.execute_batch("DROP TABLE aside_messages; DROP TABLE asides")?;
    assert!(!recover(&store, &paths, id)?);
    work(&store, &paths, id, Duration::ZERO, |_| panic!("nothing to answer"))
}

#[test]
fn an_agent_that_hangs_leaves_with_its_conversation() -> Result<()> {
    let (_dir, paths, store, session, agents) = fixture()?;
    let id = enqueue(&store, &session, None, "why?", &Config::default())?;
    agents.turn("btw", [Step::Wait]);
    let other = Store::open(&paths.db)?;
    let begun = Instant::now();
    std::thread::scope(|scope| {
        scope.spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            other.conn.execute("DELETE FROM asides", []).unwrap();
        });
        work(&store, &paths, id, Duration::from_secs(60), |role| agents.start(role))
    })?;
    assert!(begun.elapsed() < Duration::from_secs(10));
    Ok(())
}

#[test]
fn a_worker_killed_at_the_first_question_leaves_no_session_to_resume() -> Result<()> {
    let (_dir, paths, store, session, _) = fixture()?;
    let id = enqueue(&store, &session, None, "why?", &Config::default())?;
    store.conn.execute_batch("UPDATE asides SET native_id='not_saved'; UPDATE aside_messages SET state='running'")?;
    recover(&store, &paths, id)?;
    assert_eq!(store.conn.query_row("SELECT native_id FROM asides", [], |r| r.get::<_, Option<String>>(0))?, None);
    Ok(())
}
