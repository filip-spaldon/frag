//! The crew window: what its database holds goes in, keys and the screen come out.

use super::*;
use crate::crew::Tokens;
use crate::crew::db::{Card, Command, Decision, Entry, JobState, Queued, Scope, Seen};
use crate::crew::flow::NewJob;
use crate::crew::policy::{OwnedKind, OwnedRequest};
use crate::crew::record::{Recorder, RefMove};
use crate::crew::report::{Outcome, Report};
use crate::model::now_ms;
use crate::reveal::Shown;
use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// A crew with a process, its window, and a connection of its own as the runner has one.
struct Crew {
    f: Fx,
    sid: String,
    folder: PathBuf,
    runner: Store,
}

fn crew() -> Crew {
    let (mut f, sid, folder) = crewed();
    crew_host(&mut f, &sid, &folder);
    let runner = Store::open(&f.app.ctx.paths.db).unwrap();
    f.app.show_crew(&sid, false);
    Crew { f, sid, folder, runner }
}

impl Crew {
    fn write(&self, new: Entry) -> i64 { db::event(&self.runner.conn, &self.sid, new).unwrap() }

    fn turn(&self, role: &str, job: Option<i64>, payload: Value) -> i64 { self.write(Entry::new(Kind::Turn, "PROMPT").role(role).job(job).with(payload)) }

    /// A message of the user and the turn that takes it.
    fn asks(&self, text: &str) -> i64 {
        let takes = self.write(Entry::new(Kind::User, text));
        self.turn("coordinator", None, json!({"takes": takes, "message": text}))
    }

    fn answers(&self, turn: i64, text: &str) {
        self.write(Entry::new(Kind::Answer, text).role("coordinator").parent(turn).with(json!({"open": []})));
        self.write(Entry::new(Kind::TurnEnd, "").role("coordinator").parent(turn));
    }

    fn job(&self, id: i64, role: &str, state: JobState, report: Option<Report>) {
        let conn = &self.runner.conn;
        db::add_job(conn, &self.sid, id, &NewJob { role: role.into(), instruction: "Show all three.".into(), files: Vec::new() }).unwrap();
        self.write(Entry::new(Kind::Job, "Show all three.").role(role).job(Some(id)));
        db::set_job(conn, &self.sid, id, JobState::Runs).unwrap();
        db::set_job(conn, &self.sid, id, state).unwrap();
        let seen = Seen { tokens: Tokens { new: 40_000, cached: 900_000, out: 1_000 }, ..Seen::default() };
        db::set_seen(conn, &self.sid, id, &seen).unwrap();
        if let Some(report) = report { db::set_report(conn, &self.sid, id, &report).unwrap(); }
    }

    fn asks_for(&self, role: &str, line: &str, lasting: bool) -> i64 {
        let request = OwnedRequest { kind: OwnedKind::Command(line.into()), cwd: self.folder.clone(), agent_note: Some("the user wants it installed".into()) };
        db::add_card(&self.runner.conn, &self.sid, role, 1, &Card::Permission { what: line.into(), request, lasting, summary: None }).unwrap()
    }

    /// What the window shows once it has looked at the database.
    fn see(&mut self, w: u16, h: u16) -> String {
        look(&mut self.f.app);
        render(&mut self.f.app, w, h)
    }

    fn key(&mut self, key: KeyCode) { self.f.app.on_key(code(key)); }

    fn press(&mut self, c: char) { self.f.app.on_key(ch(c)); }

    /// The next command the crew's process gets.
    fn told(&mut self) -> Command {
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some((id, command)) = db::take(&self.runner.conn, &self.sid).unwrap() {
                db::finish(&self.runner.conn, id, &Ok(())).unwrap();
                // The list of commands sends it by itself.
                if command == Command::Wake { continue; }
                return command;
            }
            assert!(Instant::now() < end, "nothing was sent: {:?}", self.f.app.msg.as_ref().map(|m| &m.text));
            std::thread::sleep(Duration::from_millis(20));
            self.f.app.tick_crew();
        }
    }

    /// The number of the next command, which the crew's process took and has not done. The list of commands wakes the agent by itself.
    fn takes(&mut self) -> i64 {
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            self.f.app.tick_crew();
            match db::take(&self.runner.conn, &self.sid).unwrap() {
                Some((id, Command::Wake)) => db::finish(&self.runner.conn, id, &Ok(())).unwrap(),
                Some((id, _)) => break id,
                None => {}
            }
            assert!(Instant::now() < end, "nothing was sent");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn told_nothing(&mut self) {
        std::thread::sleep(Duration::from_millis(100));
        look(&mut self.f.app);
        assert!(self.f.app.pending.is_none());
        while let Some((id, command)) = db::take(&self.runner.conn, &self.sid).unwrap() {
            assert_eq!(command, Command::Wake);
            db::finish(&self.runner.conn, id, &Ok(())).unwrap();
        }
    }
}

fn report(status: Outcome, did: &str, not_done: &[&str]) -> Report {
    Report { status, did: did.into(), not_done: not_done.iter().map(|item| item.to_string()).collect(), why: String::new(),
        checks: Vec::new(), waits_for: Vec::new() }
}

#[test]
fn one_answer_per_turn() {
    let mut c = crew();
    let turn = c.asks("add the quotas");
    for n in 1..=5 { c.write(Entry::new(Kind::Said, &format!("step {n} of it")).role("coordinator").parent(turn)); }
    c.answers(turn, "All **three** are there.");
    let out = c.see(100, 30);
    assert!(out.contains("❯ add the quotas") && out.matches("All three are there.").count() == 1 && (1..=5).all(|n| out.contains(&format!("step {n} of it"))), "{out}");
    c.key(KeyCode::Enter);
    let out = c.see(100, 30);
    assert!((1..=5).all(|n| out.contains(&format!("step {n} of it"))) && out.contains("All three are there."), "{out}");
    assert!(!out.contains("PROMPT"), "{out}");
    c.key(KeyCode::Esc);
    assert!(matches!(c.f.app.screen, Screen::Crew(_)));
}

#[test]
fn only_the_notes_of_a_role_are_in_the_conversation() {
    let mut c = crew();
    let turn = c.asks("add the quotas");
    c.write(Entry::new(Kind::Said, "LEAD-SAYS").role("coordinator").parent(turn));
    let checked = Report { checks: vec!["ROLE-CHECKED".into()], ..report(Outcome::Done, "ROLE-DID", &[]) };
    // frag knows better than the role: the line says what frag says.
    c.job(1, "executor", JobState::Partial, Some(checked));
    let work = c.turn("executor", Some(1), json!({}));
    c.write(Entry::new(Kind::Said, "ROLE-SAYS").role("executor").job(Some(1)).parent(work));
    c.write(Entry::new(Kind::Error, "ROLE-BROKE").role("executor").job(Some(1)).parent(work));
    c.write(Entry::new(Kind::Result, "ROLE-DID").role("executor").job(Some(1)).with(json!({"status": "done", "open": []})));
    let results = c.turn("coordinator", None, json!({"results": [1]}));
    c.answers(results, "All there.");
    let out = c.see(100, 30);
    assert!(out.contains("Executor     Codex") && out.contains("partial") && out.contains("41k") && out.contains("All there."), "{out}");
    assert!(out.contains("Coordinator  LEAD-SAYS") && out.contains("Executor     ROLE-SAYS"), "{out}");
    assert!(out.matches("ROLE-").count() == 1 && !out.contains("Show all three."), "{out}");
    // The job's line leads to all of it.
    c.key(KeyCode::Up);
    c.key(KeyCode::Enter);
    let out = c.see(100, 40);
    assert!(["ROLE-SAYS", "ROLE-DID", "ROLE-CHECKED", "ROLE-BROKE", "Show all three.", "Reports done"].iter().all(|text| out.contains(text)), "{out}");
    assert!(!out.contains("LEAD-"), "{out}");
}

/// Work of two roles with files, tests and a commit, answered.
fn whole_course(c: &Crew, text: &str) -> i64 {
    let turn = c.asks(text);
    c.write(Entry::new(Kind::Said, "It goes through the whole app.").role("coordinator").parent(turn));
    c.job(1, "executor", JobState::Done, Some(report(Outcome::Done, "", &[])));
    let work = c.turn("executor", Some(1), json!({}));
    fn by_role(kind: Kind, text: &str, work: i64) -> Entry<'_> { Entry::new(kind, text).role("executor").job(Some(1)).parent(work) }
    let own = |kind, text: &'static str| by_role(kind, text, work);
    for note in ["...", "[ede_diagnostic] result_type=user", "The store is **done**."] { c.write(own(Kind::Said, note)); }
    let file = |path: &str, added: u32, removed: u32| json!({"path": c.folder.join(path), "status": "M", "added": added, "removed": removed});
    // One that came and went is no change.
    for (status, added, removed) in [("A", 9, 0), ("D", 0, 9)] {
        c.write(own(Kind::Changes, "").with(json!({"files": [{"path": c.folder.join("probe.js"), "status": status, "added": added, "removed": removed}], "refs": []})));
    }
    c.write(own(Kind::Changes, "").with(json!({"files": [file("store.js", 24, 3), file("server.js", 18, 2)], "refs": []})));
    c.write(own(Kind::Changes, "").with(json!({"files": [file("store.js", 6, 0)], "refs": [
        {"name": "HEAD", "from": "a", "to": "b"}, {"name": "refs/heads/master", "from": "a", "to": "b", "commits": 1}]})));
    c.write(own(Kind::TurnEnd, ""));
    c.write(Entry::new(Kind::TurnEnd, "").role("coordinator").parent(turn));
    c.answers(turn, "It is there.");
    turn
}

#[test]
fn the_way_to_an_answer_stands_above_it() {
    let mut c = crew();
    whole_course(&c, "add a priority");
    db::set_state(&c.runner.conn, &c.sid, db::State::Idle).unwrap();
    let out = c.see(100, 40);
    let time = chrono::Local::now().format("%H:").to_string();
    let message = out.lines().find(|line| line.contains("❯ add a priority")).unwrap();
    assert!(message.contains(&time) && !message.trim_end().ends_with("priority"), "{out}");
    let at = |text: &str| out.find(text).unwrap_or_else(|| panic!("no {text}: {out}"));
    let rows = ["Coordinator  It goes through the whole app.", "Executor     The store is done.", " Work ─", "2 files +48 -5", "✓ Executor     Codex   2 files +48 -5 · 1 commit on master",
        "store.js +30 -3 · server.js +18 -2", " Answer ─", "It is there.", "▸ How it went"].map(at);
    assert!(rows.is_sorted(), "{out}");
    assert!(!out.contains("ede_diagnostic") && !out.contains("..."), "{out}");
    // The names and the text stay whole where there is little room.
    for w in [30, 50, 60] {
        let out = c.see(w, 40);
        assert!(["The store", "+48 -5", "Answer ─", "It is there."].iter().all(|text| out.contains(text)), "{w}: {out}");
    }
    // An answer without work stands right below the message.
    let turn = c.asks("and why");
    c.answers(turn, "Because.");
    assert_eq!(c.see(100, 60).matches(" Answer ─").count(), 1);
}

#[test]
fn the_notes_of_an_earlier_message_fold_to_a_line() {
    let mut c = crew();
    whole_course(&c, "add a priority");
    let turn = c.asks("thanks");
    c.answers(turn, "Welcome.");
    db::set_state(&c.runner.conn, &c.sid, db::State::Idle).unwrap();
    let line = "2 notes · Executor 2 files +48 -5";
    let out = c.see(100, 40);
    assert!(out.contains(&format!("▸ {line}")) && !out.contains("The store is done.") && !out.contains(" Work ─") && out.contains("It is there."), "{out}");
    while !c.see(100, 40).lines().any(|row| row.contains("▌") && row.contains(line)) { c.key(KeyCode::Up); }
    c.key(KeyCode::Enter);
    let out = c.see(100, 40);
    assert!(out.contains(&format!("▾ {line}")) && out.contains("The store is done.") && out.contains("enter Fold"), "{out}");
    c.key(KeyCode::Enter);
    assert!(!c.see(100, 40).contains("The store is done."));
}

#[test]
fn a_commit_alone_folds_to_a_line_too() {
    let mut c = crew();
    let turn = c.asks("commit it");
    c.write(Entry::new(Kind::Changes, "").role("coordinator").parent(turn).with(json!({"files": [], "refs": [{"name": "refs/heads/main", "from": "a", "to": "b", "commits": 1}]})));
    c.write(Entry::new(Kind::TurnEnd, "").role("coordinator").parent(turn));
    c.answers(turn, "Committed.");
    db::set_state(&c.runner.conn, &c.sid, db::State::Idle).unwrap();
    let out = c.see(100, 40);
    assert!(out.contains("· Coordinator  Claude  1 commit on main"), "{out}");
    let turn = c.asks("thanks");
    c.answers(turn, "Welcome.");
    let out = c.see(100, 40);
    assert!(out.contains("▸ Work · 1 commit on main"), "{out}");
}

/// The same window with one agent and those that help it.
fn solo() -> Crew {
    let mut c = crew();
    let def = crate::crew::def::tests::solo_of_all();
    c.runner.conn.execute("UPDATE crews SET name='solo',def_json=?1 WHERE session_id=?2", [&serde_json::to_string(&def).unwrap(), &c.sid]).unwrap();
    look(&mut c.f.app);
    c
}

/// Nothing in the window may tell of roles.
fn tells_no_roles(out: &str) -> String {
    assert!(crate::crew::def::tests::names_roles(out).is_none(), "{:?}: {out}", crate::crew::def::tests::names_roles(out));
    out.to_owned()
}

#[test]
fn solo_shows_its_agents_and_no_roles() {
    let mut c = solo();
    // Before the first message.
    c.runner.conn.execute("DELETE FROM crew_events WHERE session_id=?1", [&c.sid]).unwrap();
    db::set_state(&c.runner.conn, &c.sid, db::State::Idle).unwrap();
    let sid = c.sid.clone();
    c.f.app.show_crew(&sid, false);
    let out = tells_no_roles(&c.see(130, 30));
    assert!(out.contains("Claude works on it and calls Codex and Agy when"), "{out}");
    // All that a turn can leave: notes, work of both, skills, a refusal, points left open.
    let takes = c.write(Entry::new(Kind::User, "add a priority"));
    let turn = c.turn("coordinator", None, json!({"takes": takes, "agent": "claude"}));
    c.write(Entry::new(Kind::Said, "I look first.").role("coordinator").parent(turn));
    c.write(Entry::new(Kind::Tool, "omarchy").role("coordinator").parent(turn).with(json!({"id": "s", "name": "Skill"})));
    c.write(Entry::new(Kind::Subagent, "Find the callers").role("coordinator").parent(turn).with(json!({"native_id": "a"})));
    c.write(Entry::new(Kind::Changes, "").role("coordinator").parent(turn).with(json!({"files": [{"path": c.folder.join("a.js"), "status": "M", "added": 3, "removed": 1}], "refs": []})));
    c.job(1, "codex", JobState::Partial, Some(report(Outcome::Partial, "Half of it.", &["the docs"])));
    let work = c.turn("codex", Some(1), json!({"agent": "codex"}));
    c.write(Entry::new(Kind::Tool, "omarchy").role("codex").job(Some(1)).parent(work).with(json!({"id": "s2", "name": "Skill"})));
    c.write(Entry::new(Kind::Refused, "touch /etc/x").role("codex").job(Some(1)).parent(work).with(json!({"by": {"user": "no"}})));
    c.write(Entry::new(Kind::Result, "Half of it.").role("codex").job(Some(1)).parent(work));
    c.write(Entry::new(Kind::TurnEnd, "").role("codex").job(Some(1)).parent(work));
    let out = tells_no_roles(&c.see(100, 40));
    let at = |text: &str| out.find(text).unwrap_or_else(|| panic!("no {text}: {out}"));
    assert!([at("Claude  I look first."), at("· Claude  "), at("Find the callers"), at("Codex  ")].is_sorted(), "{out}");
    c.answers(turn, "It is there.");
    db::set_state(&c.runner.conn, &c.sid, db::State::Idle).unwrap();
    let out = tells_no_roles(&c.see(100, 40));
    assert!(out.contains("It is there.") && out.contains("▸ How it went"), "{out}");
    for _ in 0..4 {
        c.key(KeyCode::Up);
        c.key(KeyCode::Enter);
        for (w, h) in [(100, 60), (60, 16), (50, 30)] { tells_no_roles(&c.see(w, h)); }
        c.key(KeyCode::Esc);
        c.see(100, 40);
    }
    // Another agent goes on: what is done stays with the one that did it.
    let def = CrewDef::solo(&crate::config::Config::default()).unwrap().led_by(AgentKind::Codex);
    c.runner.conn.execute("UPDATE crews SET def_json=?1 WHERE session_id=?2", [&serde_json::to_string(&def).unwrap(), &c.sid]).unwrap();
    let sid = c.sid.clone();
    c.f.app.show_crew(&sid, false);
    let out = tells_no_roles(&c.see(100, 60));
    assert!(out.contains("Claude  I look first.") && out.contains("· Claude  "), "{out}");
    // It gets the rest of the same work, and both have a row for what is theirs.
    let mut c = solo();
    c.runner.conn.execute("UPDATE crews SET def_json=?1 WHERE session_id=?2", [&serde_json::to_string(&def).unwrap(), &c.sid]).unwrap();
    let takes = c.write(Entry::new(Kind::User, "add a list"));
    for (agent, file) in [("claude", "a.js"), ("codex", "b.js")] {
        let turn = c.turn("coordinator", None, json!({"takes": takes, "agent": agent}));
        c.write(Entry::new(Kind::Said, &format!("This is {agent}.")).role("coordinator").parent(turn));
        c.write(Entry::new(Kind::Changes, "").role("coordinator").parent(turn).with(json!({"files": [{"path": c.folder.join(file), "status": "M", "added": 1, "removed": 1}], "refs": []})));
        c.write(Entry::new(Kind::TurnEnd, "").role("coordinator").parent(turn));
    }
    let sid = c.sid.clone();
    c.f.app.show_crew(&sid, false);
    let out = tells_no_roles(&c.see(120, 60));
    for text in ["Claude  This is claude.", "Codex   This is codex.", "· Claude", "· Codex"] { assert!(out.contains(text), "no {text}: {out}"); }
}

#[test]
fn the_cards_of_solo_name_the_agents() {
    let mut c = solo();
    let turn = c.asks("go");
    db::set_state(&c.runner.conn, &c.sid, db::State::Asks).unwrap();
    let card = |c: &Crew, role: &str, card: &Card| db::add_card(&c.runner.conn, &c.sid, role, turn, card).unwrap();
    let quota = |agent| Card::Quota { until: None, agent: Some(agent), hits: 1 };
    let request = OwnedRequest { kind: OwnedKind::Command("cargo install x".into()), cwd: c.folder.clone(), agent_note: None };
    let asks = Card::Permission { what: "cargo install x".into(), request, lasting: true, summary: None };
    for (role, one, words) in [("coordinator", asks.clone(), "Claude wants to"), ("codex", asks, "Codex wants to"), ("coordinator", Card::Rounds, "three rounds"),
        ("coordinator", quota(AgentKind::Claude), "The quota of Claude is used up"), ("codex", quota(AgentKind::Agy), "The quota of Codex (Agy) is used up")] {
        let id = card(&c, role, &one);
        for (w, h) in [(100, 30), (60, 16)] {
            let out = c.see(w, h);
            assert!(crate::crew::def::tests::names_roles(&out.lines().skip(1).collect::<Vec<_>>().join("\n").replace("Commands", "")).is_none() && out.contains(words), "{out}");
        }
        c.runner.conn.execute("UPDATE crew_inbox SET status='done' WHERE id=?1", [id]).unwrap();
    }
}

#[test]
fn a_subagent_has_its_own_row() {
    let mut c = crew();
    let turn = c.asks("add a store");
    c.job(1, "executor", JobState::Runs, None);
    let work = c.turn("executor", Some(1), json!({}));
    let of = |c: &Crew, kind: Kind, text: &str, payload: Value| { c.write(Entry::new(kind, text).role("executor").job(Some(1)).parent(work).with(payload)); };
    for (id, name) in [("a", "Find the callers"), ("b", "Read the docs"), ("c", "c")] { of(&c, Kind::Subagent, name, json!({"native_id": id})); }
    of(&c, Kind::Tool, "cargo test", json!({"id": "1", "name": "Bash", "agent": "a"}));
    of(&c, Kind::Subagent, "", json!({"native_id": "b", "ended": true, "ok": true, "tokens": {"new": 12_000, "cached": 5, "out": 400}}));
    of(&c, Kind::Subagent, "", json!({"native_id": "c", "ended": true, "ok": false, "tokens": null}));
    let out = c.see(120, 40);
    let row = |out: &str, text: &str| out.lines().find(|line| line.contains(text)).unwrap_or_else(|| panic!("no {text}: {out}")).to_owned();
    assert!(row(&out, "└").contains("Find the callers  runs cargo test"), "{out}");
    // The one that runs it is the subagent, not its role.
    assert!(row(&out, "Executor").contains("works with a subagent"), "{out}");
    assert!(row(&out, "✓ Read the docs").contains("12k") && row(&out, "✓ Read the docs").contains("done") && row(&out, "✗ subagent").contains("failed"), "{out}");
    for (w, h) in [(160, 8), (60, 16), (50, 30), (30, 30)] {
        let out = c.see(w, h);
        assert!(out.lines().all(|line| unicode_width::UnicodeWidthStr::width(line) <= usize::from(w)), "{w}: {out}");
        if h == 30 { assert!(out.contains("└") && out.contains("Find"), "{w}: {out}"); }
    }
    // Many of them do not push the rest away.
    for n in 0..9 { of(&c, Kind::Subagent, &format!("part {n}"), json!({"native_id": n.to_string()})); }
    let out = c.see(120, 40);
    assert!(out.matches("└").count() == 5 && out.contains("8 more subagents"), "{out}");
    // The details name all of them, each where it began.
    c.key(KeyCode::Up);
    c.key(KeyCode::Enter);
    let out = c.see(120, 60);
    assert!(out.contains("✓ subagent Read the docs: done · ") && out.contains("12k tokens") && out.contains("subagent part 8: "), "{out}");
    c.answers(turn, "ok");
}

#[test]
fn the_coordinator_has_one_row_while_it_works() {
    let mut c = crew();
    let turn = c.asks("fix the typo");
    db::set_state(&c.runner.conn, &c.sid, db::State::Works).unwrap();
    let names = |out: &str| out.lines().filter(|line| line.contains("Coordinator")).count();
    let out = c.see(100, 30);
    assert!(names(&out) == 1 && !out.contains(" Work ─"), "{out}");
    for folder in ["a", "b"] { c.write(Entry::new(Kind::File, &format!("/tmp/{folder}/main.rs")).role("coordinator").parent(turn)); }
    let out = c.see(100, 30);
    assert!(names(&out) == 1 && out.contains(" Work ─") && out.contains("main.rs · main.rs"), "{out}");
    // What no count of git knows in the end came and went, or is none of the project.
    c.write(Entry::new(Kind::TurnEnd, "").role("coordinator").parent(turn));
    c.answers(turn, "Fixed.");
    db::set_state(&c.runner.conn, &c.sid, db::State::Idle).unwrap();
    let out = c.see(100, 30);
    assert!(!out.contains("main.rs") && !out.contains(" Work ─"), "{out}");
}

#[test]
fn notes_and_files_stay_inside_a_narrow_window() {
    let mut c = crew();
    let turn = c.asks("build it");
    c.write(Entry::new(Kind::Said, "The store is done, now the page.").role("coordinator").parent(turn));
    let files: Vec<Value> = (1..=9).map(|n| json!({"path": c.folder.join(format!("src/a/rather/long/way/to/file_number_{n}.rs")), "status": "M", "added": 1200, "removed": 300})).collect();
    c.write(Entry::new(Kind::Changes, "").role("coordinator").parent(turn).with(json!({"files": files})));
    c.write(Entry::new(Kind::TurnEnd, "").role("coordinator").parent(turn));
    c.answers(turn, "Built.");
    db::set_state(&c.runner.conn, &c.sid, db::State::Idle).unwrap();
    c.runner.conn.execute("UPDATE crew_events SET ts=ts-3*86400000", []).unwrap();
    for w in [20, 34, 40, 60, 100] {
        let out = c.see(w, 60);
        let words = out.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(words.contains("The store is done, now the page."), "{w}: {out}");
        assert!(w < 34 || out.lines().any(|line| line.trim_end().ends_with(" more")), "{w}: {out}");
    }
}

#[test]
fn long_work_keeps_the_last_notes_in_sight() {
    let mut c = crew();
    let turn = c.asks("build it");
    for n in 1..=9 { c.write(Entry::new(Kind::Said, &format!("part {n} is done")).role("coordinator").parent(turn)); }
    c.answers(turn, "Built.");
    let out = c.see(100, 40);
    assert!(out.contains("▸ 3 earlier notes") && !out.contains("part 3 ") && out.contains("part 4 ") && out.contains("part 9 "), "{out}");
    while !c.see(100, 40).lines().any(|row| row.contains("▌") && row.contains("earlier notes")) { c.key(KeyCode::Up); }
    c.key(KeyCode::Enter);
    let out = c.see(100, 40);
    assert!(out.contains("▾ 3 earlier notes") && out.contains("part 1 "), "{out}");
}

#[test]
fn an_answer_stands_under_the_message_it_belongs_to() {
    let mut c = crew();
    let first = c.asks("first");
    // Written while the crew works.
    c.write(Entry::new(Kind::User, "second"));
    c.answers(first, "one is done");
    let out = c.see(100, 30);
    let at = |text: &str| out.find(text).unwrap_or_else(|| panic!("no {text}: {out}"));
    assert!(at("❯ first") < at("one is done") && at("one is done") < at("❯ second"), "{out}");
    // A turn nobody asked for has an answer of its own.
    let own = c.turn("coordinator", None, json!({"own": true}));
    c.answers(own, "the server ended");
    let out = c.see(100, 30);
    assert!(out.contains("one is done") && out.contains("the server ended"), "{out}");
}

#[test]
fn what_was_not_finished_stands_in_the_line_of_its_answer() {
    let mut c = crew();
    let turn = c.asks("write it down");
    c.job(1, "tester", JobState::Partial, Some(report(Outcome::Done, "", &["the README"])));
    c.job(2, "executor", JobState::Partial, Some(report(Outcome::Done, "", &["the changelog"])));
    c.answers(turn, "Nearly done.");
    let next = c.asks("something else");
    c.answers(next, "Sure.");
    let out = c.see(100, 30);
    assert!(out.contains("▸ How it went · 2 jobs · 82k tokens · ! 2 points not finished") && !out.contains("the README") && out.matches("not finished").count() == 1, "{out}");
    // Solved.
    db::set_report(&c.runner.conn, &c.sid, 2, &report(Outcome::Done, "", &[])).unwrap();
    assert!(c.see(100, 30).contains("! 1 point not finished"));
    c.key(KeyCode::Up);
    c.key(KeyCode::Enter);
    let out = c.see(100, 30);
    assert!(out.contains("▾ How it went") && out.contains("▸ ! 1 point not finished · Tester") && !out.contains("- the README"), "{out}");
    // Past the Coordinator and the two jobs. It unfolds in place, by a key and by a click.
    for _ in 0..4 { c.key(KeyCode::Down); }
    let out = c.see(100, 30);
    assert!(out.contains("x Dismiss") && out.contains("enter Open"), "{out}");
    c.key(KeyCode::Enter);
    let out = c.see(100, 30);
    assert!(out.contains("▾ ! 1 point not finished") && out.contains("- the README") && out.contains("How it went") && out.contains("enter Fold"), "{out}");
    let place = locate(&mut c.f.app, "point not finished · Tester");
    click(&mut c.f.app, place);
    assert!(!c.see(120, 30).contains("- the README"));
    c.key(KeyCode::Enter);
    assert!(c.see(120, 30).contains("- the README"));
    // A click on the text itself leaves it as it is.
    let text = locate(&mut c.f.app, "- the README");
    click(&mut c.f.app, text);
    assert!(c.see(100, 30).contains("- the README"));
    c.press('x');
    assert_eq!(c.told(), Command::Dismiss(1));
    db::dismiss(&c.runner.conn, &c.sid, 1).unwrap();
    let out = c.see(100, 30);
    assert!(out.contains("▾ How it went · 2 jobs") && !out.contains("not finished"), "{out}");
}

#[test]
fn unfinished_points_go_one_after_the_other() {
    let mut c = crew();
    let turn = c.asks("more");
    for n in 1..=3 { c.job(n, "tester", JobState::Partial, Some(report(Outcome::Done, "", &[&format!("part {n}")]))); }
    c.answers(turn, "Nearly.");
    c.see(100, 40);
    c.key(KeyCode::Enter);
    c.see(100, 40);
    for _ in 0..6 { c.key(KeyCode::Down); }
    for (n, left) in [(2, 2), (3, 1), (1, 0)] {
        c.press('x');
        assert_eq!(c.told(), Command::Dismiss(n));
        db::dismiss(&c.runner.conn, &c.sid, n).unwrap();
        let out = c.see(100, 40);
        assert!(out.matches("▸ ! 1 point not finished · Tester").count() == left && out.contains("Whole conversation"), "{out}");
    }
}

#[test]
fn what_the_user_stopped_and_what_a_role_left_unsaid_have_words() {
    let mut c = crew();
    let turn = c.asks("count to a million");
    c.write(Entry::new(Kind::Said, "I count.").role("coordinator").parent(turn));
    c.write(Entry::new(Kind::TurnEnd, "").role("coordinator").parent(turn).with(json!({"stopped": true})));
    let out = c.see(100, 30);
    assert!(out.contains("you stopped it") && !out.contains("no answer") && out.contains("▸ How it went"), "{out}");
    c.key(KeyCode::Up);
    c.key(KeyCode::Enter);
    assert!(c.see(100, 30).contains("▾ How it went") && c.see(100, 30).contains("Whole conversation of the crew"));
    c.key(KeyCode::Down);
    c.key(KeyCode::Enter);
    assert!(c.see(100, 30).contains("I count."));
    c.key(KeyCode::Esc);
    let turn = c.asks("something else");
    c.job(1, "tester", JobState::Partial, Some(Report::from_last_message("I looked at it.")));
    c.answers(turn, "Sure.");
    c.key(KeyCode::Esc);
    c.see(100, 30);
    c.key(KeyCode::Enter);
    c.see(100, 30);
    for _ in 0..3 { c.key(KeyCode::Down); }
    c.key(KeyCode::Enter);
    let out = c.see(100, 30);
    assert!(out.contains("- it did not say whether all of it is done") && out.contains("! Tester") && out.contains("partial"), "{out}");
}

#[test]
fn replacing_a_pressed_card_cancels_the_click() {
    let mut c = crew();
    c.f.app.ctx.cfg.frag.mouse = true;
    let first = c.asks_for("executor", "old command", true);
    let out = c.see(100, 30);
    let row = out.lines().position(|line| line.contains(" 1  once")).unwrap() as u16;
    let column = out.lines().nth(row as usize).unwrap().find(" 1  once").unwrap() as u16;
    let mouse = |c: &mut Crew, kind| c.f.app.on_mouse(MouseEvent { kind, column, row, modifiers: KeyModifiers::NONE });
    std::thread::sleep(Duration::from_millis(310));
    mouse(&mut c, MouseEventKind::Down(MouseButton::Left));
    db::settle(&c.runner.conn, first, None).unwrap();
    c.asks_for("executor", "new command", true);
    assert!(c.see(100, 30).lines().nth(row as usize).unwrap().contains(" 1  once"));
    std::thread::sleep(Duration::from_millis(310));
    mouse(&mut c, MouseEventKind::Up(MouseButton::Left));
    c.told_nothing();
}

#[test]
fn a_used_up_quota_names_the_agent_that_hit_it() {
    let mut c = crew();
    for (agent, shown) in [(Some(AgentKind::Agy), "Executor (Agy)"), (None, "Executor (Codex)")] {
        let id = db::add_card(&c.runner.conn, &c.sid, "executor", 0, &Card::Quota { until: None, hits: 1, agent }).unwrap();
        let out = c.see(100, 30);
        assert!(out.contains(&format!("The quota of {shown} is used up.")), "{out}");
        db::settle(&c.runner.conn, id, None).unwrap();
    }
}

/// Without another agent or the time of the reset, the key would do nothing.
#[test]
fn a_quota_warning_offers_only_what_works() {
    let mut c = crew();
    for (alternative, reset) in [(Some(AgentKind::Claude), Some(1)), (None, Some(1)), (Some(AgentKind::Claude), None), (None, None)] {
        let card = Card::QuotaWarning { job: 1, agent: AgentKind::Codex, alternative, label: "Weekly".into(), percent: 0.96, reset };
        let id = db::add_card(&c.runner.conn, &c.sid, "executor", 0, &card).unwrap();
        let out = c.see(100, 30);
        assert!(out.contains(" 2  go on"), "{out}");
        assert_eq!((out.contains("use Claude once"), out.contains(" 3  wait")), (alternative.is_some(), reset.is_some()), "{out}");
        db::settle(&c.runner.conn, id, None).unwrap();
    }
}

#[test]
fn a_refusal_whose_question_is_gone_is_no_message() {
    let mut c = crew();
    let first = c.asks_for("executor", "old command", true);
    c.see(100, 30);
    std::thread::sleep(Duration::from_millis(310));
    c.press('3');
    type_str(&mut c.f.app, "not this");
    // Another window answers, and the next question takes the place of the card.
    db::settle(&c.runner.conn, first, None).unwrap();
    c.asks_for("executor", "new command", true);
    let out = c.see(100, 30);
    assert!(out.contains("the question is gone") && out.contains("not this") && !out.contains("new command"), "{out}");
    for (w, h) in [(160, 8), (60, 16), (50, 30)] {
        let out = c.see(w, h);
        assert!(["the question is gone", "why not ❯ not this", "Drop it"].iter().all(|text| out.contains(text)), "{w}x{h}: {out}");
    }
    // The user still writes.
    type_str(&mut c.f.app, " one");
    c.key(KeyCode::Enter);
    c.told_nothing();
    // The text stays bound to its question when the window is left.
    c.f.app.on_key(KeyEvent::new(KeyCode::Char('5'), KeyModifiers::CONTROL));
    let sid = c.sid.clone();
    c.f.app.show_crew(&sid, false);
    let out = c.see(100, 30);
    assert!(out.contains("the question is gone") && out.contains("not this one"), "{out}");
    c.key(KeyCode::Enter);
    c.told_nothing();
    // Only the user's word makes it a message.
    c.key(KeyCode::Tab);
    assert!(c.see(100, 30).contains("new command"));
    c.key(KeyCode::Enter);
    assert_eq!(c.told(), Command::Message("not this one".into()));
}

#[test]
fn a_refusal_made_a_message_is_never_a_command() {
    let mut c = crew();
    let first = c.asks_for("executor", "old command", true);
    c.see(100, 30);
    std::thread::sleep(Duration::from_millis(310));
    c.press('3');
    type_str(&mut c.f.app, "/stop");
    db::settle(&c.runner.conn, first, None).unwrap();
    c.see(100, 30);
    c.key(KeyCode::Tab);
    assert!(!c.see(100, 30).contains("Stop the running turn"));
    // It stays one when the window is left and when it could not be sent.
    c.f.app.on_key(KeyEvent::new(KeyCode::Char('5'), KeyModifiers::CONTROL));
    let sid = c.sid.clone();
    c.f.app.show_crew(&sid, false);
    c.key(KeyCode::Enter);
    let id = c.takes();
    db::finish(&c.runner.conn, id, &Err(anyhow::anyhow!("refused"))).unwrap();
    assert!(c.see(100, 30).contains("❯ /stop"));
    c.key(KeyCode::Enter);
    assert_eq!(c.told(), Command::Message("/stop".into()));
    // An empty line begins anew: what is typed there is a command.
    type_str(&mut c.f.app, "/stop");
    c.key(KeyCode::Enter);
    assert_eq!(c.told(), Command::Stop);
}

#[test]
fn a_whole_question_that_changes_takes_no_digit_at_once() {
    let mut c = crew();
    let first = c.asks_for("executor", "old command", true);
    c.see(100, 30);
    c.key(KeyCode::Enter);
    std::thread::sleep(Duration::from_millis(310));
    db::settle(&c.runner.conn, first, None).unwrap();
    let second = c.asks_for("executor", "new command", true);
    assert!(c.see(100, 30).contains("new command"));
    c.press('1');
    c.told_nothing();
    c.press('1');
    assert_eq!(c.told(), Command::Decide { request: second, decision: Decision::Allow, scope: Scope::Once });
}

/// Keys the terminal sends at once, and since when they can have waited.
fn burst(c: &mut Crew, text: &str, since: Instant) {
    let keys = text.chars().map(|c| if c == '\r' { code(KeyCode::Enter) } else { ch(c) }).collect();
    super::super::type_keys(&mut c.f.app, keys, &mut Default::default(), Instant::now(), since);
}

#[test]
fn a_covered_card_takes_no_digit_until_it_is_seen_again() {
    let mut c = crew();
    c.f.app.ctx.cfg.frag.mouse = true;
    c.see(100, 30);
    // The question comes while something stands in its place, or over it.
    type Cover = fn(&mut Crew);
    let covers: [(Cover, &str); 5] = [
        (|c| { type_str(&mut c.f.app, "/mode"); c.key(KeyCode::Enter); }, "ask before every edit"),
        (|c| type_str(&mut c.f.app, "/"), "enter Run"),
        (|c| { type_str(&mut c.f.app, "/roles"); c.key(KeyCode::Enter); }, "roles of this crew"),
        (|c| c.f.app.dialog = Some(Dialog::Help), " Keys "),
        (|c| for _ in 0..2 { c.key(KeyCode::BackTab); }, "the agents ask for nothing"),
    ];
    for (cover, shown) in covers {
        cover(&mut c);
        let id = c.asks_for("executor", "rm old", true);
        let out = c.see(100, 30);
        assert!(out.contains(shown), "{shown}: {out}");
        std::thread::sleep(Duration::from_millis(310));
        render(&mut c.f.app, 100, 30);
        c.key(KeyCode::Esc);
        // The list of commands leaves its text behind.
        if shown == "enter Run" { c.key(KeyCode::Backspace); }
        assert!(render(&mut c.f.app, 100, 30).contains("until the crew ends"), "{shown}");
        c.press('1');
        c.told_nothing();
        c.key(KeyCode::Backspace);
        render(&mut c.f.app, 100, 30);
        std::thread::sleep(Duration::from_millis(310));
        c.press('1');
        assert_eq!(c.told(), Command::Decide { request: id, decision: Decision::Allow, scope: Scope::Once }, "{shown}");
        db::settle(&c.runner.conn, id, None).unwrap();
        c.see(100, 30);
    }
}

#[test]
fn a_digit_of_a_text_or_from_before_the_card_is_no_answer() {
    for whole in [false, true] {
        let mut c = crew();
        let id = c.asks_for("executor", "rm old", true);
        c.see(100, 30);
        if whole { c.key(KeyCode::Enter); }
        assert!(render(&mut c.f.app, 100, 30).contains("until the crew ends"));
        let drawn = Instant::now();
        std::thread::sleep(Duration::from_millis(400));
        let line = |c: &mut Crew, text: &str| {
            let Screen::Crew(window) = &mut c.f.app.screen else { panic!("no window") };
            // The page of the whole question has no line.
            assert_eq!(window.input.text(), if whole { "" } else { text });
            window.input.clear();
        };
        // One line a phone pastes as keys (Termux).
        burst(&mut c, "1. do it", Instant::now());
        line(&mut c, "1. do it");
        burst(&mut c, "12", Instant::now());
        line(&mut c, "12");
        // It waited while frag did something else.
        burst(&mut c, "1", drawn + Duration::from_millis(200));
        line(&mut c, "1");
        c.told_nothing();
        render(&mut c.f.app, 100, 30);
        burst(&mut c, "1", Instant::now());
        assert_eq!(c.told(), Command::Decide { request: id, decision: Decision::Allow, scope: Scope::Once });
    }
}

#[test]
fn a_click_that_waited_is_no_answer() {
    let mut c = crew();
    c.f.app.ctx.cfg.frag.mouse = true;
    let id = c.asks_for("executor", "rm old", true);
    c.see(120, 30);
    let at = locate(&mut c.f.app, "1  once");
    let drawn = Instant::now();
    std::thread::sleep(Duration::from_millis(400));
    c.f.app.press.since = Some(drawn);
    click(&mut c.f.app, at);
    c.told_nothing();
    std::thread::sleep(Duration::from_millis(460));
    c.f.app.press.since = None;
    click(&mut c.f.app, at);
    assert_eq!(c.told(), Command::Decide { request: id, decision: Decision::Allow, scope: Scope::Once });
}

#[test]
fn only_a_yes_turns_bypass_on() {
    let mut c = crew();
    c.f.app.ctx.cfg.frag.mouse = true;
    let turn = c.asks("start the server");
    serves(&c);
    c.answers(turn, "It runs.");
    db::set_state(&c.runner.conn, &c.sid, db::State::Idle).unwrap();
    c.see(120, 30);
    let bypass = |c: &mut Crew| {
        while !render(&mut c.f.app, 120, 30).contains("the agents ask for nothing") { c.key(KeyCode::BackTab); }
    };
    // A click opens what it is on.
    let row = locate(&mut c.f.app, "npm run dev");
    click(&mut c.f.app, row);
    std::thread::sleep(Duration::from_millis(700));
    bypass(&mut c);
    let row = locate(&mut c.f.app, "npm run dev");
    click(&mut c.f.app, row);
    assert!(c.see(120, 30).contains("listening on"));
    c.told_nothing();
    c.key(KeyCode::Esc);
    c.key(KeyCode::Esc);
    // Nor is an enter that belongs to a text one, or one behind a paste.
    bypass(&mut c);
    burst(&mut c, "\rno", Instant::now());
    c.told_nothing();
    let Screen::Crew(window) = &mut c.f.app.screen else { panic!("no window") };
    window.input.clear();
    bypass(&mut c);
    c.f.app.on_paste("do it");
    c.key(KeyCode::Enter);
    assert_eq!(c.told(), Command::Message("do it".into()));
}

#[test]
fn bypass_takes_only_an_enter_that_answers_the_question() {
    let mut c = crew();
    c.f.app.ctx.cfg.frag.mouse = true;
    c.see(120, 30);
    let asked = |c: &mut Crew| render(&mut c.f.app, 120, 30).contains("the agents ask for nothing");
    let bypass = |c: &mut Crew| {
        while !asked(c) { c.key(KeyCode::BackTab); }
        std::thread::sleep(Duration::from_millis(310));
    };
    // It waited since before the question stood there, which goes on.
    bypass(&mut c);
    burst(&mut c, "\r", Instant::now().checked_sub(Duration::from_millis(200)).unwrap());
    assert!(asked(&mut c));
    c.told_nothing();
    // The enter of a text is a no, and sends nothing that stands in the line.
    type_str(&mut c.f.app, "a draft");
    bypass(&mut c);
    burst(&mut c, "\rno", Instant::now());
    assert!(!asked(&mut c));
    assert_eq!(line(&c), "a draftno");
    c.told_nothing();
    if let Screen::Crew(window) = &mut c.f.app.screen { window.input.clear(); }
    // Nor is any other enter a yes, or a paste that fails, or a click on the line.
    clip(&mut c, Err(anyhow::anyhow!("no clipboard")));
    for no in 0..3 {
        type_str(&mut c.f.app, "draft");
        bypass(&mut c);
        match no {
            0 => c.f.app.on_key(crossterm::event::KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT)),
            1 => ctrl_v(&mut c),
            _ => { let at = locate(&mut c.f.app, "draft"); click(&mut c.f.app, at); }
        }
        assert!(!asked(&mut c), "{no}");
        c.told_nothing();
        if let Screen::Crew(window) = &mut c.f.app.screen { window.input.clear(); }
    }
    bypass(&mut c);
    burst(&mut c, "\r", Instant::now());
    assert_eq!(c.told(), Command::Mode(Mode::Bypass));
}

/// Only then a key waits for the next one.
#[test]
fn a_key_is_held_back_only_where_it_could_answer() {
    let mut c = crew();
    c.see(120, 30);
    assert!(!c.f.app.asks());
    c.asks_for("executor", "cargo publish", true);
    c.see(120, 30);
    assert!(c.f.app.asks());
    type_str(&mut c.f.app, "wait");
    c.see(120, 30);
    assert!(!c.f.app.asks());
    if let Screen::Crew(window) = &mut c.f.app.screen { window.input.clear(); }
    c.see(120, 30);
    std::thread::sleep(Duration::from_millis(310));
    c.press('3');
    c.see(120, 30);
    assert!(!c.f.app.asks(), "the reason is a text");
    c.key(KeyCode::Esc);
    while !c.see(120, 30).contains("the agents ask for nothing") { c.key(KeyCode::BackTab); }
    assert!(c.f.app.asks());
}

#[test]
fn esc_drops_a_refusal_whose_question_is_gone() {
    let mut c = crew();
    let first = c.asks_for("executor", "old command", true);
    c.see(100, 30);
    std::thread::sleep(Duration::from_millis(310));
    c.press('3');
    db::settle(&c.runner.conn, first, None).unwrap();
    c.see(100, 30);
    // Also what is typed only now.
    type_str(&mut c.f.app, "no");
    c.key(KeyCode::Enter);
    c.told_nothing();
    c.key(KeyCode::Esc);
    let out = c.see(100, 30);
    assert!(matches!(c.f.app.screen, Screen::Crew(_)) && !out.contains("question is gone") && !out.contains("❯ no"), "{out}");
}

#[test]
fn a_refusal_that_was_not_sent_waits_for_its_question() {
    let mut c = crew();
    let first = c.asks_for("executor", "a command", true);
    c.see(100, 30);
    std::thread::sleep(Duration::from_millis(310));
    c.press('3');
    type_str(&mut c.f.app, "too wide");
    c.key(KeyCode::Enter);
    let id = c.takes();
    db::finish(&c.runner.conn, id, &Err(anyhow::anyhow!("refused"))).unwrap();
    let out = c.see(100, 30);
    assert!(out.contains("why not ❯ too wide"), "{out}");
    c.key(KeyCode::Enter);
    let reason = "too wide".to_owned();
    assert_eq!(c.told(), Command::Decide { request: first, decision: Decision::Deny { reason }, scope: Scope::Once });
}

#[test]
fn a_click_on_no_keeps_the_message_in_the_line() {
    let mut c = crew();
    c.f.app.ctx.cfg.frag.mouse = true;
    let first = c.asks_for("executor", "a command", true);
    type_str(&mut c.f.app, "a message");
    let out = c.see(100, 30);
    let row = out.lines().position(|line| line.contains("no, say why")).unwrap();
    let column = out.lines().nth(row).unwrap().find("3  no").unwrap();
    std::thread::sleep(Duration::from_millis(310));
    click(&mut c.f.app, (column as u16, row as u16));
    type_str(&mut c.f.app, "why");
    c.key(KeyCode::Enter);
    assert_eq!(c.told(), Command::Decide { request: first, decision: Decision::Deny { reason: "why".into() }, scope: Scope::Once });
    db::settle(&c.runner.conn, first, None).unwrap();
    assert!(c.see(100, 30).contains("❯ a message"));
}

#[test]
fn card_shows_who_what_why() {
    let mut c = crew();
    c.asks("install it");
    let line = "cargo install --offline --locked --path .";
    let first = c.asks_for("coordinator", line, true);
    for (w, h) in [(120, 30), (60, 16), (50, 30), (160, 8)] {
        let out = c.see(w, h);
        let flat = out.split(|c: char| c.is_whitespace() || c == '│').filter(|word| !word.is_empty()).collect::<Vec<_>>().join(" ");
        assert!(flat.contains("Coordinator (Claude) wants to run a command that touches a protected place, an account or the system") && flat.contains(line), "{w}x{h}: {out}");
        assert!(flat.contains("1 once 2 until the crew ends 3 no, say why") && out.contains("build it"), "{w}x{h}: {out}");
    }
    assert!(c.see(120, 30).contains("the user wants it installed"));

    // It appeared just now: the key belongs to what was typed before.
    let gone = |c: &Crew, card| db::settle(&c.runner.conn, card, None).unwrap();
    gone(&c, first);
    let second = c.asks_for("executor", line, true);
    c.see(100, 30);
    c.press('1');
    c.told_nothing();
    c.key(KeyCode::Backspace);
    // Pasted text never answers.
    c.f.app.on_paste("1");
    c.told_nothing();
    // Nor does a digit in a message.
    c.press('2');
    c.told_nothing();
    c.key(KeyCode::Backspace);
    c.key(KeyCode::Backspace);
    c.press('1');
    assert_eq!(c.told(), Command::Decide { request: second, decision: Decision::Allow, scope: Scope::Once });

    gone(&c, second);
    let third = c.asks_for("executor", line, true);
    c.see(100, 30);
    std::thread::sleep(Duration::from_millis(310));
    c.press('2');
    assert_eq!(c.told(), Command::Decide { request: third, decision: Decision::Allow, scope: Scope::Crew });

    // What cannot be allowed for longer is not offered.
    gone(&c, third);
    let fourth = c.asks_for("executor", line, false);
    let out = c.see(100, 30);
    assert!(out.contains(" 1  once    3  no, say why"), "{out}");
    std::thread::sleep(Duration::from_millis(310));
    c.press('2');
    c.told_nothing();
    c.key(KeyCode::Backspace);
    c.press('3');
    type_str(&mut c.f.app, "not 1 now");
    c.key(KeyCode::Enter);
    assert_eq!(c.told(), Command::Decide { request: fourth, decision: Decision::Deny { reason: "not 1 now".into() }, scope: Scope::Once });
}

#[test]
fn a_card_keeps_its_keys_in_a_small_window_and_hides_no_letter() {
    let mut c = crew();
    c.asks("install it");
    c.asks_for("executor", "git push origin main && rm\u{200b} -rf x\u{2066}y", true);
    for w in [30, 40, 50, 60, 80, 120] {
        for h in 7..=16 {
            let out = c.see(w, h);
            for key in [" 1  ", " 2  ", " 3  "] { assert!(out.contains(key), "{w}x{h} {key}: {out}"); }
        }
    }
    let out = c.see(120, 30);
    assert!(out.contains("rm\\u{200b} -rf x\\u{2066}y"), "{out}");
}

#[test]
fn a_card_names_the_skill() {
    let mut c = crew();
    let request = OwnedRequest { kind: OwnedKind::Skill("frontend-design".into()), cwd: c.folder.clone(), agent_note: None };
    db::add_card(&c.runner.conn, &c.sid, "executor", 1, &Card::Permission { what: "load the skill frontend-design".into(), request, lasting: false, summary: None }).unwrap();
    let out = c.see(100, 30);
    assert!(out.contains("Executor (Codex) wants to load a skill:") && out.contains("  frontend-design") && out.contains(" 1  once    3  no"), "{out}");
}

/// A long command takes milliseconds to judge, and the window is drawn many times a second.
#[test]
fn an_open_card_is_judged_once() {
    use crate::crew::policy::Class;
    let c = crew();
    let card = |line: &str| Card::Permission { what: line.into(), request: OwnedRequest { kind: OwnedKind::Command(line.into()), cwd: c.folder.clone(), agent_note: None }, lasting: true, summary: None };
    let seen = crate::tui::crew_card::Seen::default();
    let class = |id, line: &str| seen.class(id, &card(line), (&c.folder, &[]));
    assert_eq!(class(1, "ps aux"), Class::Look);
    assert_eq!(class(1, "git push"), Class::Look, "the same card");
    assert_eq!(class(2, "git push"), Class::Sensitive);
}

#[test]
fn a_card_says_what_kind_of_place_it_is_about() {
    let mut c = crew();
    let home = c.f.app.ctx.paths.home.clone();
    let (run, edit) = (|line: &str| OwnedKind::Command(line.into()), |path: &str| OwnedKind::Edit(vec![home.join(path)]));
    for (kind, lasting, says) in [
        (run("ls ~/Work"), true, "run a command outside the project"),
        (run("cat ~/.ssh/id"), true, "run a command that touches a protected place, an account or the system"),
        (run("ps aux"), true, "run a command that looks at this computer"),
        (run("ls ~/Work"), false, "run a command outside the agent's sandbox"),
        (run("git push"), true, "run a command that publishes, deletes or runs an agent"),
        (edit("Work/a.md"), true, "outside the project"),
        (edit(".bashrc"), false, "in a protected place"),
    ] {
        let request = OwnedRequest { kind: kind.clone(), cwd: c.folder.clone(), agent_note: None };
        let card = db::add_card(&c.runner.conn, &c.sid, "executor", 1, &Card::Permission { what: "it".into(), request, lasting, summary: None }).unwrap();
        let out = c.see(120, 30).split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(out.contains(says), "{kind:?}: {out}");
        db::settle(&c.runner.conn, card, None).unwrap();
    }
}

fn save(c: &Crew, recorder: Option<&Recorder>, runtime: Value) {
    let saved = db::load(&c.runner.conn, &c.sid).unwrap();
    let state = db::SavedState { state: saved.state, def: &saved.def, flow: &saved.flow, recorder, runtime };
    db::checkpoint(&c.runner.conn, &c.sid, &state).unwrap();
}

fn in_git(c: &Crew) { assert!(std::process::Command::new("git").args(["init", "-q"]).current_dir(&c.folder).status().unwrap().success()); }

/// A turn that changed two files of the project, as the recorder has it. The folder must be in git before the crew begins.
fn changed(c: &Crew, turn: i64, file: &Path) {
    let paths = &c.f.app.ctx.paths;
    let mut recorder = Recorder::open(&c.folder, paths, &c.sid).unwrap();
    recorder.begin(turn).unwrap();
    std::fs::write(c.folder.join("quota.rs"), "fn quota() {}\n").unwrap();
    let new = std::fs::read_to_string(file).unwrap().replace("old", "new").replace("count = 1", "count = 20").replace("  return list;", "  // The newest first.\n  return list.reverse();");
    std::fs::write(file, new).unwrap();
    let (files, _) = recorder.end(turn).unwrap();
    save(c, Some(&recorder), json!({}));
    let refs = [RefMove { name: "refs/heads/dev".into(), from: Some("1f2e3d4a5b".into()), to: Some("5a6b7c8d9e".into()), commits: None }];
    c.write(Entry::new(Kind::Changes, "").role("coordinator").parent(turn).with(json!({"files": files, "refs": refs})));
}

#[test]
fn changes_view() {
    let mut c = crew();
    in_git(&c);
    let notes = c.folder.join("notes.txt");
    std::fs::write(&notes, "old\n").unwrap();
    let turn = c.asks("change them");
    changed(&c, turn, &notes);
    // An older version also listed files outside git, and what was brought back.
    let old = json!({"path": c.f.dir.path().join("outside.txt"), "status": "M", "added": 1, "removed": 0, "named": true, "undo": "Yes"});
    c.write(Entry::new(Kind::Changes, "").role("coordinator").parent(turn).with(json!({"files": [old], "refs": []})));
    c.write(Entry::new(Kind::Undo, "The user brought back outside.txt as it was before.").parent(turn).with(json!({"path": c.f.dir.path().join("outside.txt")})));
    c.answers(turn, "Changed.");
    c.see(100, 30);
    c.key(KeyCode::Enter);
    c.press('c');
    let out = c.see(100, 30);
    let list = &out[out.find("❯ notes.txt").unwrap()..];
    assert!(["2 files · +2 −1", "quota.rs", "+1 −0  new", "refs/heads/dev", "1f2e3d4 → 5a6b7c8"].iter().all(|text| list.contains(text)), "{out}");
    assert!(!list.contains("outside.txt") && !list.contains("Undo"), "{out}");
    c.key(KeyCode::Down);
    c.key(KeyCode::Enter);
    let out = c.see(100, 30);
    assert!(out.contains("+fn quota() {}") && !out.contains("Changed."), "{out}");
    c.key(KeyCode::Esc);
    // The list stands below the conversation. A file before the chosen one does not take its place.
    let new = json!({"path": c.folder.join("a.rs"), "status": "A", "added": 1, "removed": 0});
    let more = c.write(Entry::new(Kind::Changes, "").role("coordinator").parent(turn).with(json!({"files": [new], "refs": []})));
    let out = c.see(100, 30);
    assert!(out.contains("Changed.") && out.contains("  a.rs") && out.contains("❯ quota.rs"), "{out}");
    // A ref is in sight when it is chosen, and has no diff.
    c.key(KeyCode::Down);
    let out = c.see(100, 30);
    assert!(out.contains("❯ refs/heads/dev") && !out.contains("enter Diff"), "{out}");
    c.key(KeyCode::Enter);
    assert!(c.see(100, 30).contains("❯ refs/heads/dev"));
    c.runner.conn.execute("DELETE FROM crew_events WHERE id=?1", [more]).unwrap();
    c.f.app.show_crew(&c.sid.clone(), false);
    type_str(&mut c.f.app, "/changes");
    c.key(KeyCode::Enter);
    c.key(KeyCode::Down);
    c.key(KeyCode::Up);
    c.key(KeyCode::Enter);
    let out = c.see(100, 30);
    assert!(out.contains("-old") && out.contains("+new"), "{out}");
    c.told_nothing();
}

#[test]
fn changes_loads_diffs_in_the_background_and_scans_aliases_once_per_visit() {
    let mut c = crew();
    in_git(&c);
    let notes = c.folder.join("notes.txt");
    std::fs::write(&notes, "old\n").unwrap();
    let turn = c.asks("change them");
    changed(&c, turn, &notes);
    c.answers(turn, "Changed.");
    let link = c.folder.join(".env");
    std::os::unix::fs::symlink("quota.rs", &link).unwrap();
    c.see(100, 30);
    c.key(KeyCode::Enter);
    c.press('c');
    c.key(KeyCode::Enter);
    assert!(render(&mut c.f.app, 100, 30).contains("Loading diff"));
    assert!(c.see(100, 30).contains("+new"));
    c.key(KeyCode::Esc);
    std::fs::remove_file(link).unwrap();
    c.key(KeyCode::Down);
    c.key(KeyCode::Enter);
    let out = c.see(100, 30);
    assert!(out.contains("secret") && !out.contains("+fn quota"), "{out}");
    c.key(KeyCode::Esc);
    c.key(KeyCode::Esc);
    c.press('c');
    c.key(KeyCode::Down);
    c.key(KeyCode::Enter);
    assert!(c.see(100, 30).contains("+fn quota"));
}

#[test]
fn a_crew_outside_git_says_that_it_follows_no_changes() {
    let mut c = crew();
    let folder = c.f.dir.path().join("plain");
    std::fs::create_dir_all(&folder).unwrap();
    save(&c, Some(&Recorder::open(&folder, &c.f.app.ctx.paths, &c.sid).unwrap()), json!({}));
    for (w, h) in [(120, 30), (50, 30), (160, 8)] {
        type_str(&mut c.f.app, "/changes");
        c.key(KeyCode::Enter);
        let out = c.see(w, h);
        assert!(out.contains("not in a git repository"), "{w}x{h}: {out}");
        c.key(KeyCode::Esc);
    }
}

#[test]
fn a_crew_takes_messages_and_goes_on() {
    let (mut f, sid, folder) = crewed();
    crew_does(&mut f.app, &sid, db::State::Paused);
    for _ in 0..2 { f.app.on_key(code(KeyCode::Enter)); }
    f.app.settle();
    for (w, h) in [(120, 30), (60, 16), (160, 8)] {
        let out = render(&mut f.app, w, h);
        assert!(["build it", "paused", "❯ add the button", "Go on", "List"].iter().all(|text| out.contains(text)), "{w}x{h}: {out}");
    }
    // Letters are text here; the keys of the list do nothing.
    type_str(&mut f.app, "c x 1");
    f.app.on_paste("\nmore");
    let runner = Store::open(&f.app.ctx.paths.db).unwrap();
    let mut c = Crew { f, sid, folder, runner };
    // Without its process the message stays in the line.
    let hosts = c.f.app.hosts.take();
    c.key(KeyCode::Enter);
    let end = Instant::now() + Duration::from_secs(10);
    while c.f.app.msg.as_ref().is_none_or(|msg| !msg.err) {
        assert!(Instant::now() < end, "no error");
        c.f.app.tick_crew();
    }
    let out = render(&mut c.f.app, 120, 30);
    assert!(out.contains("❯ c x 1") && out.contains("more"), "{out}");
    c.f.app.hosts = hosts;
    let (sid, folder) = (c.sid.clone(), c.folder.clone());
    crew_host(&mut c.f, &sid, &folder);
    c.key(KeyCode::Enter);
    assert_eq!(c.told(), Command::Message("c x 1\nmore".into()));
    // An empty line lets a paused crew go on.
    c.see(120, 30);
    c.key(KeyCode::Enter);
    assert_eq!(c.told(), Command::Pause(false));
    c.f.app.on_key(KeyEvent::new(KeyCode::Char('5'), KeyModifiers::CONTROL));
    assert!(matches!(c.f.app.screen, Screen::List) && !c.f.app.quit);
}

#[test]
fn a_refused_message_stands_in_the_line_again() {
    let mut c = crew();
    type_str(&mut c.f.app, "go");
    c.key(KeyCode::Enter);
    let end = Instant::now() + Duration::from_secs(10);
    let id = loop {
        c.f.app.tick_crew();
        if let Some((id, _)) = db::take(&c.runner.conn, &c.sid).unwrap() { break id; }
        assert!(Instant::now() < end, "nothing was sent");
    };
    db::finish(&c.runner.conn, id, &Err(anyhow::anyhow!("the crew is closed"))).unwrap();
    std::thread::sleep(Duration::from_millis(50));
    let out = c.see(100, 30);
    assert!(out.contains("the crew is closed"), "{out}");
    c.f.app.msg = None;
    assert!(c.see(100, 30).contains("❯ go"));
}

#[test]
fn a_refused_command_stands_in_the_line_again() {
    let mut c = crew();
    c.see(100, 30);
    for text in ["/schedule 2h look at the long thing", "/goal all tests pass", "/loop 30m /compact", "/stop"] {
        type_str(&mut c.f.app, text);
        c.key(KeyCode::Enter);
        let id = c.takes();
        std::thread::sleep(Duration::from_millis(50));
        db::finish(&c.runner.conn, id, &Err(anyhow::anyhow!("full"))).unwrap();
        c.see(100, 30);
        assert_eq!(line(&c), text);
        // It is a command still.
        c.key(KeyCode::Enter);
        let id = c.takes();
        db::finish(&c.runner.conn, id, &Ok(())).unwrap();
        std::thread::sleep(Duration::from_millis(50));
        c.see(100, 30);
        assert_eq!(line(&c), "");
    }
    // A long text that was pasted comes back whole, also when the window was left meanwhile.
    let long = "one\ntwo\nthree\nfour\nfive";
    type_str(&mut c.f.app, "/schedule 2h ");
    c.f.app.on_paste(long);
    c.key(KeyCode::Enter);
    let id = c.takes();
    c.key(KeyCode::Esc);
    std::thread::sleep(Duration::from_millis(50));
    db::finish(&c.runner.conn, id, &Err(anyhow::anyhow!("full"))).unwrap();
    c.see(100, 30);
    assert_eq!(line(&c), format!("/schedule 2h {long}"));
}

#[test]
fn failed_messages_wait_behind_a_draft_across_window_changes() {
    let mut c = crew();
    type_str(&mut c.f.app, "first");
    c.key(KeyCode::Enter);
    let first = c.takes();
    type_str(&mut c.f.app, "second");
    c.key(KeyCode::Enter);
    let second = c.takes();
    type_str(&mut c.f.app, "third");
    c.key(KeyCode::Esc);
    assert!(matches!(c.f.app.screen, Screen::List));
    // The threads that sent them may still have their news.
    std::thread::sleep(Duration::from_millis(50));
    for id in [first, second] { db::finish(&c.runner.conn, id, &Err(anyhow::anyhow!("refused"))).unwrap(); }
    // The list hears of it and shows the window with what was typed.
    let out = c.see(100, 30);
    assert!(out.contains("❯ third") && out.contains("2 texts not sent"), "{out}");
    c.key(KeyCode::Enter);
    assert_eq!(c.told(), Command::Message("third".into()));
    assert!(c.see(100, 30).contains("❯ first"));
    c.key(KeyCode::Enter);
    assert_eq!(c.told(), Command::Message("first".into()));
    assert!(c.see(100, 30).contains("❯ second"));
}

#[test]
fn a_message_to_a_stopped_crew_is_not_sent_when_its_window_opens_again() {
    let mut c = crew();
    type_str(&mut c.f.app, "go");
    c.key(KeyCode::Enter);
    let waits = |c: &Crew| c.runner.conn.query_row("SELECT COUNT(*) FROM crew_inbox WHERE status='waits'", [], |row| row.get::<_, i64>(0)).unwrap();
    let end = Instant::now() + Duration::from_secs(10);
    while waits(&c) == 0 { assert!(Instant::now() < end, "nothing was sent"); }
    c.key(KeyCode::Esc);
    std::fs::remove_file(c.f.app.hosts.clone().unwrap().join("c1.json")).unwrap();
    std::thread::sleep(Duration::from_millis(50));
    c.see(100, 30);
    let sid = c.sid.clone();
    c.f.app.show_crew(&sid, false);
    let out = c.see(100, 30);
    assert!(out.contains("❯ go") && out.contains("try again"), "{out}");
    c.told_nothing();
}

#[test]
fn a_question_whose_agent_is_gone_is_not_shown() {
    let mut c = crew();
    let starts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = starts.clone();
    c.f.app.crew_calls.start = std::sync::Arc::new(move |_, _, _| {
        count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        anyhow::bail!("no process in this test")
    });
    c.asks("install it");
    c.asks_for("coordinator", "cargo install x", true);
    let sid = c.sid.clone();
    crew_does(&mut c.f.app, &sid, db::State::NeedsYou);
    let out = c.see(100, 30);
    assert!(out.contains("cargo install x") && out.contains("Whole question") && out.contains(" 1  once"), "{out}");
    std::fs::remove_file(c.f.app.hosts.clone().unwrap().join("c1.json")).unwrap();
    let out = c.see(100, 30);
    assert!(!out.contains("cargo install x") && !out.contains("needs you") && out.contains("stopped") && out.contains("Go on"), "{out}");
    c.f.app.poll_running();
    assert_eq!(c.f.app.state_word(&sid), "stopped");
    std::thread::sleep(Duration::from_millis(310));
    c.press('1');
    c.told_nothing();
    c.key(KeyCode::Backspace);
    c.key(KeyCode::Enter);
    let end = Instant::now() + Duration::from_secs(10);
    while starts.load(std::sync::atomic::Ordering::SeqCst) == 0 { assert!(Instant::now() < end, "nothing was started"); }
}

#[test]
fn a_message_its_process_did_not_take_is_sent_again() {
    let mut c = crew();
    // The next process is one the test makes.
    let starts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (count, sid, folder) = (starts.clone(), c.sid.clone(), c.folder.clone());
    c.f.app.crew_calls.start = std::sync::Arc::new(move |_, dir, args| {
        assert_eq!(args, ["crew", sid.as_str()]);
        count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let info = HostInfo { kind: crate::host::HostKind::Crew, ..crate::running::tests::info("c2", Some(&sid), AgentKind::Claude, &folder) };
        crate::running::tests::put(dir, &info);
        Ok(info)
    });
    type_str(&mut c.f.app, "go");
    c.key(KeyCode::Enter);
    // The window gave it to a process that goes before it takes it.
    let end = Instant::now() + Duration::from_secs(10);
    let waits = |c: &Crew| c.runner.conn.query_row("SELECT id FROM crew_inbox WHERE status='waits'", [], |row| row.get::<_, i64>(0)).ok();
    let first = loop {
        if let Some(id) = waits(&c) { break id; }
        assert!(Instant::now() < end, "nothing was sent");
    };
    std::thread::sleep(Duration::from_millis(50));
    c.f.app.tick_crew();
    assert_eq!(starts.load(std::sync::atomic::Ordering::SeqCst), 0);
    std::fs::remove_file(c.f.app.hosts.clone().unwrap().join("c1.json")).unwrap();
    look(&mut c.f.app);
    let (second, command) = loop {
        // Only the next process takes something.
        if starts.load(std::sync::atomic::Ordering::SeqCst) > 0 && let Some(taken) = db::take(&c.runner.conn, &c.sid).unwrap() { break taken; }
        assert!(Instant::now() < end, "nothing was sent again");
        std::thread::sleep(Duration::from_millis(10));
        c.f.app.tick_crew();
    };
    assert_eq!(command, Command::Message("go".into()));
    assert!(second != first && starts.load(std::sync::atomic::Ordering::SeqCst) == 1, "{first} {second}");
    assert_eq!(db::fate(&c.runner.conn, first).unwrap(), db::Fate::Cancelled);
    db::finish(&c.runner.conn, second, &Ok(())).unwrap();
    c.told_nothing();
}

#[test]
fn a_command_whose_process_went_while_it_did_it_is_not_repeated() {
    // The next process may have marked it already, or none runs.
    for next in [false, true] {
        let mut c = crew();
        type_str(&mut c.f.app, "go");
        c.key(KeyCode::Enter);
        let end = Instant::now() + Duration::from_secs(10);
        while db::take(&c.runner.conn, &c.sid).unwrap().is_none() { assert!(Instant::now() < end, "nothing was sent"); }
        std::thread::sleep(Duration::from_millis(50));
        c.f.app.tick_crew();
        if next { db::cancel_old(&c.runner.conn, &c.sid).unwrap(); } else {
            std::fs::remove_file(c.f.app.hosts.clone().unwrap().join("c1.json")).unwrap();
        }
        let out = c.see(100, 30);
        assert!(out.contains("unknown outcome: look at the log before you repeat it") && !out.contains("try again"), "{next}: {out}");
        c.told_nothing();
    }
}

#[test]
fn what_the_coordinator_left_open_is_listed_once_and_can_go() {
    let mut c = crew();
    let turn = c.asks("install it");
    c.write(Entry::new(Kind::Command, "cargo install").role("coordinator").parent(turn).with(json!({"exit": 101})));
    let mut seen = Seen::default();
    seen.background_failures.insert("t1".into(), "cargo install failed".into());
    save(&c, None, json!({"coordinator": seen}));
    c.write(Entry::new(Kind::Answer, "It broke.").role("coordinator").parent(turn).with(json!({"open": seen.coordinator_items()})));
    c.write(Entry::new(Kind::TurnEnd, "").role("coordinator").parent(turn));
    c.see(100, 30);
    c.key(KeyCode::Enter);
    let out = c.see(100, 30);
    assert!(!out.contains("cargo install failed") && out.contains("How it went · 1 command · ! 1 point not finished") && out.contains("▸ ! 1 point not finished · Coordinator"), "{out}");
    for _ in 0..2 { c.key(KeyCode::Down); }
    c.key(KeyCode::Enter);
    assert_eq!(c.see(100, 30).matches("cargo install failed").count(), 1);
    let next = c.asks("and now?");
    c.answers(next, "Nothing new.");
    assert!(c.see(100, 30).contains("! 1 point not finished · Coordinator"));
    c.press('x');
    assert_eq!(c.told(), Command::Dismiss(0));
}

#[test]
fn a_long_conversation_scrolls_and_stays_at_its_end() {
    let mut c = crew();
    for n in 0..60 {
        let turn = c.asks(&format!("question {n}."));
        c.answers(turn, &format!("answer {n}."));
    }
    let out = c.see(80, 20);
    assert!(out.contains("answer 59.") && !out.contains("answer 50."), "{out}");
    for _ in 0..3 { c.key(KeyCode::PageUp); }
    let out = c.see(80, 20);
    assert!(!out.contains("answer 59.") && out.contains("answer 50."), "{out}");
    // What comes in does not move what the user reads.
    c.asks("one more");
    assert_eq!(c.see(80, 20), out);
    for _ in 0..4 { c.key(KeyCode::PageDown); }
    assert!(c.see(80, 20).contains("❯ one more"));
}

const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\x07\x80\0\0\x04\x38\x08\x02\0\0\0\0\0\0\0";

/// Until a thread has brought what the window waits for.
fn until(c: &mut Crew, what: &str, met: impl Fn(&str) -> bool) -> String {
    let end = Instant::now() + Duration::from_secs(10);
    loop {
        c.f.app.tick_crew();
        let out = render(&mut c.f.app, 100, 30);
        if met(&out) { return out; }
        assert!(Instant::now() < end, "{what}:\n{out}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn line(c: &Crew) -> String { if let Screen::Crew(window) = &c.f.app.screen { window.input.text().into() } else { String::new() } }

fn ctrl_v(c: &mut Crew) { c.f.app.on_key(crossterm::event::KeyEvent::new(KeyCode::Char('v'), crossterm::event::KeyModifiers::CONTROL)); }

fn clip(c: &mut Crew, clip: anyhow::Result<super::super::paste::Clip>) {
    let clip = clip.map_err(|e| e.to_string());
    c.f.app.crew_calls.clipboard = std::sync::Arc::new(move || clip.clone().map_err(anyhow::Error::msg));
}

#[test]
fn at_names_a_skill_or_a_path_in_the_middle_of_a_text() {
    let mut c = crew();
    std::fs::create_dir_all(c.folder.join("src/parts")).unwrap();
    std::fs::write(c.folder.join("src/main.rs"), "").unwrap();
    let skill = c.f.app.ctx.paths.home.join(".claude/skills/omarchy");
    std::fs::create_dir_all(&skill).unwrap();
    std::fs::write(skill.join("SKILL.md"), "---\nname: omarchy\ndescription: The desktop\n---\n").unwrap();
    type_str(&mut c.f.app, "use @oma");
    let out = until(&mut c, "the skill", |out| out.contains("The desktop"));
    assert!(out.contains("❯ omarchy") && out.contains("enter Take") && out.contains("tab Complete"), "{out}");
    c.key(KeyCode::Enter);
    assert_eq!(line(&c), "use @omarchy ");
    c.told_nothing();
    // Into a folder and on.
    type_str(&mut c.f.app, "in @sr");
    until(&mut c, "the folder", |out| out.contains("src/"));
    c.key(KeyCode::Tab);
    assert_eq!(line(&c), "use @omarchy in @src/");
    until(&mut c, "its files", |out| out.contains("src/main.rs") && out.contains("src/parts/"));
    c.key(KeyCode::Down);
    c.key(KeyCode::Tab);
    assert_eq!(line(&c), "use @omarchy in @src/main.rs ");
    // Whole already: enter sends it.
    c.key(KeyCode::Backspace);
    until(&mut c, "the file", |out| out.contains("src/main.rs") && out.contains("enter Send"));
    c.key(KeyCode::Enter);
    assert_eq!(c.told(), Command::Message("use @omarchy in @src/main.rs".into()));
    // Nothing by that name is no obstacle, and esc closes only the list.
    type_str(&mut c.f.app, "@");
    until(&mut c, "the list", |out| out.contains("❯ omarchy"));
    c.key(KeyCode::Esc);
    let out = c.see(100, 30);
    assert!(matches!(c.f.app.screen, Screen::Crew(_)) && !out.contains("The desktop"), "{out}");
    type_str(&mut c.f.app, "nobody");
    c.key(KeyCode::Enter);
    assert_eq!(c.told(), Command::Message("@nobody".into()));
}

#[test]
fn an_image_from_the_clipboard_goes_with_its_message() {
    use super::super::paste::Clip;
    let mut c = crew();
    clip(&mut c, Ok(Clip::Image(PNG.into())));
    type_str(&mut c.f.app, "look at ");
    ctrl_v(&mut c);
    until(&mut c, "the image", |out| out.contains("[Image #1]"));
    // A terminal pastes an empty text for an image.
    c.f.app.on_paste("");
    until(&mut c, "the second image", |out| out.contains("[Image #2]"));
    assert_eq!(line(&c), "look at [Image #1] [Image #2] ");
    // The mark goes as a whole, and its image with it.
    c.key(KeyCode::Backspace);
    c.key(KeyCode::Backspace);
    assert_eq!(line(&c), "look at [Image #1] ");
    type_str(&mut c.f.app, "please");
    super::super::pictures::turn_on(true);
    c.key(KeyCode::Enter);
    let out = render(&mut c.f.app, 100, 30);
    assert!(out.contains("└ [Image #1]") && out.contains("╭────") && !out.contains("[Image #2]"), "{out}");
    super::super::pictures::turn_on(false);
    let Command::Images { text, images, .. } = c.told() else { panic!("no image was sent") };
    assert_eq!((text.as_str(), images.len()), ("look at [Image #1] please", 1));
    assert_eq!(std::fs::read(&images[0]).unwrap(), PNG);
    let takes = c.write(Entry::new(Kind::User, &text).with(json!({"images": images})));
    c.turn("coordinator", None, json!({"takes": takes, "message": text}));
    let out = c.see(100, 30);
    assert!(out.contains("└ [Image #1]") && !out.contains("╭────"), "{out}");
    // One number for one image in the whole conversation. A command takes none, and text is text.
    type_str(&mut c.f.app, "/stop ");
    ctrl_v(&mut c);
    until(&mut c, "the next image", |out| out.contains("[Image #2]"));
    c.key(KeyCode::Enter);
    assert!(render(&mut c.f.app, 100, 30).contains("a command takes no image"));
    c.told_nothing();
    c.f.app.on_key(crossterm::event::KeyEvent::new(KeyCode::Char('u'), crossterm::event::KeyModifiers::CONTROL));
    clip(&mut c, Ok(Clip::Text("two\nlines".into())));
    ctrl_v(&mut c);
    until(&mut c, "the text", |out| out.contains("lines"));
    assert_eq!(line(&c), "two\nlines");
    clip(&mut c, Err(anyhow::anyhow!("the clipboard is empty")));
    ctrl_v(&mut c);
    until(&mut c, "the error", |out| out.contains("the clipboard is empty"));
}

/// A role in the middle of its job: it has said what it does and edits a file.
fn acts(c: &Crew, job: i64, role: &str) {
    let turn = c.write(Entry::new(Kind::Turn, "").role(role).job(Some(job)).with(json!({"agent": "codex"})));
    c.write(Entry::new(Kind::Said, "The server and its tests are done, now the filter and saving on the page.").role(role).job(Some(job)).parent(turn));
    c.write(Entry::new(Kind::Tool, &c.folder.join("public/app.js").to_string_lossy()).role(role).job(Some(job)).parent(turn).with(json!({"id": "t1", "name": "Edit"})));
}

#[test]
fn a_long_command_shows_its_start_and_enter_all_of_it() {
    let mut c = crew();
    let line = (1..=40).map(|n| format!("echo row-{n}-")).collect::<Vec<_>>().join("\n");
    c.asks_for("executor", &line, true);
    let out = c.see(100, 40);
    assert!(out.contains("row-2-") && !out.contains("row-3-") && out.contains("… 38 more rows · enter shows all"), "{out}");
    c.key(KeyCode::Enter);
    let out = c.see(100, 60);
    assert!(out.contains("row-3-") && out.contains("row-40-") && !out.contains("more rows"), "{out}");
}

#[test]
fn a_message_the_crew_works_on_is_not_without_an_answer() {
    let mut c = crew();
    let first = c.asks("first");
    db::set_state(&c.runner.conn, &c.sid, db::State::Works).unwrap();
    c.write(Entry::new(Kind::Said, "I look at it.").role("coordinator").parent(first));
    c.write(Entry::new(Kind::User, "second"));
    let out = c.see(100, 30);
    assert!(!out.contains("no answer") && out.contains("the crew reads this next") && out.contains("I look at it."), "{out}");
}

#[test]
fn what_the_mouse_is_on_stands_out() {
    let mut c = crew();
    c.f.app.ctx.cfg.frag.mouse = true;
    c.asks_for("executor", "a command", true);
    c.see(120, 30);
    let still = render_buffer(&mut c.f.app, 120, 30);
    let bright = |c: &mut Crew| {
        let now = render_buffer(&mut c.f.app, 120, 30);
        let changed: Vec<_> = now.content.iter().zip(&still.content).filter(|(now, still)| now.style() != still.style()).collect();
        assert!(changed.iter().all(|(now, still)| now.bg == still.bg && now.symbol() == still.symbol()), "only the letters change");
        assert!(changed.iter().all(|(now, _)| now.fg == ratatui::style::Color::Yellow && now.modifier.contains(ratatui::style::Modifier::UNDERLINED)
            || now.fg == ratatui::style::Color::Reset && now.modifier.contains(ratatui::style::Modifier::REVERSED)));
        changed.iter().map(|(now, _)| now.symbol().to_owned()).collect::<String>()
    };
    assert_eq!(bright(&mut c), "");
    let (x, y) = locate(&mut c.f.app, "until the crew ends");
    let move_to = |c: &mut Crew, x, y| c.f.app.drag_mouse(crossterm::event::MouseEvent { kind: crossterm::event::MouseEventKind::Moved, column: x, row: y, modifiers: crossterm::event::KeyModifiers::NONE });
    assert!(move_to(&mut c, x, y) && bright(&mut c).trim_start_matches(['[', '2', ']', ' ']) == "until the crew ends");
    assert!(!move_to(&mut c, x + 1, y), "the same thing needs no new frame");
    assert!(move_to(&mut c, 50, 5) && bright(&mut c).is_empty());
    move_to(&mut c, x, y);
    c.f.app.mouse.cancel_press();
    assert_eq!(bright(&mut c), "", "a key takes over");
}

/// The spaces of a chosen tab change with its letters.
#[test]
fn a_button_below_the_mouse_changes_as_a_whole() {
    let mut f = fx();
    f.app.ctx.cfg.frag.mouse = true;
    let (x, y) = locate(&mut f.app, "Active");
    f.app.drag_mouse(crossterm::event::MouseEvent { kind: crossterm::event::MouseEventKind::Moved, column: x, row: y, modifiers: KeyModifiers::NONE });
    let buffer = render_buffer(&mut f.app, 120, 30);
    let tab: Vec<_> = (0..120).map(|x| &buffer[(x, y)]).filter(|cell| cell.modifier.contains(ratatui::style::Modifier::REVERSED)).collect();
    let text: String = tab.iter().map(|cell| cell.symbol()).collect();
    assert!(text.starts_with(" Active ") && text.ends_with(' '), "{text:?}");
    assert!(tab.iter().all(|cell| cell.fg == ratatui::style::Color::Reset), "{tab:?}");
}

#[test]
fn a_role_that_works_says_what_it_does() {
    let mut c = crew();
    c.asks("build it");
    c.job(1, "executor", JobState::Runs, None);
    acts(&c, 1, "executor");
    for (w, h) in [(120, 30), (60, 16), (50, 30)] {
        let out = c.see(w, h);
        assert!(out.contains("⣾ Executor") && out.contains("edits public/") && (w < 100 || out.contains("The server and its tests are done")), "{w}x{h}: {out}");
    }
}

/// The plan of a role: three steps of five are done.
fn plans(c: &Crew, job: i64, role: &str) {
    let steps = ["server.js and the REST API", "Save to a file", "Tests of the API", "Filter and save the tasks on the page", "The look on a phone"];
    for done in 0..=3 {
        let steps: Vec<Value> = steps.iter().enumerate().map(|(at, text)| json!({"text": text, "state": if at < done { "done" } else if at == done { "doing" } else { "todo" }})).collect();
        c.write(Entry::new(Kind::Plan, "").role(role).job(Some(job)).with(json!({"steps": steps})));
    }
}

#[test]
fn a_plan_shows_how_far_a_role_is() {
    let mut c = crew();
    c.asks("build it");
    c.job(1, "executor", JobState::Runs, None);
    acts(&c, 1, "executor");
    plans(&c, 1, "executor");
    for (w, h) in [(160, 8), (120, 30), (60, 16), (50, 30)] {
        let out = c.see(w, h);
        assert!(out.contains("━━━━━━────  3 of 5  Filter and save"), "{w}x{h}: {out}");
    }
    for _ in 0..2 { c.key(KeyCode::Up); }
    c.key(KeyCode::Enter);
    let out = c.see(100, 30);
    assert!(out.contains("Steps ─") && out.contains(" 3/5") && out.contains("✓ Tests of the API") && out.contains("⣾ Filter and save") && out.contains("· The look on a phone"), "{out}");
}

/// What a role says on its way is not cut, and the card of a command says in plain words what it does.
#[test]
fn the_words_of_a_role_and_of_a_card_are_whole() {
    let mut c = crew();
    c.asks("build it");
    c.job(1, "executor", JobState::Runs, None);
    db::set_state(&c.runner.conn, &c.sid, db::State::Works).unwrap();
    let turn = c.turn("executor", Some(1), json!({"agent": "codex"}));
    let said = "The mouse was in use, so the guard stopped the run. I try again once the pointer has been still for a while, and then I look at the log of the shell to see the last word.";
    c.write(Entry::new(Kind::Said, said).role("executor").job(Some(1)).parent(turn));
    for (w, h) in [(160, 20), (60, 30), (50, 30)] {
        let out = c.see(w, h);
        assert!(out.split_whitespace().collect::<Vec<_>>().join(" ").contains("still for a while") && out.contains("last word.") || w < 60 && out.contains("word."), "{w}: {out}");
    }
    let line = "cd ~/x && for f in a b c; do cp -p $f.bak $f; done\necho 1\necho 2\necho 3\necho 4";
    let card = c.asks_for("executor", line, true);
    let out = c.see(100, 30);
    assert!(out.contains("wants to run") && !out.contains("Puts the three files back"), "{out}");
    db::explain_card(&c.runner.conn, card, "Puts the three files back from their copies in ~/x.").unwrap();
    for (w, h) in [(120, 30), (100, 20)] {
        let out = c.see(w, h);
        let at = |text: &str| out.find(text).unwrap_or_else(|| panic!("no {text}: {out}"));
        assert!(at("wants to run") < at("Puts the three files back") && at("Puts the three files back") < at("cp -p") && at("cp -p") < at(" 1  once"), "{out}");
    }
    // With little room the command stays rather than what is said about it.
    let out = c.see(100, 9);
    assert!(out.contains("cd ~/x") && !out.contains("Puts the three"), "{out}");
    // Whoever has answered needs no words any more.
    db::settle(&c.runner.conn, card, None).unwrap();
    db::explain_card(&c.runner.conn, card, "late").unwrap();
    let left: String = c.runner.conn.query_row("SELECT payload_json FROM crew_inbox WHERE id=?1", [card], |row| row.get(0)).unwrap();
    assert!(!left.contains("late"));
}

#[test]
fn the_details_say_why_something_was_refused() {
    let mut c = crew();
    c.asks("look");
    c.job(1, "executor", JobState::Runs, None);
    let turn = c.turn("executor", Some(1), json!({"agent": "codex"}));
    for (what, by) in [("vendor-tool x", json!({"Frag": "nobody knows it: the purpose is unclear"})), ("one\ntwo", json!("Access"))] {
        c.write(Entry::new(Kind::Refused, what).role("executor").job(Some(1)).parent(turn).with(json!({"by": by})));
    }
    c.see(120, 30);
    c.key(KeyCode::Up);
    c.key(KeyCode::Enter);
    let out = c.see(120, 30);
    assert!(out.contains("refused: vendor-tool x") && out.contains("because: nobody knows it: the purpose is unclear") && out.contains("because: it may only read or test"), "{out}");
}

/// The details tell the steps as they came, and below them what is done now. A long thought folds.
#[test]
fn the_details_go_down_to_what_is_done_now() {
    let mut c = crew();
    c.asks("build it");
    c.job(1, "executor", JobState::Runs, None);
    db::set_state(&c.runner.conn, &c.sid, db::State::Works).unwrap();
    let turn = c.turn("executor", Some(1), json!({"agent": "codex"}));
    let step = |kind, text: &str| c.write(Entry::new(kind, text).role("executor").job(Some(1)).parent(turn).with(json!({"exit": 0})));
    step(Kind::Thinking, "A short thought.");
    step(Kind::Said, "First words.");
    let long: Vec<String> = (1..=9).map(|n| format!("- thought {n}")).collect();
    step(Kind::Thinking, &long.join("\n"));
    step(Kind::Command, "node --test");
    c.see(120, 30);
    c.key(KeyCode::Up);
    c.key(KeyCode::Enter);
    let out = c.see(120, 30);
    let at = |out: &str, text: &str| out.find(text).unwrap_or_else(|| panic!("no {text}: {out}"));
    let rows = ["works", "A short thought.", "First words.", "▸ Thinking · 9 lines", "thought 2", "$ node --test", "⣾ Executor  "].map(|text| at(&out, text));
    assert!(rows.is_sorted() && !out.contains("thought 3") && out.contains("t Unfold thinking"), "{out}");
    for (w, h) in [(160, 8), (60, 16), (50, 30)] {
        let out = c.see(w, h);
        assert!(out.contains("$ node --test") && out.contains("⣾ Executor  "), "{w}x{h}: {out}");
    }
    // A click unfolds that one, `t` all of them.
    let place = locate(&mut c.f.app, "Thinking · 9 lines");
    click(&mut c.f.app, place);
    let out = c.see(120, 30);
    assert!(out.contains("▾ Thinking") && out.contains("thought 9") && out.contains("t Fold thinking"), "{out}");
    c.key(KeyCode::Char('t'));
    assert!(!c.see(120, 30).contains("thought 3"));
    c.key(KeyCode::Char('t'));
    assert!(c.see(120, 30).contains("thought 9"));
}

/// Who is at the end sees what comes, who reads further up keeps their place. What is done now stays in sight for both.
#[test]
fn the_details_follow_at_the_end() {
    let mut c = crew();
    let first = c.asks("build it");
    c.job(1, "executor", JobState::Runs, None);
    db::set_state(&c.runner.conn, &c.sid, db::State::Works).unwrap();
    let turn = c.turn("executor", Some(1), json!({"agent": "codex"}));
    let says = |c: &mut Crew, text: &str| {
        c.write(Entry::new(Kind::Said, text).role("executor").job(Some(1)).parent(turn));
        c.f.app.poll_running();
    };
    says(&mut c, "Word 0.");
    c.see(120, 16);
    c.key(KeyCode::Up);
    c.key(KeyCode::Enter);
    // It fits, and the line of the present stands right below it.
    let out = c.see(120, 24);
    let row = |out: &str, text: &str| out.lines().position(|line| line.contains(text)).unwrap_or_else(|| panic!("no {text}: {out}"));
    assert!(row(&out, "⣾ Executor  ") == row(&out, "Word 0.") + 2 && !out.contains("end Newest"), "{out}");
    for n in 1..=20 { says(&mut c, &format!("Word {n}.")); }
    for h in 1..8 { c.see(60, h); }
    for (w, h) in [(160, 8), (120, 16), (60, 16), (50, 30)] {
        let out = c.see(w, h);
        assert!(out.contains("Word 20.") && row(&out, "Word 20.") < row(&out, "⣾ Executor  ") && !out.contains("end Newest"), "{w}x{h}: {out}");
    }
    c.see(120, 16);
    for _ in 0..4 { c.key(KeyCode::Up); }
    let words = |out: &str| out.lines().filter(|line| line.contains("Word ")).map(str::to_owned).collect::<Vec<_>>();
    let before = words(&c.see(120, 16));
    says(&mut c, "Word 21.");
    let out = c.see(120, 16);
    assert!(words(&out) == before && !out.contains("Word 21.") && out.contains("⣾ Executor  ") && out.contains("end Newest"), "{before:?}\n{out}");
    // Down to the end by steps or at once, and it follows again.
    for keys in [vec![KeyCode::Down; 6], vec![KeyCode::Home, KeyCode::End]] {
        for key in keys { c.key(key); c.see(120, 16); }
        says(&mut c, "Newest words.");
        let out = c.see(120, 16);
        assert!(out.contains("Newest words.") && !out.contains("end Newest"), "{out}");
        c.key(KeyCode::PageUp);
        assert!(c.see(120, 16).contains("end Newest"));
        c.key(KeyCode::PageDown);
    }
    // Why it does not go on stands there too.
    for (state, says) in [(db::State::Paused, "■ paused"), (db::State::Waits, "◌ waits for a quota")] {
        db::set_state(&c.runner.conn, &c.sid, state).unwrap();
        c.f.app.poll_running();
        let out = c.see(120, 16);
        assert!(out.contains(says) && !out.contains("⣾"), "{out}");
    }
    let card = c.asks_for("executor", "cargo install x", true);
    db::set_state(&c.runner.conn, &c.sid, db::State::Asks).unwrap();
    c.f.app.poll_running();
    let out = c.see(120, 16);
    assert!(row(&out, "⣾ Executor  ") + 1 == row(&out, "◌ waits for your answer"), "{out}");
    db::settle(&c.runner.conn, card, None).unwrap();
    // Its end is seen too, and with it the line goes. Opened again the page begins at its start.
    db::set_state(&c.runner.conn, &c.sid, db::State::Idle).unwrap();
    c.runner.conn.execute("UPDATE crew_jobs SET status='done', ended_at=started_at+1000", []).unwrap();
    let out = c.see(120, 16);
    assert!(out.contains("Newest words.") && !out.contains("⣾"), "{out}");
    c.write(Entry::new(Kind::TurnEnd, "").role("executor").job(Some(1)).parent(turn));
    c.answers(first, "Built.");
    c.key(KeyCode::Esc);
    c.see(120, 30);
    c.key(KeyCode::Enter);
    c.see(120, 30);
    for _ in 0..2 { c.key(KeyCode::Down); }
    c.key(KeyCode::Enter);
    let out = c.see(120, 16);
    assert!(out.contains("Executor · Codex") && out.contains("✓ done") && !out.contains("Newest words."), "{out}");
}

/// A turn that took 24 minutes, as its events tell it.
fn long_work(c: &Crew, ask: &str, answer: &str) {
    let turn = c.asks(ask);
    let tests = |job, role: &str, exit: i64| _ = c.write(Entry::new(Kind::Command, "node --test").role(role).job(Some(job)).with(json!({"exit": exit})));
    let files = |job, names: &[&str]| {
        let files: Vec<Value> = names.iter().map(|name| json!({"path": c.folder.join(name), "named": true})).collect();
        c.write(Entry::new(Kind::Changes, "").role("executor").job(Some(job)).with(json!({"files": files})));
    };
    let jobs: [(&str, &str, &[&str], Option<i64>); 5] = [("executor", "The server and its API\nwith all details", &["server.js", "store.js"], None), ("executor", "The page", &["public/index.html", "public/app.js", "public/style.css"], None),
        ("tester", "", &[], Some(1)), ("executor", "Repair the filter", &["public/app.js"], None), ("tester", "", &[], Some(0))];
    for (at, (role, told, changed, exit)) in jobs.into_iter().enumerate() {
        let id = at as i64 + 1;
        c.job(id, role, JobState::Done, Some(report(Outcome::Done, "", &[])));
        c.runner.conn.execute("UPDATE crew_events SET text=?1 WHERE kind='job' AND task_id=?2", rusqlite::params![told, id]).unwrap();
        let work = c.turn(role, Some(id), json!({}));
        if !changed.is_empty() { files(id, changed); }
        if let Some(exit) = exit { tests(id, role, exit); }
        c.write(Entry::new(Kind::TurnEnd, "").role(role).job(Some(id)).parent(work));
        c.runner.conn.execute("UPDATE crew_events SET ts=ts-?1 WHERE kind='turn' AND task_id=?2", rusqlite::params![(23 - 5 * at as i64) * 60_000, id]).unwrap();
    }
    c.runner.conn.execute("UPDATE crew_events SET ts=ts-24*60000 WHERE id<=?1", [turn]).unwrap();
    c.answers(turn, answer);
}

#[test]
fn how_it_went_is_one_line_that_unfolds() {
    let mut c = crew();
    db::set_state(&c.runner.conn, &c.sid, db::State::Idle).unwrap();
    long_work(&c, "build it", "It is done.");
    c.f.app.poll_running();
    let out = c.see(120, 40);
    let at = |out: &str, text: &str| out.find(text).unwrap_or_else(|| panic!("no {text}: {out}"));
    assert!(at(&out, "It is done.") < at(&out, "▸ How it went · 24 min · 5 jobs · 205k tokens · tests passed") && !out.contains("gave 5 jobs") && out.contains("enter Open"), "{out}");
    c.key(KeyCode::Enter);
    let out = c.see(120, 40);
    let rows = ["▾ How it went · 24 min", "· Coordinator  Claude  gave 5 jobs", "✓ Executor     Codex   server.js, store.js", "! Tester       Claude  node --test: failed (exit 1)", "✓ Executor     Codex   public/app.js",
        "✓ Tester       Claude  node --test: passed", "Whole conversation of the crew"].map(|row| at(&out[at(&out, "▾ How it went")..], row));
    assert!(rows.is_sorted() && out.contains("41k") && out.contains("enter Fold") && !out.contains("with all details"), "{out}");
    // Each row leads to its job, the last one to everything, and the line stays unfolded.
    for _ in 0..2 { c.key(KeyCode::Down); }
    c.key(KeyCode::Enter);
    let out = c.see(120, 40);
    assert!(out.contains("Executor · Codex") && out.contains("40k new input") && !out.contains("exit 1"), "{out}");
    c.key(KeyCode::Esc);
    for _ in 0..5 { c.key(KeyCode::Down); }
    c.key(KeyCode::Enter);
    let out = c.see(120, 60);
    assert!(out.contains("with all details") && out.contains("exit 1") && out.contains("It is done."), "{out}");
    c.key(KeyCode::Esc);
    assert!(c.see(120, 40).contains("▾ How it went"));
    for _ in 0..7 { c.key(KeyCode::Up); }
    c.key(KeyCode::Enter);
    assert!(c.see(120, 40).contains("▸ How it went"));
    // What comes out of it is in sight in a small window too.
    for (w, h) in [(160, 8), (60, 16), (50, 30)] {
        c.key(KeyCode::Enter);
        let out = c.see(w, h);
        assert!(out.contains("Whole conversation") || h == 8 && out.contains("▾ How it went"), "{w}x{h}: {out}");
        c.key(KeyCode::Enter);
        assert!(c.see(w, h).contains("▸ How it went"), "{w}x{h}");
    }
    // An answer without work behind it has none, and enter shows all of its turn.
    c.key(KeyCode::Esc);
    let turn = c.asks("and this");
    c.write(Entry::new(Kind::Said, "I look.").role("coordinator").parent(turn));
    c.answers(turn, "Sure.");
    assert_eq!(c.see(120, 60).matches("How it went").count(), 1);
    c.key(KeyCode::Enter);
    assert!(c.see(120, 60).contains("I look."));
}

/// Work of the Coordinator alone unfolds like that of the roles, and all of it says what it cost.
#[test]
fn how_much_was_used_stands_with_the_work() {
    let mut c = crew();
    let used = |new: u64, out: u64| json!({"tokens": {"new": new, "cached": 1_000_000, "out": out}});
    let turn = c.asks("look at the comments");
    for line in ["gh pr list", "gh pr view 22"] { c.write(Entry::new(Kind::Command, line).role("coordinator").parent(turn).with(json!({"exit": 0}))); }
    c.write(Entry::new(Kind::TurnEnd, "").role("coordinator").parent(turn).with(used(20_000, 4_000)));
    c.write(Entry::new(Kind::Answer, "Two new ones.").role("coordinator").parent(turn).with(json!({"open": []})));
    c.runner.conn.execute("UPDATE crew_events SET ts=ts-78000 WHERE id<=?1", [turn]).unwrap();
    assert!(c.see(100, 30).contains("▸ How it went · 1 min · 2 commands · 24k tokens"));
    c.key(KeyCode::Enter);
    let out = c.see(100, 30);
    let row = out.lines().find(|line| line.contains("2 commands") && !line.contains("How")).unwrap_or_else(|| panic!("{out}"));
    assert!(row.contains("Coordinator  Claude") && row.trim_end().ends_with("1 min    24k") && out.contains("Whole conversation of the crew"), "{out}");
    // Its own page, then all of it.
    for head in ["1 min · 20k new input · 1000k cached input · 4k output", "Coordinator  20k new input · 1000k cached input · 4k output"] {
        c.key(KeyCode::Down);
        c.key(KeyCode::Enter);
        let out = c.see(100, 30);
        assert!(out.contains(head) && out.contains("gh pr view 22") && out.contains("esc Back"), "{out}");
        c.key(KeyCode::Esc);
        assert!(c.see(100, 30).contains("▾ How it went"));
    }
    // With roles each is named once, with all it used.
    let next = c.asks("build it");
    for (id, role) in [(1, "executor"), (2, "tester"), (3, "executor")] { c.job(id, role, JobState::Done, Some(report(Outcome::Done, "", &[]))); }
    c.write(Entry::new(Kind::TurnEnd, "").role("coordinator").parent(next).with(used(1_000, 1_000)));
    c.write(Entry::new(Kind::Answer, "Built.").role("coordinator").parent(next).with(json!({"open": []})));
    c.key(KeyCode::Esc);
    assert!(c.see(100, 40).contains("▸ How it went · 3 jobs · 125k tokens"));
    c.key(KeyCode::Enter);
    c.see(100, 40);
    for _ in 0..5 { c.key(KeyCode::Down); }
    c.key(KeyCode::Enter);
    for w in [50, 60, 100, 160] {
        let out = c.see(w, 60);
        assert!(out.contains("Tokens ─") && out.contains(" 125k") && out.contains("Executor     80k new input"), "{w}: {out}");
    }
}

#[test]
fn work_opens_while_it_runs() {
    let mut c = crew();
    c.f.app.ctx.cfg.frag.mouse = true;
    let turn = c.asks("build it");
    db::set_state(&c.runner.conn, &c.sid, db::State::Works).unwrap();
    c.write(Entry::new(Kind::Said, "I read the project.").role("coordinator").parent(turn));
    // The Coordinator alone.
    for by_mouse in [true, false] {
        assert!(!c.see(120, 30).contains("How it went"));
        if by_mouse {
            let at = locate(&mut c.f.app, "Coordinator (Claude)");
            click(&mut c.f.app, at);
        } else {
            c.key(KeyCode::Up);
            c.key(KeyCode::Enter);
        }
        let out = c.see(120, 30);
        assert!(out.contains("I read the project.") && out.contains("esc Back") && !out.contains("(Claude)"), "{out}");
        c.key(KeyCode::Esc);
    }
    c.key(KeyCode::Esc);
    // A role that works, and one that has ended before the answer.
    c.job(1, "executor", JobState::Done, None);
    c.job(2, "tester", JobState::Runs, None);
    let work = c.turn("tester", Some(2), json!({}));
    c.write(Entry::new(Kind::Said, "I try the page.").role("tester").job(Some(2)).parent(work));
    let out = c.see(120, 30);
    assert!(out.contains("✓ Executor") && !out.contains("How it went"), "{out}");
    let at = locate(&mut c.f.app, "Tester       Claude");
    click(&mut c.f.app, at);
    let out = c.see(120, 30);
    assert!(out.contains("Tester · Claude") && out.contains("I try the page.") && !out.contains("I read the project."), "{out}");
    // It stays open and goes on.
    c.write(Entry::new(Kind::Said, "I found something.").role("tester").job(Some(2)).parent(work));
    assert!(c.see(120, 30).contains("I found something."));
    c.key(KeyCode::Esc);
    // Enter alone opens all of it.
    c.key(KeyCode::Enter);
    let out = c.see(120, 60);
    assert!(out.contains("I read the project.") && out.contains("I try the page."), "{out}");
}

#[test]
fn what_was_done_before_a_question_can_be_read() {
    let mut c = crew();
    let turn = c.asks("install it");
    c.write(Entry::new(Kind::Said, "I look at the project.").role("coordinator").parent(turn));
    c.asks_for("coordinator", "cargo install --path .", true);
    db::set_state(&c.runner.conn, &c.sid, db::State::NeedsYou).unwrap();
    assert!(c.see(100, 30).contains("waits for your answer"));
    c.key(KeyCode::Up);
    c.key(KeyCode::Enter);
    assert!(c.see(100, 30).contains("I look at the project."));
}

#[test]
fn the_arrows_reach_every_row_while_a_job_waits() {
    let mut c = crew();
    c.asks("build it");
    c.job(1, "executor", JobState::Waits, None);
    db::set_state(&c.runner.conn, &c.sid, db::State::Waits).unwrap();
    c.write(Entry::new(Kind::User, "and this"));
    let out = c.see(100, 30);
    assert!(out.contains("waits for a quota") && !out.contains("no answer"), "{out}");
    c.key(KeyCode::Up);
    assert!(c.see(100, 30).lines().any(|line| line.contains("▌") && line.contains("waits for a quota")));
    c.key(KeyCode::Up);
    assert!(c.see(100, 30).lines().any(|line| line.contains("▌") && line.contains("Executor")));
    for _ in 0..2 { c.key(KeyCode::Down); }
    assert!(!c.see(100, 30).contains("▌"));
}

#[test]
fn points_without_work_behind_them_have_a_line_too() {
    let mut c = crew();
    let turn = c.asks("start the server");
    c.answers(turn, "It runs.");
    let mut seen = Seen::default();
    seen.background_failures.insert("t1".into(), "npm run dev failed".into());
    save(&c, None, json!({"coordinator": seen}));
    let out = c.see(100, 30);
    assert!(out.contains("▸ How it went · ! 1 point not finished"), "{out}");
    c.key(KeyCode::Enter);
    c.see(100, 30);
    c.key(KeyCode::Down);
    c.press('x');
    assert_eq!(c.told(), Command::Dismiss(0));
}

#[test]
fn time_and_tokens_stand_whole_or_not_at_all() {
    let mut c = crew();
    long_work(&c, "build it", "It is done.");
    c.see(100, 40);
    c.key(KeyCode::Enter);
    for w in 50..=100 {
        let out = c.see(w, 40);
        for line in out.lines().filter(|line| line.contains("Executor") || line.contains("Tester")) {
            assert!(line.trim_end().ends_with("41k") || !line.contains("0 s"), "{w}: {out}");
        }
        assert!(out.contains("failed (exit 1)"), "{w}: {out}");
    }
}

#[test]
fn only_what_opens_something_is_a_target() {
    let mut c = crew();
    c.f.app.ctx.cfg.frag.mouse = true;
    let turn = c.asks(&(1..=9).map(|n| format!("line {n}")).collect::<Vec<_>>().join("\n"));
    c.job(1, "executor", JobState::Done, Some(report(Outcome::Done, "", &[])));
    c.answers(turn, "All there.");
    c.see(120, 30);
    for text in ["line 3", "All there."] {
        let at = locate(&mut c.f.app, text);
        click(&mut c.f.app, at);
        let out = c.see(120, 30);
        assert!(out.contains("▸ How it went") && !out.contains("▌"), "{text}: {out}");
    }
    // The rest of a long message opens all of it.
    let at = locate(&mut c.f.app, "…");
    click(&mut c.f.app, at);
    let out = c.see(120, 30);
    assert!(out.contains("line 9") && !out.contains("All there."), "{out}");
}

fn contexts(c: &Crew) {
    let made = chrono::Local::now().timestamp_millis();
    save(c, None, json!({"contexts": {"coordinator": {"used": 37_000, "size": 1_000_000}, "executor": {"used": 164_000, "size": 258_000, "room_at": made}, "reviewer": {"used": 23_000, "size": 1_000_000}}}));
}

#[test]
fn context_shows_how_full_each_role_is_and_makes_room() {
    let mut c = crew();
    contexts(&c);
    look(&mut c.f.app);
    type_str(&mut c.f.app, "/context");
    c.key(KeyCode::Enter);
    let out = c.see(100, 20);
    let line = |out: &str, role: &str| out.lines().find(|line| line.contains(role)).unwrap_or_else(|| panic!("no {role}: {out}")).to_owned();
    // The conversation stays in sight.
    assert!(out.contains("add the button") && out.contains("   context") && out.contains("Make room"), "{out}");
    assert!(line(&out, "Coordinator").trim() == format!("❯ Coordinator  Claude  {}   4%  37k of 1M", "█".repeat(20)), "{out}");
    let executor = line(&out, "Executor");
    assert!(executor.contains("Codex") && executor.contains("█  64%  164k of 258k  made room "), "{out}");
    assert!(line(&out, "Planner").trim() == "Planner      Claude  not known yet", "{out}");
    for (w, h) in SIZES { assert!(line(&c.see(w, h), "Coordinator").contains("37k of 1M"), "{w}x{h}"); }
    let out = c.see(46, 24);
    assert!(line(&out, "Executor").contains("164k of 258k") && !out.contains("made room"), "{out}");
    // The Executor stands behind the Coordinator.
    c.key(KeyCode::Down);
    c.key(KeyCode::Enter);
    assert_eq!(c.told(), Command::MakeRoom { role: "executor".into() });
    // While it does, the list and the conversation say so.
    let turn = c.turn("executor", None, json!({"room": true, "own": true}));
    db::set_state(&c.runner.conn, &c.sid, db::State::Works).unwrap();
    let executor = |out: &str| out.lines().rfind(|line| line.contains("Executor")).unwrap().to_owned();
    for (w, h) in [(100, 20), (46, 24)] { let out = c.see(w, h); assert!(executor(&out).contains("makes room"), "{w}x{h}: {out}"); }
    c.key(KeyCode::Esc);
    let out = c.see(100, 20);
    assert!(out.contains("Executor (Codex)  makes room in its context") && !out.contains("PROMPT"), "{out}");
    c.write(Entry::new(Kind::TurnEnd, "").role("executor").parent(turn));
    db::set_state(&c.runner.conn, &c.sid, db::State::Idle).unwrap();
    assert!(!c.see(100, 20).contains("makes room"));
    // Antigravity can be asked like the others.
    type_str(&mut c.f.app, "/context");
    c.key(KeyCode::Enter);
    for _ in 0..4 { c.key(KeyCode::Down); }
    let names = c.see(100, 20);
    assert!(names.contains("❯ Tester"), "{names}");
    c.key(KeyCode::Up);
    c.key(KeyCode::Enter);
    assert_eq!(c.told(), Command::MakeRoom { role: "reviewer".into() });
}

/// What a skill of the Coordinator looks like.
fn a_skill(c: &Crew, name: &str) {
    let skill = c.f.app.ctx.paths.home.join(".claude/skills").join(name);
    std::fs::create_dir_all(&skill).unwrap();
    std::fs::write(skill.join("SKILL.md"), format!("---\nname: {name}\ndescription: About {name}\n---\n")).unwrap();
}

#[test]
fn the_at_list_never_outlives_its_word() {
    let mut c = crew();
    std::fs::create_dir_all(c.folder.join("src")).unwrap();
    type_str(&mut c.f.app, "/rename @src");
    until(&mut c, "the folder", |out| out.contains("src/"));
    c.key(KeyCode::Enter);
    assert!(!render(&mut c.f.app, 100, 30).contains("src/  "));
    c.key(KeyCode::Tab);
    assert_eq!(line(&c), "");
    // A click leaves the word: tab has nothing to complete there.
    type_str(&mut c.f.app, "look at @sr");
    until(&mut c, "the folder", |out| out.contains("src/"));
    if let Screen::Crew(window) = &mut c.f.app.screen { window.input.place(2); }
    c.key(KeyCode::Tab);
    assert_eq!(line(&c), "look at @sr");
}

#[test]
fn an_image_keeps_its_number_and_goes_when_nobody_needs_it() {
    use super::super::paste::Clip;
    let mut c = crew();
    let copies = |c: &Crew| std::fs::read_dir(c.f.app.ctx.paths.data_dir.join("crew-images").join(&c.sid)).map_or(0, |files| files.count());
    clip(&mut c, Ok(Clip::Image(PNG.into())));
    // A number the text already names is taken.
    c.f.app.on_paste("the log said [Image #1] here: ");
    ctrl_v(&mut c);
    until(&mut c, "the image", |out| out.contains("[Image #2]"));
    ctrl_v(&mut c);
    until(&mut c, "one more", |out| out.contains("[Image #3]"));
    assert_eq!(copies(&c), 2);
    c.key(KeyCode::Backspace);
    c.key(KeyCode::Backspace);
    assert!(!line(&c).contains("[Image #3]"));
    c.key(KeyCode::Enter);
    let Command::Images { text, images, numbers } = c.told() else { panic!("no image was sent") };
    assert_eq!((images.len(), numbers.as_slice(), copies(&c)), (1, &[2][..], 1), "{text}");
    assert!(render(&mut c.f.app, 100, 30).contains("└ [Image #2]"));
    // What was never sent goes when frag closes; what was sent stays.
    until(&mut c, "an empty line", |_| true);
    ctrl_v(&mut c);
    until(&mut c, "the next", |out| out.contains("[Image #3]") || out.contains("[Image #4]"));
    assert_eq!(copies(&c), 2);
    c.f.app.shutdown();
    assert_eq!(copies(&c), 1);
}

#[test]
fn loaded_skills_stand_below_the_message() {
    let mut c = crew();
    let turn = c.asks("make it pretty");
    c.write(Entry::new(Kind::Tool, "omarchy").role("coordinator").parent(turn).with(json!({"id": "1", "name": "Skill"})));
    c.write(Entry::new(Kind::Tool, "sed -n 1,80p '/home/x/.agents/skills/frontend-design/SKILL.md'").role("executor").parent(turn).with(json!({"id": "2", "name": "shell"})));
    c.write(Entry::new(Kind::Tool, "omarchy").role("executor").parent(turn).with(json!({"id": "3", "name": "Skill"})));
    c.write(Entry::new(Kind::Tool, "find . -name SKILL.md").role("executor").parent(turn).with(json!({"id": "4", "name": "shell"})));
    let out = c.see(100, 30);
    assert!(out.contains("└ Skills: omarchy, frontend-design (Executor)"), "{out}");
}

#[test]
fn usage_lists_the_limits_and_opens_the_statistics_of_an_agent() {
    let mut c = crew();
    let fake = std::sync::Arc::new(crate::live::tests::Fake::default());
    let resets = [Some(crate::model::now_ms() + 2 * 3_600_000), Some(crate::model::now_ms() + 3 * 86_400_000)];
    *fake.resets_at_ms.lock().unwrap() = resets;
    let [soon, later] = resets.map(|at| crate::usage::format_until(at, crate::model::now_ms()));
    c.f.app.live = crate::live::Live::with(fake.clone());
    type_str(&mut c.f.app, "/usage");
    c.key(KeyCode::Enter);
    let agents = c.f.app.ctx.cfg.enabled_agents();
    assert!(agents.len() > 1);
    let end = Instant::now() + Duration::from_secs(5);
    while agents.iter().any(|agent| matches!(c.f.app.live.quota(*agent), crate::live::State::Loading)) {
        assert!(Instant::now() < end, "the list asks for the limits");
        c.f.app.tick_live(crate::model::now_ms());
        std::thread::sleep(Duration::from_millis(5));
    }
    for (w, h) in SIZES {
        let out = c.see(w, h);
        assert!(["❯ Claude", "5h ", "7d ", "50%", "10%", "limits · live", "enter Statistics", "r Refresh", &soon, &later].iter().all(|text| out.contains(text)), "{w}x{h}: {out}");
    }
    let out = c.see(120, 30);
    assert!(agents.iter().all(|agent| out.contains(agent.name())) && out.contains("add the button") && c.f.app.dialog.is_none(), "{out}");
    c.key(KeyCode::Down);
    c.key(KeyCode::Enter);
    assert!(matches!(&c.f.app.dialog, Some(Dialog::Usage(form)) if form.tab == crate::tui::app::UsageTab::Agent(agents[1])));
    c.key(KeyCode::Esc);
    let out = c.see(120, 30);
    assert!(c.f.app.dialog.is_none() && out.contains(&format!("❯ {}", agents[1].name())), "{out}");
    c.key(KeyCode::Esc);
    assert!(!c.see(120, 30).contains("limits · live") && matches!(c.f.app.screen, Screen::Crew(_)) && line(&c).is_empty());
    // The next request fails: the numbers stay and say how old they are.
    fake.set(AgentKind::Claude, Err("offline"));
    type_str(&mut c.f.app, "/usage");
    c.key(KeyCode::Enter);
    let end = Instant::now() + Duration::from_secs(5);
    while !render(&mut c.f.app, 120, 30).contains(" old") {
        assert!(Instant::now() < end, "{}", render(&mut c.f.app, 120, 30));
        c.f.app.tick_live(crate::model::now_ms() + 11 * 60_000);
        std::thread::sleep(Duration::from_millis(5));
    }
    for (w, h) in SIZES {
        let out = c.see(w, h);
        assert!(out.lines().any(|line| line.contains("❯ Claude") && line.contains("50%") && line.contains(" old")), "{w}x{h}: {out}");
    }
}

/// `/next` without a text (asked for on 2026-12-28: no page of its own for so little).
#[test]
fn next_lists_what_waits_behind_the_work() {
    let mut c = crew();
    let open = |c: &mut Crew| { type_str(&mut c.f.app, "/next"); c.key(KeyCode::Enter); };
    open(&mut c);
    let out = c.see(100, 24);
    assert!(out.contains("nothing waits · /next TEXT") && !out.contains("Cancel"), "{out}");
    c.key(KeyCode::Enter);
    c.press('x');
    c.told_nothing();
    let tasks = [(1, "write the docs"), (2, "tidy the tests"), (3, "publish it")];
    save(&c, None, queue(&tasks, json!("stopped"), json!([])));
    for (w, h) in SIZES {
        let out = c.see(w, h);
        assert!(["❯ 1  write the docs", "2  tidy the tests", "next · 3 tasks · wait since the stop", "x Cancel"].iter().all(|text| out.contains(text)), "{w}x{h}: {out}");
        assert_eq!(out.matches("write the docs").count(), 1, "not also in the conversation: {out}");
    }
    c.key(KeyCode::Down);
    c.f.app.on_key(KeyEvent::new(KeyCode::Up, KeyModifiers::SHIFT));
    assert_eq!(c.told(), Command::Queue(db::Queued::Shift { id: 2, up: true }));
    // All of it, and back to the same place.
    c.key(KeyCode::Enter);
    let out = c.see(100, 24);
    assert!(out.contains("tidy the tests") && !out.contains("write the docs"), "{out}");
    c.key(KeyCode::Esc);
    assert!(c.see(100, 24).contains("❯ 2  tidy the tests"));
    c.press('x');
    assert_eq!(c.told(), Command::Queue(db::Queued::Drop(2)));
    c.press('a');
    c.see(100, 24);
    c.key(KeyCode::Esc);
    let out = c.see(100, 24);
    assert!(out.contains("Next ─") && out.contains("write the docs"), "{out}");
    // A task that is opened from the conversation goes back there.
    c.key(KeyCode::Up);
    c.key(KeyCode::Enter);
    c.see(100, 24);
    c.key(KeyCode::Esc);
    assert!(!c.see(100, 24).contains("next · "));
}

fn queue(tasks: &[(i64, &str)], held: Value, arrived: Value) -> Value {
    let task = |(id, text): &(i64, &str)| json!({"id": id, "text": text, "at": now_ms(), "info": {"images": []}});
    json!({"queue": {"tasks": tasks.iter().map(task).collect::<Vec<_>>(), "held": held, "arrived": arrived, "last": 9}})
}

#[test]
fn the_tasks_behind_the_work_stand_below_it() {
    let mut c = crew();
    c.asks("build it all");
    crew_does(&mut c.f.app, &c.sid.clone(), db::State::Works);
    let tasks = [(1, "write the docs"), (2, "tidy the tests")];
    let arrived = json!([{"task": {"id": 3, "text": "in green please", "at": now_ms()}, "place": "unknown"}, {"task": {"id": 4, "text": "and round", "at": now_ms()}, "place": {"given": "executor"}}]);
    save(&c, None, queue(&tasks, Value::Null, arrived));
    for (w, h) in [(120, 30), (60, 26), (50, 30)] {
        let out = c.see(w, h);
        let at = |text: &str| out.find(text).unwrap_or_else(|| panic!("{w}x{h}: no {text}: {out}"));
        assert!(at("in green please") < at("looks whether it belongs") && at("goes to this work: Executor") < at("Next ─"), "{out}");
        assert!(at("2 tasks") < at("1  write the docs") && at("1  write the docs") < at("2  tidy the tests"), "{out}");
    }
    c.see(160, 8);
    // The keys mean the chosen one, whatever its place.
    c.key(KeyCode::Up);
    assert!(c.see(120, 30).contains("a Add to the work   x Cancel"));
    c.f.app.on_key(KeyEvent::new(KeyCode::Up, KeyModifiers::SHIFT));
    assert_eq!(c.told(), Command::Queue(Queued::Shift { id: 2, up: true }));
    save(&c, None, queue(&[tasks[1], tasks[0]], Value::Null, json!([])));
    c.see(120, 30);
    c.press('a');
    assert_eq!(c.told(), Command::Queue(Queued::Add(2)));
    c.press('x');
    assert_eq!(c.told(), Command::Queue(Queued::Drop(1)));
    save(&c, None, queue(&tasks[1..], Value::Null, json!([])));
    c.see(120, 30);
    c.key(KeyCode::Enter);
    assert!(c.see(120, 30).contains("❯ tidy the tests"), "{}", c.see(120, 30));
}

#[test]
fn enter_starts_a_queue_that_is_held() {
    let mut c = crew();
    let turn = c.asks("build it all");
    c.answers(turn, "Built.");
    save(&c, None, queue(&[(1, "write the docs")], json!("stopped"), json!([])));
    crew_does(&mut c.f.app, &c.sid.clone(), db::State::Idle);
    let out = c.see(120, 30);
    assert!(out.contains("wait since the stop · enter starts them") && out.contains("enter Start next"), "{out}");
    c.key(KeyCode::Enter);
    assert_eq!(c.told(), Command::Queue(Queued::Go));
    type_str(&mut c.f.app, "/next tidy up");
    c.key(KeyCode::Enter);
    assert_eq!(c.told(), Command::Next { text: "tidy up".into(), images: Vec::new(), numbers: Vec::new() });
}

#[test]
fn a_message_that_was_added_stands_with_the_work() {
    let mut c = crew();
    let turn = c.asks("build it all");
    c.write(Entry::new(Kind::User, "in green please").with(json!({"images": [], "added": "executor"})));
    c.answers(turn, "Built in green.");
    let since = now_ms() - 600_000;
    c.write(Entry::new(Kind::User, "write the docs").with(json!({"images": [], "written": since, "split": true})));
    let out = c.see(120, 40);
    let at = |text: &str| out.find(text).unwrap_or_else(|| panic!("no {text}: {out}"));
    assert!(at("in green please") < at("added to the current work: Executor") && at("added to") < at("Built in green."), "{out}");
    assert!(at("write the docs") < at("a part of an earlier message") && at("a part of") < at("waited since"), "{out}");
}

#[test]
fn rename_takes_a_text_or_a_name_made_of_the_content() {
    let mut c = crew();
    let title = |c: &Crew| c.runner.session(&c.sid).unwrap().title;
    let waits = |c: &mut Crew, done: &dyn Fn(&Crew) -> bool| {
        let end = Instant::now() + Duration::from_secs(10);
        while !done(c) { assert!(Instant::now() < end, "{:?}", c.f.app.msg.as_ref().map(|m| &m.text)); std::thread::sleep(Duration::from_millis(20)); c.f.app.tick_crew(); }
    };
    let said = |c: &Crew, text: &str| c.f.app.msg.as_ref().is_some_and(|m| m.text.contains(text));
    let model = |c: &mut Crew, script: &str| {
        // No other agent is asked after it.
        c.f.app.ctx.cfg.frag.agents.clear();
        c.f.app.ctx.cfg.memory.llm_command = ["sh", "-c", script].map(String::from).to_vec();
        c.f.app.ctx.cfg.memory.llm_fallback_command.clear();
    };
    type_str(&mut c.f.app, "/rename Omni  PR 19");
    c.key(KeyCode::Enter);
    assert_eq!(title(&c), "Omni PR 19");
    assert!(c.see(100, 30).contains("Omni PR 19 · default · auto") && line(&c).is_empty());
    // The model gets the conversation, and only its first line counts.
    model(&mut c, "grep -q 'User: add the button' && printf '\"Button page.\"\\nbecause\\n'");
    type_str(&mut c.f.app, "/rename");
    c.key(KeyCode::Enter);
    waits(&mut c, &|c| title(c) == "Button page");
    assert!(c.see(100, 30).contains("Button page · default"));
    c.told_nothing();
    // A name the user gave meanwhile stays.
    model(&mut c, "cat >/dev/null; sleep 0.5; echo late");
    type_str(&mut c.f.app, "/rename ");
    c.key(KeyCode::Enter);
    type_str(&mut c.f.app, "/rename mine");
    c.key(KeyCode::Enter);
    waits(&mut c, &|c| matches!(&c.f.app.screen, Screen::Crew(window) if !window.naming));
    assert_eq!(title(&c), "mine");
    model(&mut c, "cat >/dev/null; sleep 0.3; echo made");
    c.f.app.ctx.store.conn.execute("UPDATE sessions SET named=0 WHERE id=?1", [&c.sid]).unwrap();
    type_str(&mut c.f.app, "/rename ");
    c.key(KeyCode::Enter);
    c.f.app.ctx.store.conn.execute("UPDATE sessions SET title='of the agent' WHERE id=?1", [&c.sid]).unwrap();
    waits(&mut c, &|c| title(c) == "made");
    c.runner.rename_session(&c.sid, "mine").unwrap();
    model(&mut c, "exit 3");
    type_str(&mut c.f.app, "/rename");
    c.key(KeyCode::Enter);
    waits(&mut c, &|c| said(c, "the session keeps its name"));
    assert_eq!(title(&c), "mine");
}

#[test]
fn the_keys_stand_at_the_bottom_and_the_line_apart() {
    let mut c = crew();
    c.asks_for("executor", "cargo install --path .", false);
    let out = c.see(100, 30);
    let rows: Vec<&str> = out.lines().collect();
    let at = |text: &str| rows.iter().rposition(|row| row.contains(text)).unwrap_or_else(|| panic!("no {text}:\n{out}"));
    let line = at(" ❯");
    assert!(rows[line - 1].starts_with("────") && at("cargo install") < line - 1, "{out}");
    assert_eq!((at("Commands"), rows[line + 1].trim(), rows[29].trim()), (28, "", ""), "{out}");
    // Every row counts in a small window.
    let out = c.see(100, 11);
    assert!(out.lines().last().unwrap().contains("Commands") || out.lines().last().unwrap().contains("Whole question"), "{out}");
}

#[test]
fn the_mode_changes_once_the_choice_rests() {
    let mut c = crew();
    assert!(c.see(100, 30).contains("build it · default · auto"));
    let next = |c: &mut Crew| c.key(KeyCode::BackTab);
    // Plan is only passed on the way.
    next(&mut c);
    next(&mut c);
    let out = c.see(100, 30);
    assert!(out.contains("bypass") && out.contains("the agents ask for nothing"), "{out}");
    std::thread::sleep(Duration::from_millis(900));
    c.told_nothing();
    next(&mut c);
    std::thread::sleep(Duration::from_millis(900));
    assert_eq!(c.told(), Command::Mode(Mode::Ask));
    c.see(100, 30);
    for _ in 0..2 { next(&mut c); }
    c.see(100, 30);
    std::thread::sleep(Duration::from_millis(310));
    c.key(KeyCode::Enter);
    assert_eq!(c.told(), Command::Mode(Mode::Bypass));
}

#[test]
fn a_click_opens_and_the_wheel_scrolls() {
    let mut c = crew();
    c.f.app.ctx.cfg.frag.mouse = true;
    let turn = c.asks("add the quotas");
    c.job(1, "executor", JobState::Done, Some(report(Outcome::Done, "ROLE-DID", &[])));
    c.write(Entry::new(Kind::Result, "ROLE-DID").role("executor").job(Some(1)));
    c.answers(turn, "All there.");
    c.see(80, 24);
    let row = std::cell::Cell::new(0);
    let mouse = |c: &mut Crew, kind| c.f.app.on_mouse(MouseEvent { kind, column: 6, row: row.get(), modifiers: KeyModifiers::NONE });
    let click = |c: &mut Crew, text: &str| {
        // The last one: the role has a row above the answer too, which opens nothing.
        row.set(c.see(80, 24).lines().collect::<Vec<_>>().iter().rposition(|line| line.contains(text)).unwrap() as u16);
        mouse(c, MouseEventKind::Down(MouseButton::Left));
        mouse(c, MouseEventKind::Up(MouseButton::Left));
    };
    // The second click of a double one does not fold it again.
    for _ in 0..2 { click(&mut c, "How it went"); }
    assert!(c.see(80, 24).contains("▾ How it went") && c.f.app.mouse.selection.text().is_none());
    // Nor does that of the one that opened a page mark a word there.
    click(&mut c, "Executor");
    assert!(c.see(80, 24).contains("ROLE-DID"));
    for kind in [MouseEventKind::Down(MouseButton::Left), MouseEventKind::Up(MouseButton::Left)] { mouse(&mut c, kind); }
    assert!(c.see(80, 24).contains("ROLE-DID") && c.f.app.mouse.selection.text().is_none());
    c.key(KeyCode::Esc);
    std::thread::sleep(Duration::from_millis(460));
    click(&mut c, "How it went");
    assert!(c.see(80, 24).contains("▸ How it went"));
    // What x can end is chosen first.
    serves(&c);
    click(&mut c, "npm run dev");
    let out = c.see(80, 24);
    assert!(out.contains("▌") && out.contains("Stop it"), "{out}");
    click(&mut c, "npm run dev");
    assert!(c.see(80, 24).contains("listening on"));
    c.key(KeyCode::Esc);
    for n in 0..20 {
        let turn = c.asks(&format!("question {n}."));
        c.answers(turn, &format!("answer {n}."));
    }
    assert!(c.see(80, 24).contains("answer 19."));
    for _ in 0..3 { mouse(&mut c, MouseEventKind::ScrollUp); }
    let out = c.see(80, 24);
    assert!(!out.contains("answer 19.") && matches!(c.f.app.screen, Screen::Crew(_)), "{out}");
}

#[test]
fn what_is_written_stays_when_the_window_is_left() {
    let mut c = crew();
    type_str(&mut c.f.app, "half a thought");
    c.key(KeyCode::Esc);
    assert!(matches!(c.f.app.screen, Screen::List));
    let sid = c.sid.clone();
    c.f.app.show_crew(&sid, false);
    assert!(c.see(80, 24).contains("❯ half a thought"));
    // A message on its way keeps frag open until the crew has it.
    c.key(KeyCode::Enter);
    c.key(KeyCode::Esc);
    c.press('q');
    assert!(!c.f.app.quit);
    assert_eq!(c.told(), Command::Message("half a thought".into()));
}

/// The Coordinator's agent need not have worked for its commands to stand in the list (asked for on 2026-12-26).
#[test]
fn the_first_slash_loads_the_commands_of_the_agent() {
    fn taken(c: &mut Crew) -> Option<(i64, Command)> {
        look(&mut c.f.app); // A slash that stays on the screen loads the catalog.
        let end = Instant::now() + Duration::from_secs(2);
        while c.f.app.crew_calls.under_way > 0 && Instant::now() < end { std::thread::sleep(Duration::from_millis(5)); look(&mut c.f.app); }
        db::take(&c.runner.conn, &c.sid).unwrap()
    }
    let mut c = crew();
    c.press('/');
    let (id, command) = taken(&mut c).unwrap();
    assert_eq!(command, Command::Wake);
    for (w, h) in [(120, 30), (80, 24), (60, 16), (50, 30)] {
        let out = c.see(w, h);
        assert!(out.contains("loading Claude's own…"), "{w}x{h}: {out}");
    }
    assert!(c.see(160, 8).contains("/mode"));
    type_str(&mut c.f.app, "re");
    let out = c.see(80, 24);
    assert!(out.contains("loading Claude's own commands… · @ lists the skills"), "{out}");
    // Once, however much is typed.
    assert_eq!(taken(&mut c), None);
    // What came to nothing gives nothing back into the line, and is tried again with the next list.
    db::finish(&c.runner.conn, id, &Err(anyhow::anyhow!("not logged in"))).unwrap();
    look(&mut c.f.app);
    let out = c.see(80, 24);
    assert!(out.contains("not logged in") && !out.contains("loading") && line(&c) == "/re", "{out}");
    assert_eq!(taken(&mut c), None);
    for _ in 0..3 { c.key(KeyCode::Backspace); }
    c.press('/');
    let (id, _) = taken(&mut c).unwrap();
    db::finish(&c.runner.conn, id, &Ok(())).unwrap();
    save(&c, None, json!({"coordinator_commands": [{"name": "grill", "about": "Ask it first"}]}));
    look(&mut c.f.app);
    let out = c.see(120, 40);
    assert!(out.contains("of 17 · ↑↓") && !out.contains("loading") && !out.contains("once it runs"), "{out}");
    type_str(&mut c.f.app, "gr");
    assert!(c.see(120, 40).contains("/grill"));
    for _ in 0..3 { c.key(KeyCode::Backspace); }
    c.press('/');
    assert_eq!(taken(&mut c), None, "it runs");
    // Nothing starts beside work, and the process of a crew that was stopped would go on with it.
    for state in [db::State::Works, db::State::Paused] {
        c.key(KeyCode::Backspace);
        save(&c, None, json!({}));
        crew_does(&mut c.f.app, &c.sid.clone(), state);
        look(&mut c.f.app);
        c.press('/');
        assert_eq!(taken(&mut c), None, "{state:?}");
        assert!(c.see(80, 24).contains("Claude's own once it runs"));
    }
    // Its process ended while a role waited for a permission: a new one would do that turn again.
    c.key(KeyCode::Backspace);
    save(&c, None, json!({}));
    c.asks_for("executor", "make", true);
    crew_does(&mut c.f.app, &c.sid.clone(), db::State::NeedsYou);
    std::fs::remove_dir_all(c.f.app.hosts.as_ref().unwrap()).unwrap();
    look(&mut c.f.app);
    c.press('/');
    assert_eq!(taken(&mut c), None);
    assert_eq!(c.f.app.crew_calls.under_way, 0);
}

#[test]
fn slash_menu_navigation_completion_and_frag_commands() {
    let mut c = crew();
    a_skill(&c, "review");
    // Hint line shows "/ Commands".
    let out = c.see(100, 24);
    assert!(out.contains("/ Commands"), "{out}");

    // Typing "/" opens the list above the input. Skills are not in it: they have theirs behind `@`. The commands of the
    // agent are known only while it runs.
    c.press('/');
    let out = c.see(80, 24);
    let pos = |needle: &str| out.find(needle).unwrap_or_else(|| panic!("missing {needle}: {out}"));
    assert!(pos("/mode") < pos("/roles") && pos("/roles") < pos("/changes") && pos("/changes") < pos("/goal"), "{out}");
    assert!(!out.contains("/stop") && out.contains("1–9 of 16 · loading Claude's own… · ↑↓ or type on"), "{out}");
    for _ in 0..15 { c.key(KeyCode::Down); }
    let out = c.see(80, 24);
    assert!(out.contains("❯ /stop") && out.matches("/review").count() == 1, "{out}");
    type_str(&mut c.f.app, "re");
    let out = c.see(80, 24);
    assert!(out.contains("/rename") && out.contains("loading Claude's own commands… · @ lists the skills"), "{out}");
    for _ in 0..2 { c.key(KeyCode::Backspace); }

    // Renders cleanly at 50x30 and 160x8.
    for (w, h) in [(50, 30), (160, 8)] {
        let sized = c.see(w, h);
        assert!(sized.contains("/mode"), "{w}x{h}: {sized}");
    }

    // Esc closes the list without leaving the crew window.
    c.key(KeyCode::Esc);
    assert!(matches!(c.f.app.screen, Screen::Crew(_)));
    assert!(!c.see(80, 24).contains("/mode"));
    c.key(KeyCode::Backspace);

    // Tab completes.
    type_str(&mut c.f.app, "/ch");
    c.key(KeyCode::Tab);
    assert_eq!(line(&c), "/changes");
    for _ in 0..8 { c.key(KeyCode::Backspace); }

    // /roles shows agent, model, effort, own subagents yes/no.
    {
        let mut saved = db::load(&c.runner.conn, &c.sid).unwrap();
        saved.def.roles.get_mut("planner").unwrap().subagents = false;
        saved.def.roles.get_mut("executor").unwrap().model = "gpt-6".into();
        saved.def.roles.get_mut("executor").unwrap().effort = "high".into();
        let state = db::SavedState { state: saved.state, def: &saved.def, flow: &saved.flow, recorder: None, runtime: saved.runtime };
        db::checkpoint(&c.runner.conn, &c.sid, &state).unwrap();
        c.see(80, 24);
    }
    type_str(&mut c.f.app, "/roles");
    c.key(KeyCode::Enter);
    let out = c.see(80, 24);
    assert!(["❯ Coordinator  Claude", "Executor     Codex", "gpt-6", "high", "write", "read"].iter().all(|needle| out.contains(needle)), "{out}");
    c.key(KeyCode::Esc);

    // /changes opens the changes view.
    type_str(&mut c.f.app, "/changes");
    c.key(KeyCode::Enter);
    let out = c.see(80, 24);
    assert!(out.contains("no files have been changed here"), "{out}");
    c.key(KeyCode::Esc);

    // /mode opens the mode choice; Bypass requires confirmation.
    type_str(&mut c.f.app, "/mode");
    c.key(KeyCode::Enter);
    let out = c.see(80, 24);
    assert!(["ask", "edits", "auto", "plan", "bypass"].iter().all(|m| out.contains(m)), "{out}");
    c.key(KeyCode::Down); // auto -> plan
    c.key(KeyCode::Down); // plan -> bypass
    c.key(KeyCode::Enter);
    let out = c.see(80, 24);
    assert!(out.contains("bypass: the agents ask for nothing"), "{out}");
    c.told_nothing();
    std::thread::sleep(Duration::from_millis(210));
    c.key(KeyCode::Enter);
    assert_eq!(c.told(), Command::Mode(Mode::Bypass));

    // /stop sends Command::Stop.
    type_str(&mut c.f.app, "/stop");
    c.key(KeyCode::Enter);
    assert_eq!(c.told(), Command::Stop);
}

/// A crew whose Coordinator reports these commands.
fn with_skills(names: &[&str]) -> Crew {
    let mut c = crew();
    let list: Vec<_> = names.iter().map(|name| json!({"name": name, "about": "a skill", "skill": true})).collect();
    save(&c, None, json!({"coordinator_commands": list}));
    c.see(80, 24);
    c
}

#[test]
fn enter_runs_what_is_typed_unless_an_entry_was_chosen() {
    let mut c = with_skills(&["plan-review", "revert", "status"]);
    // A part of a name is no command, least of all /stop, and neither is a skill.
    for text in ["/s", "/st", "/plan-", "/reve", "/status", "/skill:status"] {
        type_str(&mut c.f.app, text);
        let out = c.see(80, 24);
        assert!(!out.contains("a skill") && ("/stop".starts_with(text) || out.contains("no such command · @ lists the skills")), "{out}");
        c.key(KeyCode::Enter);
        c.told_nothing();
        let out = c.see(80, 24);
        assert!(out.contains(&format!("❯ {text}")) && (out.contains(&format!("unknown command '{text}'")) || text == "/status" && out.contains("is a skill: name it with @status")), "{out}");
        c.key(KeyCode::Esc);
        for _ in text.chars() { c.key(KeyCode::Backspace); }
    }
    // A choice with the arrows, a click.
    type_str(&mut c.f.app, "/s");
    c.key(KeyCode::Down);
    c.key(KeyCode::Enter);
    assert_eq!(c.told(), Command::Stop);
    type_str(&mut c.f.app, "/s");
    let at = locate(&mut c.f.app, "/stop      Stop");
    click(&mut c.f.app, at);
    c.told_nothing();
    c.key(KeyCode::Enter);
    assert_eq!(c.told(), Command::Stop);
    // Typing on ends the choice; tab completes the marked entry.
    type_str(&mut c.f.app, "/s");
    c.key(KeyCode::Down);
    c.press('t');
    c.key(KeyCode::Enter);
    c.told_nothing();
    c.key(KeyCode::Tab);
    assert!(c.see(80, 24).contains("❯ /stop"));
    c.key(KeyCode::Enter);
    assert_eq!(c.told(), Command::Stop);
}

#[test]
fn a_long_paste_stands_as_a_mark_and_goes_whole() {
    let mut c = crew();
    let log = "one\n[Image #1]\nthree\nfour";
    type_str(&mut c.f.app, "look: ");
    c.f.app.on_paste("one\r\n[Image #1]\r\nthree\r\nfour\r\n");
    type_str(&mut c.f.app, " and ");
    c.f.app.on_paste(&"x".repeat(900));
    c.f.app.on_paste(" two\nlines");
    assert_eq!(line(&c), "look: [Pasted text #1 +3 lines] and [Pasted text #2 +900 characters] two\nlines");
    assert!(c.see(100, 30).contains("[Pasted text #1 +3 lines]"));
    // It waits as it is while the window is left.
    c.key(KeyCode::Esc);
    let sid = c.sid.clone();
    c.f.app.show_crew(&sid, false);
    c.key(KeyCode::Enter);
    assert_eq!(c.told(), Command::Message(format!("look: {log}\n and {} two\nlines", "x".repeat(900))));
    // The numbers begin again, and a paste that begins with a slash is no command.
    c.f.app.on_paste("/stop\n2\n3\n4");
    assert_eq!(line(&c), "[Pasted text #1 +3 lines]");
    c.key(KeyCode::Enter);
    assert_eq!(c.told(), Command::Message("/stop\n2\n3\n4".into()));
}

#[test]
fn a_mark_goes_as_a_whole() {
    use crossterm::event::{KeyEvent, KeyModifiers};
    let ctrl = |c: &mut Crew, key| c.f.app.on_key(KeyEvent::new(KeyCode::Char(key), KeyModifiers::CONTROL));
    let mut c = crew();
    let paste = |c: &mut Crew| {
        c.key(KeyCode::End);
        ctrl(c, 'u');
        type_str(&mut c.f.app, "a ");
        c.f.app.on_paste("1\n2\n3\n4");
        assert_eq!(line(c), "a [Pasted text #1 +3 lines]");
    };
    paste(&mut c);
    c.key(KeyCode::Backspace);
    assert_eq!(line(&c), "a ");
    paste(&mut c);
    c.press(' ');
    ctrl(&mut c, 'w');
    assert_eq!(line(&c), "a ");
    // The cursor goes over it, and delete before it takes it.
    paste(&mut c);
    c.key(KeyCode::Left);
    c.press('b');
    assert_eq!(line(&c), "a b[Pasted text #1 +3 lines]");
    c.key(KeyCode::Right);
    c.press('c');
    assert_eq!(line(&c), "a b[Pasted text #1 +3 lines]c");
    c.key(KeyCode::Home);
    for _ in 0..3 { c.key(KeyCode::Right); }
    c.key(KeyCode::Delete);
    assert_eq!(line(&c), "a bc");
    // A click into it.
    paste(&mut c);
    if let Screen::Crew(window) = &mut c.f.app.screen { window.input.place(9); }
    c.press('!');
    assert_eq!(line(&c), "a [Pasted text #1 +3 lines]!");
}

#[test]
fn a_paste_into_another_view_does_not_reach_the_line() {
    let mut c = with_skills(&["status"]);
    type_str(&mut c.f.app, "/roles");
    c.key(KeyCode::Enter);
    c.f.app.on_paste("/stop");
    c.key(KeyCode::Esc);
    assert!(!c.see(80, 24).contains("/stop"));
    c.f.app.on_paste("hello");
    assert!(c.see(80, 24).contains("❯ hello"));
}

#[test]
fn the_commands_of_the_agent_stand_behind_those_of_frag() {
    let mut c = crew();
    save(&c, None, json!({"coordinator_commands": [{"name": "grill", "about": "Ask it first"}, {"name": "plan", "about": "Its own"}, {"name": "omarchy", "about": "The desktop", "skill": true}, {"name": "mode", "about": "Its own"}]}));
    c.see(80, 24);
    c.press('/');
    let out = c.see(120, 30);
    assert!(out.matches("/mode").count() == 1 && out.contains("of 17") && !out.contains("once it runs"), "{out}");
    for _ in 0..16 { c.key(KeyCode::Down); }
    for (w, h) in [(120, 30), (80, 24), (50, 30)] {
        let out = c.see(w, h);
        let at = |needle: &str| out.find(needle).unwrap_or_else(|| panic!("{w}x{h}: missing {needle}: {out}"));
        assert!(at("/stop") < at("/grill") && out.contains("Claude · Ask it"), "{out}");
        assert!(out.matches("/plan").count() == 1 && !out.contains("/omarchy"), "{out}");
    }
    c.see(160, 8);
    type_str(&mut c.f.app, "pl");
    c.key(KeyCode::Tab);
    type_str(&mut c.f.app, "the page");
    assert_eq!(line(&c), "/plan the page");
    c.key(KeyCode::Enter);
    assert_eq!(c.told(), Command::RunCommand { name: "plan".into(), args: "the page".into(), typed: Some("/plan the page".into()) });
    type_str(&mut c.f.app, "/compact");
    c.key(KeyCode::Enter);
    assert_eq!(c.told(), Command::MakeRoom { role: crate::crew::def::COORDINATOR.into() });
    // The skill has its place behind the other sign, and there no command stands.
    type_str(&mut c.f.app, "@");
    until(&mut c, "the skill", |out| out.contains("omarchy"));
    assert!(!c.see(80, 24).contains("Ask it first"));
}

/// The page shows the goal and what comes later, and takes one back.
#[test]
fn what_the_crew_goes_on_with_has_its_page() {
    let mut c = crew();
    type_str(&mut c.f.app, "/goal");
    c.key(KeyCode::Enter);
    let out = c.see(100, 24);
    assert!(out.contains("nothing comes by itself · /goal TEXT") && !out.contains("Remove"), "{out}");
    c.key(KeyCode::Esc);
    let at = crate::model::now_ms() + 3 * 3_600_000;
    let timer = |text: &str, every| json!({"text": text, "command": Command::Message(text.into()), "at": at, "every": every, "made": text.len()});
    save(&c, None, json!({"goal": {"text": "all tests pass on every system we have", "rounds": 3, "tokens": 120_000}, "timers": [timer("check the build", json!({"ms": 1_800_000})), timer("publish it", json!(null))]}));
    let clock = crate::model::local_time(at);
    let clock = clock.split_once(' ').unwrap().1;
    let out = c.see(100, 24);
    assert!(out.contains("goal 3/10 · next ") && out.contains(clock), "{out}");
    type_str(&mut c.f.app, "/schedule");
    c.key(KeyCode::Enter);
    for (w, h) in [(160, 8), (120, 30), (60, 16), (50, 30)] {
        let out = c.see(w, h);
        assert!(["❯ ", "goal", "all tests pass", "round 3 of 10", "comes by itself"].iter().all(|text| out.contains(text)), "{w}x{h}: {out}");
        assert!(h < 16 || out.contains("every 30m") && out.contains("publish it"), "{w}x{h}: {out}");
    }
    c.key(KeyCode::Down);
    c.press('x');
    assert_eq!(c.told(), Command::DropLater { made: 15 });
    c.key(KeyCode::Up);
    c.press('x');
    assert_eq!(c.told(), Command::Goal(None));
}

#[test]
fn x_takes_back_only_the_timer_that_is_chosen() {
    let mut c = crew();
    let at = crate::model::now_ms() + 3 * 3_600_000;
    let timers = |c: &Crew, made: &[i64]| {
        let timers: Vec<Value> = made.iter().map(|made| json!({"text": "check build", "command": Command::Message("check build".into()), "at": at + made, "every": null, "made": made})).collect();
        save(c, None, json!({"timers": timers}));
    };
    timers(&c, &[1, 2, 3]);
    c.see(100, 24);
    type_str(&mut c.f.app, "/schedule");
    c.key(KeyCode::Enter);
    c.see(100, 24);
    // Twice before the crew has done it.
    c.press('x');
    c.press('x');
    assert_eq!(c.told(), Command::DropLater { made: 1 });
    c.told_nothing();
    // The first one fires, so the others move up.
    timers(&c, &[2, 3]);
    c.see(100, 24);
    c.key(KeyCode::Down);
    timers(&c, &[3]);
    c.see(100, 24);
    c.press('x');
    assert_eq!(c.told(), Command::DropLater { made: 3 });
    // The chosen one goes before the window is drawn again.
    timers(&c, &[4, 5]);
    c.see(100, 24);
    timers(&c, &[6]);
    look(&mut c.f.app);
    c.press('x');
    c.told_nothing();
}

/// `/roles` in another window.
fn turn_off(c: &Crew, role: &str) {
    let mut saved = db::load(&c.runner.conn, &c.sid).unwrap();
    let gone = saved.def.roles.remove(role).unwrap();
    saved.runtime["off_roles"][role] = json!(gone);
    let state = db::SavedState { state: saved.state, def: &saved.def, flow: &saved.flow, recorder: None, runtime: saved.runtime };
    db::checkpoint(&c.runner.conn, &c.sid, &state).unwrap();
}

#[test]
fn a_role_that_goes_hands_no_click_or_key_to_the_next_one() {
    let mut c = crew();
    c.f.app.ctx.cfg.frag.mouse = true;
    contexts(&c);
    c.see(120, 30);
    type_str(&mut c.f.app, "/context");
    c.key(KeyCode::Enter);
    let at = locate(&mut c.f.app, "Planner");
    click(&mut c.f.app, at);
    std::thread::sleep(Duration::from_millis(460));
    render(&mut c.f.app, 120, 30);
    let mouse = |c: &mut Crew, kind| c.f.app.on_mouse(MouseEvent { kind, column: at.0, row: at.1, modifiers: KeyModifiers::NONE });
    mouse(&mut c, MouseEventKind::Down(MouseButton::Left));
    turn_off(&c, "planner");
    // Not drawn yet: enter has nobody to go to.
    look(&mut c.f.app);
    c.key(KeyCode::Enter);
    // The list has one row less, so another role stands there now.
    assert!(locate(&mut c.f.app, "Executor") == at);
    mouse(&mut c, MouseEventKind::Up(MouseButton::Left));
    c.told_nothing();
}

#[test]
fn a_skill_comes_only_with_an_at() {
    let mut c = with_skills(&["grill-me"]);
    type_str(&mut c.f.app, "/grill-me now");
    c.key(KeyCode::Enter);
    let out = c.see(80, 24);
    assert!(out.contains("'/grill-me' is a skill: name it with @grill-me") && out.contains("❯ /grill-me now"), "{out}");
    c.told_nothing();
    // While no agent runs nobody knows its commands: its start tells.
    let mut c = crew();
    type_str(&mut c.f.app, "/grill-me now");
    c.key(KeyCode::Enter);
    assert_eq!(c.told(), Command::RunCommand { name: "grill-me".into(), args: "now".into(), typed: Some("/grill-me now".into()) });
    let mut c = crew();
    a_skill(&c, "grill-me");
    type_str(&mut c.f.app, "@gri");
    until(&mut c, "the skill", |out| out.contains("About grill-me"));
    c.key(KeyCode::Tab);
    type_str(&mut c.f.app, "now");
    c.key(KeyCode::Enter);
    assert_eq!(c.told(), Command::Message("@grill-me now".into()));
}

#[test]
fn tokens_per_job_and_role() {
    let mut c = crew();
    c.asks("check quota");
    c.job(1, "executor", JobState::Partial, None);
    let out = c.see(100, 30);
    assert!(out.contains("Executor     Codex") && out.contains("41k"), "{out}");
    assert!(!out.contains("900k"), "{out}");
    for _ in 0..2 { c.key(KeyCode::Up); }
    c.key(KeyCode::Enter);
    for width in [50, 100] {
        let detail = c.see(width, 30);
        assert!(detail.contains("40k new input") && detail.contains("900k cached input") && detail.contains("1k output"), "{detail}");
    }
}

/// A crew with `/roles` open.
fn with_roles() -> Crew {
    let mut c = crew();
    let fake = crate::live::tests::Fake::default();
    let model = |id: &str, efforts: &[&str]| crate::live::ModelInfo { id: id.into(), efforts: efforts.iter().map(|e| e.to_string()).collect(), ..Default::default() };
    fake.catalogs.lock().unwrap().insert(AgentKind::Claude, vec![model("opus", &["low", "high"]), model("sonnet", &[])]);
    c.f.app.live = crate::live::Live::with(std::sync::Arc::new(fake));
    type_str(&mut c.f.app, "/roles");
    c.key(KeyCode::Enter);
    c
}

#[test]
fn roles_change_agent_model_and_effort() {
    let mut c = with_roles();
    let out = c.see(100, 40);
    assert!(["add the button", "❯ Coordinator  Claude", "roles of this crew", "enter Change model", "←→ Value"].iter().all(|text| out.contains(text)) && !out.contains("Turn off"), "{out}");
    c.key(KeyCode::Down);
    assert!(c.see(100, 40).contains("❯ Executor     Codex"));
    let sent = |c: &mut Crew| {
        let Command::SetRole { name, role: Some(role) } = c.told() else { panic!("no role was sent") };
        assert_eq!((name.as_str(), role.job.as_str()), ("executor", CrewDef::built_in().roles["executor"].job.as_str()));
        // The runner keeps it until the role has ended its work.
        save(c, None, json!({"next_roles": {"executor": role}}));
        (role.agent, role.model, role.effort)
    };
    // The agent stands before the model, the effort behind it.
    c.key(KeyCode::Left);
    c.key(KeyCode::Enter);
    let out = c.see(100, 40);
    assert!(out.contains("❯ Codex    in use") && out.contains("Executor · agent") && out.contains("enter Choose"), "{out}");
    c.key(KeyCode::Up);
    c.key(KeyCode::Enter);
    assert_eq!(sent(&mut c), (AgentKind::Claude, String::new(), String::new()));
    catalog(&mut c.f.app, AgentKind::Claude);
    let out = c.see(100, 40);
    assert!(out.contains("❯ Executor     Codex → Claude"), "it returns to the list: {out}");
    c.key(KeyCode::Right);
    c.key(KeyCode::Enter);
    let out = c.see(100, 40);
    assert!(out.contains("opus") && out.contains("sonnet") && out.contains("Executor · model"), "{out}");
    for _ in 0..5 { c.key(KeyCode::Up); }
    while !c.see(100, 40).contains("❯ opus") { c.key(KeyCode::Down); }
    c.key(KeyCode::Enter);
    assert_eq!(sent(&mut c), (AgentKind::Claude, "opus".into(), String::new()));
    c.see(100, 40);
    c.key(KeyCode::Right);
    c.key(KeyCode::Enter);
    for _ in 0..2 { c.key(KeyCode::Down); }
    c.key(KeyCode::Enter);
    assert_eq!(sent(&mut c), (AgentKind::Claude, "opus".into(), "high".into()));
    let out = c.see(100, 40);
    assert!(out.contains("Codex → Claude") && out.contains("→ opus") && out.contains("→ high"), "{out}");
    // Chosen without a change it sends nothing.
    c.key(KeyCode::Enter);
    c.key(KeyCode::Enter);
    c.told_nothing();
    c.key(KeyCode::Esc);
    assert!(!c.see(100, 40).contains("roles of this crew"));
}

/// What the user made of the roles is the start of other crews too (asked for on 2026-12-26).
#[test]
fn roles_are_saved_as_a_preset() {
    let mut c = with_roles();
    let mut saved = db::load(&c.runner.conn, &c.sid).unwrap();
    let tester = saved.def.roles.remove("tester").unwrap();
    let mut executor = saved.def.roles["executor"].clone();
    (executor.agent, executor.model) = (AgentKind::Claude, "sonnet".into());
    let runtime = json!({"off_roles": {"tester": tester}, "next_roles": {"executor": executor}});
    let state = db::SavedState { state: saved.state, def: &saved.def, flow: &saved.flow, recorder: None, runtime };
    db::checkpoint(&c.runner.conn, &c.sid, &state).unwrap();
    look(&mut c.f.app);
    assert!(c.see(100, 40).contains("s Save as a preset"));
    c.press('s');
    type_str(&mut c.f.app, "default");
    for (w, h) in [(120, 30), (60, 16), (50, 30), (160, 8)] {
        let out = c.see(w, h);
        assert!(out.contains("Save these roles as the preset: default") && out.contains("'default' exists already") && out.contains("enter Save"), "{w}x{h}: {out}");
    }
    c.key(KeyCode::Enter);
    for _ in 0..7 { c.key(KeyCode::Backspace); }
    c.f.app.on_paste("two-claudes");
    // Also in a window that does not know what was saved meanwhile.
    c.key(KeyCode::Enter);
    let out = c.see(120, 30);
    assert!(out.contains("saved the preset two-claudes") && !out.contains("Save these roles"), "{out}");
    let def = CrewDef::load(&crate::config::Config::load(&c.f.app.ctx.paths).unwrap(), "two-claudes").unwrap();
    assert_eq!(def.roles.keys().collect::<Vec<_>>(), ["coordinator", "executor", "planner", "reviewer"]);
    assert_eq!((&def.roles["executor"], def.mode), (&executor, saved.def.mode));
    c.told_nothing();
    c.press('s');
    c.key(KeyCode::Esc);
    assert!(c.see(100, 40).contains("Coordinator") && c.f.app.dialog.is_none());

    c.f.app.screen = Screen::List;
    c.f.app.dialog = None;
    c.f.app.on_key(super::ch('n'));
    super::open_in(&mut c.f.app, "Crew");
    let out = c.see(120, 30);
    assert!(out.contains("Preset    default   two-claudes") && out.contains("Claude coordinator, planner, reviewer, tester · Codex executor"), "{out}");
    let at = locate(&mut c.f.app, "two-claudes ");
    click(&mut c.f.app, at);
    // The preset names an agent that is not turned on.
    let out = c.see(120, 30);
    assert!(out.contains("Claude coordinator, executor (sonnet), planner · Codex ") && out.contains("Agy is turned off: reviewer goes to Codex"), "{out}");
    let at = locate(&mut c.f.app, "optional, just type");
    click(&mut c.f.app, at);
    type_str(&mut c.f.app, "go");
    assert!(c.see(120, 30).contains("Message   go"));
    // The text below a field belongs to it.
    let at = locate(&mut c.f.app, "Claude coordinator, executor");
    click(&mut c.f.app, at);
    assert!(c.see(120, 30).contains("▌ Preset"));
    for (w, h) in [(60, 16), (50, 30), (160, 8)] {
        let out = c.see(w, h);
        assert!(out.contains("two-claudes") && out.contains("Crew") && out.contains("go"), "{w}x{h}: {out}");
    }
}

#[test]
fn roles_turn_off_and_on_but_not_the_coordinator() {
    let mut c = with_roles();
    c.press('x');
    assert!(c.see(100, 40).contains("not be turned off"));
    c.told_nothing();
    let at = locate(&mut c.f.app, "Tester");
    click(&mut c.f.app, at);
    c.press('x');
    assert_eq!(c.told(), Command::SetRole { name: "tester".into(), role: None });
    let mut saved = db::load(&c.runner.conn, &c.sid).unwrap();
    let tester = saved.def.roles.remove("tester").unwrap();
    let state = db::SavedState { state: saved.state, def: &saved.def, flow: &saved.flow, recorder: None, runtime: json!({"off_roles": {"tester": tester}}) };
    db::checkpoint(&c.runner.conn, &c.sid, &state).unwrap();
    let out = c.see(100, 40);
    assert!(out.contains("❯ Tester       off") && out.contains("x Turn on") && !out.contains("enter "), "{out}");
    c.press('x');
    assert_eq!(c.told(), Command::SetRole { name: "tester".into(), role: Some(tester) });
}

#[test]
fn more_of_a_role_has_its_lists_and_the_job_its_form() {
    let mut c = with_roles();
    c.f.app.ctx.cfg.frag.mouse = true;
    c.see(120, 30);
    // The first click chooses the value, the next one opens it.
    let at = locate(&mut c.f.app, "tests, after changes");
    click(&mut c.f.app, at);
    assert!(c.see(120, 30).contains("enter More"));
    std::thread::sleep(Duration::from_millis(460));
    click(&mut c.f.app, at);
    for (w, h) in SIZES {
        let out = c.see(w, h);
        assert!(out.contains("❯ access         tests") && out.contains("Tester · more"), "{w}x{h}: {out}");
    }
    c.key(KeyCode::Enter);
    let out = c.see(100, 40);
    assert!(out.contains("❯ tests  in use") && out.contains("Tester · access"), "{out}");
    // Access write after every change could loop.
    c.key(KeyCode::Down);
    c.key(KeyCode::Enter);
    let out = c.see(100, 40);
    assert!(out.contains("could loop") && out.contains("❯ write"), "{out}");
    c.told_nothing();
    c.key(KeyCode::Esc);
    c.key(KeyCode::Down);
    c.key(KeyCode::Enter);
    c.key(KeyCode::Up);
    c.key(KeyCode::Enter);
    let Command::SetRole { name, role: Some(role) } = c.told() else { panic!("no role was sent") };
    assert_eq!((name.as_str(), role.run, role.access), ("tester", crate::crew::def::RunRule::OnRequest, crate::crew::def::Access::Tests));
    // Another window changed the role while its job is written: that stays.
    let form = |c: &mut Crew| { for _ in 0..5 { c.key(KeyCode::Down); } c.key(KeyCode::Enter); type_str(&mut c.f.app, "x"); };
    form(&mut c);
    let mut changed = role.clone();
    changed.access = crate::crew::def::Access::Read;
    save(&c, None, json!({"next_roles": {"tester": changed}}));
    c.see(100, 40);
    c.key(KeyCode::Enter);
    let out = c.see(100, 40);
    assert!(out.contains("this role changed meanwhile") && out.contains("failed.x"), "{out}");
    c.told_nothing();
    save(&c, None, json!({"next_roles": {}}));
    c.key(KeyCode::Esc);
    for _ in 0..5 { c.key(KeyCode::Up); }
    c.key(KeyCode::Down);
    // Back where it was opened. The job needs room.
    let out = c.see(100, 40);
    assert!(out.contains("❯ run ") && out.contains("Tester · more"), "{out}");
    for _ in 0..5 { c.key(KeyCode::Down); }
    c.key(KeyCode::Enter);
    let out = c.see(100, 40);
    assert!(out.contains("tester · crew default (only this one)") && !out.contains("add the button"), "{out}");
    type_str(&mut c.f.app, "First: ");
    c.key(KeyCode::Enter);
    let Command::SetRole { role: Some(role), .. } = c.told() else { panic!("no role was sent") };
    assert!(role.job.ends_with("First:"), "{}", role.job);
    assert!(c.see(100, 40).contains("❯ job"));
    for _ in 0..2 { c.key(KeyCode::Esc); }
    assert!(!c.see(100, 40).contains("Tester · more"));
}

/// What a review found on 2026-12-28: a list that changes while it is open hands no key to another entry.
#[test]
fn what_is_chosen_stays_when_a_list_changes() {
    let mut c = with_roles();
    c.f.app.ctx.cfg.frag.mouse = true;
    let live = |c: &mut Crew, ids: &[&str]| {
        let fake = crate::live::tests::Fake::default();
        fake.catalogs.lock().unwrap().insert(AgentKind::Claude, ids.iter().map(|id| crate::live::ModelInfo { id: (*id).into(), ..Default::default() }).collect());
        c.f.app.live = crate::live::Live::with(std::sync::Arc::new(fake));
        catalog(&mut c.f.app, AgentKind::Claude);
    };
    let choose = |c: &mut Crew, value: &str| {
        for _ in 0..5 { c.key(KeyCode::Up); }
        for _ in 0..5 { if c.see(100, 40).contains(&format!("❯ {value}")) { return; } c.key(KeyCode::Down); }
        panic!("no {value}: {}", c.see(100, 40));
    };
    live(&mut c, &["opus", "sonnet"]);
    for _ in 0..2 { c.key(KeyCode::Down); }
    c.key(KeyCode::Enter);
    choose(&mut c, "sonnet");
    live(&mut c, &["fable", "opus", "sonnet"]);
    c.key(KeyCode::Enter);
    assert!(matches!(c.told(), Command::SetRole { name, role: Some(role) } if name == "planner" && role.model == "sonnet"));
    // The one that went is not replaced by its neighbour.
    c.key(KeyCode::Enter);
    choose(&mut c, "fable");
    live(&mut c, &["opus", "sonnet"]);
    c.key(KeyCode::Enter);
    c.told_nothing();
    c.key(KeyCode::Esc);
    // Turned off and on again before the crew has done anything: the last wish for its model stays.
    c.key(KeyCode::Enter);
    choose(&mut c, "sonnet");
    c.key(KeyCode::Enter);
    for _ in 0..2 { c.press('x'); }
    let sent: Vec<_> = (0..3).map(|_| c.told()).collect();
    assert!(matches!(&sent[1], Command::SetRole { role: None, .. }) && matches!(&sent[2], Command::SetRole { role: Some(role), .. } if role.model == "sonnet"), "{sent:?}");
    c.key(KeyCode::Esc);
    // A press on a key in the hints counts only for what was chosen then.
    save(&c, None, queue(&[(1, "write the docs"), (2, "tidy the tests")], Value::Null, json!([])));
    type_str(&mut c.f.app, "/next");
    c.key(KeyCode::Enter);
    c.see(120, 30);
    let at = locate(&mut c.f.app, "x Cancel");
    let mouse = |c: &mut Crew, kind| c.f.app.on_mouse(MouseEvent { kind, column: at.0, row: at.1, modifiers: KeyModifiers::NONE });
    c.see(120, 30);
    mouse(&mut c, MouseEventKind::Down(MouseButton::Left));
    save(&c, None, queue(&[(2, "tidy the tests")], Value::Null, json!([])));
    assert!(c.see(120, 30).contains("❯ 1  tidy the tests"));
    mouse(&mut c, MouseEventKind::Up(MouseButton::Left));
    c.told_nothing();
}

#[test]
fn a_phone_shows_the_values_beside_the_chosen_one() {
    let mut c = with_roles();
    c.see(46, 24);
    let row = |c: &mut Crew| c.see(46, 24).lines().find(|line| line.contains("Reviewer")).unwrap().to_owned();
    let (first, out) = (row(&mut c), c.see(46, 24));
    assert!(!first.contains("Agy") && !first.contains("read") && out.contains("←→ Value") && out.contains("esc Back"), "{out}");
    c.key(KeyCode::Left);
    assert!(row(&mut c).contains("Agy"));
    for _ in 0..3 { c.key(KeyCode::Right); }
    assert!(row(&mut c).contains("read, after changes"));
    // Where only one fits it is the chosen one.
    let out = c.see(24, 24);
    assert!(out.lines().any(|line| line.contains("Reviewer") && line.contains("read,")), "{out}");
}

#[test]
fn a_list_of_a_role_that_goes_changes_nothing() {
    let mut c = with_roles();
    for _ in 0..4 { c.key(KeyCode::Down); }
    c.key(KeyCode::Enter);
    assert!(c.see(100, 40).contains("Tester · model"));
    let mut saved = db::load(&c.runner.conn, &c.sid).unwrap();
    let tester = saved.def.roles.remove("tester").unwrap();
    let state = db::SavedState { state: saved.state, def: &saved.def, flow: &saved.flow, recorder: None, runtime: json!({"off_roles": {"tester": tester}}) };
    db::checkpoint(&c.runner.conn, &c.sid, &state).unwrap();
    c.see(100, 40);
    c.key(KeyCode::Enter);
    assert!(c.see(100, 40).contains("changed meanwhile"));
    c.told_nothing();
}

#[test]
fn the_chosen_role_is_in_sight_at_every_size() {
    let mut c = with_roles();
    for (w, h) in SIZES {
        for _ in 0..5 { c.key(KeyCode::Up); }
        assert!(c.see(w, h).contains("❯ Coordinator"), "{w}x{h}");
        for name in ["Executor", "Planner", "Reviewer", "Tester"] {
            c.key(KeyCode::Down);
            let out = c.see(w, h);
            assert!(out.contains(&format!("❯ {name}")) && out.contains("roles of this crew") && out.contains("esc Back"), "{w}x{h} {name}: {out}");
        }
    }
}

/// No list breaks a window, however small.
#[test]
fn the_lists_fit_every_window() {
    let mut c = with_roles();
    c.f.app.ctx.cfg.frag.mouse = true;
    contexts(&c);
    let at = crate::model::now_ms() + 3 * 3_600_000;
    let mut runtime = queue(&[(1, "napíš README 日本語 a ešte niečo dlhé"), (2, "tidy the tests")], Value::Null, json!([]));
    runtime["goal"] = json!({"text": "all tests pass 日本語", "rounds": 3, "tokens": 120_000});
    runtime["timers"] = json!([{"text": "check the build", "command": Command::Message("x".into()), "at": at, "every": null, "made": 1}]);
    save(&c, None, runtime);
    let sizes = || [1u16, 8, 20, 46, 100].into_iter().flat_map(|w| [1u16, 3, 5, 8, 30].map(|h| (w, h)));
    let all = |c: &mut Crew, what: &str| for (w, h) in { look(&mut c.f.app); sizes() } {
        let out = render(&mut c.f.app, w, h);
        assert!(w < 40 || h < 6 || out.contains(what), "{w}x{h}: {out}");
    };
    all(&mut c, "❯ Coordinator");
    c.key(KeyCode::Down);
    c.key(KeyCode::Enter);
    all(&mut c, "Executor · model");
    c.key(KeyCode::Esc);
    for _ in 0..2 { c.key(KeyCode::Right); }
    all(&mut c, "❯ Executor");
    c.key(KeyCode::Enter);
    all(&mut c, "❯ access");
    c.key(KeyCode::Esc);
    c.press('s');
    all(&mut c, "Save these roles");
    for _ in 0..2 { c.key(KeyCode::Esc); }
    for (line, what) in [("/context", "❯ Coordinator"), ("/usage", "❯ Claude"), ("/next", "❯ 1"), ("/goal", "all tests pass"), ("/changes", "no files"), ("/btw list", "btw")] {
        type_str(&mut c.f.app, line);
        c.key(KeyCode::Enter);
        all(&mut c, what);
        c.key(KeyCode::Esc);
    }
}

#[test]
fn a_click_finds_the_rows_and_the_keys_of_a_list() {
    let mut c = with_roles();
    c.f.app.ctx.cfg.frag.mouse = true;
    // Where a text stands in the lower part of a window of this size.
    let find = |c: &mut Crew, (w, h): (u16, u16), text: &str| {
        look(&mut c.f.app);
        let buffer = render_buffer(&mut c.f.app, w, h);
        let rows: Vec<String> = (0..h).map(|y| (0..w).map(|x| buffer[(x, y)].symbol()).collect()).collect();
        rows.iter().enumerate().rev().find_map(|(y, row)| Some((row[..row.find(text)?].chars().count() as u16, y as u16))).unwrap_or_else(|| panic!("no {text}: {}", rows.join("\n")))
    };
    let press = |c: &mut Crew, at| { std::thread::sleep(Duration::from_millis(460)); click(&mut c.f.app, at); };
    for size in [(120, 30), (46, 24), (60, 8), (24, 8)] {
        for _ in 0..5 { c.key(KeyCode::Up); }
        let at = find(&mut c, size, "Planner");
        press(&mut c, at);
        let out = c.see(size.0, size.1);
        assert!(out.contains("❯ Planner"), "{size:?}: {out}");
        press(&mut c, at);
        let out = c.see(size.0, size.1);
        assert!(!out.contains("❯ Planner") && out.contains("Planner · model"), "{size:?}: {out}");
        c.key(KeyCode::Esc);
    }
    c.key(KeyCode::Esc);
    save(&c, None, queue(&[(1, "write the docs"), (2, "tidy the tests")], Value::Null, json!([])));
    type_str(&mut c.f.app, "/next");
    c.key(KeyCode::Enter);
    for (arrow, up) in [("↑↓ Order", true), ("↓ Order", false)] {
        let at = find(&mut c, (120, 30), arrow);
        press(&mut c, at);
        assert_eq!(c.told(), Command::Queue(db::Queued::Shift { id: 1, up }));
    }
}

/// The wheel and the pages move the conversation: the list below it is short.
#[test]
fn the_conversation_scrolls_with_a_list_open() {
    let mut c = crew();
    c.f.app.ctx.cfg.frag.mouse = true;
    let turn = c.asks("tell me all");
    c.answers(turn, &(1..60).map(|n| format!("- point {n}")).collect::<Vec<_>>().join("\n"));
    type_str(&mut c.f.app, "/context");
    c.key(KeyCode::Enter);
    let out = c.see(100, 24);
    assert!(out.contains("point 59") && out.contains("❯ Coordinator"), "{out}");
    c.key(KeyCode::PageUp);
    let out = c.see(100, 24);
    assert!(!out.contains("point 59") && out.contains("❯ Coordinator"), "{out}");
    for _ in 0..20 { c.f.app.on_mouse(MouseEvent { kind: MouseEventKind::ScrollDown, column: 5, row: 5, modifiers: KeyModifiers::NONE }); }
    let out = c.see(100, 24);
    assert!(out.contains("point 59") && out.contains("❯ Coordinator"), "{out}");
}

fn serves(c: &Crew) -> i64 {
    let task = json!({"background_task": {"id": "b1", "command": {"line": "npm run dev"}}, "task_tail": "listening on http://127.0.0.1:3000\n"});
    c.write(Entry::new(Kind::Tool, "").role("executor").with(task))
}

#[test]
fn what_runs_in_the_background_shows_its_output_and_can_be_stopped() {
    let mut c = crew();
    let turn = c.asks("start the server");
    let start = serves(&c);
    c.answers(turn, "It runs on port 3000.");
    db::set_state(&c.runner.conn, &c.sid, db::State::Idle).unwrap();
    let out = c.see(100, 30);
    assert!(out.contains("↻ npm run dev  Executor · in the background"), "{out}");
    c.key(KeyCode::Up);
    assert!(c.see(100, 30).contains("x Stop it"));
    c.key(KeyCode::Enter);
    let out = c.see(100, 30);
    assert!(out.contains("$ npm run dev") && out.contains("works · ") && out.contains("listening on"), "{out}");
    db::update_task_tail(&c.runner.conn, &c.sid, start, "GET / 200\n").unwrap();
    assert!(c.see(100, 30).contains("GET / 200"));
    c.key(KeyCode::Esc);
    c.press('x');
    assert_eq!(c.told(), Command::StopTask { role: "executor".into(), task: "b1".into() });
    c.write(Entry::new(Kind::ToolEnd, "").role("executor").with(json!({"background_ended": "b1", "ok": true})));
    assert!(!c.see(100, 30).contains("in the background"));
    // One that frag could not stop is told until the next message, and there is nothing to press.
    let task = json!({"background_task": {"id": "b2", "command": {"line": "npm run watch"}}});
    c.write(Entry::new(Kind::Tool, "").role("executor").with(task));
    c.write(Entry::new(Kind::ToolEnd, "").role("executor").with(json!({"background_ended": "b2", "may_run": true})));
    assert!(c.see(100, 30).contains("may still run"));
    c.key(KeyCode::Up);
    assert!(!c.see(100, 30).contains("Stop it"));
    c.press('x');
    c.told_nothing();
    std::thread::sleep(Duration::from_millis(5));
    c.asks("go on");
    assert!(!c.see(100, 30).contains("may still run"));
}

/// Every screen of a crew as it is drawn, for `docs/design/crew`: the cells with their colors, one file each in
/// `FRAG_SCREENS`. Run it alone with `COLORTERM=truecolor`.
#[test]
#[ignore = "writes the reference screens"]
fn screens() {
    let Some(to) = std::env::var_os("FRAG_SCREENS").map(PathBuf::from) else { return };
    crate::host::colors::pretend(crate::host::Colors([None, Some([0x23, 0x22, 0x1f]), None]));
    let shoot = |c: &mut Crew, name: &str, w: u16, h: u16| {
        // Times, tokens and tasks as of real work.
        c.runner.conn.execute_batch("UPDATE crew_jobs SET started_at=COALESCE(ended_at,CAST(unixepoch('subsec')*1000 AS INTEGER))-CASE role WHEN 'executor' THEN 480000 ELSE 130000 END;
            UPDATE crew_jobs SET facts_json=replace(facts_json,'40000','11000') WHERE role='tester';
            UPDATE crew_events SET text=CASE role WHEN 'executor' THEN 'Create the server, the page and the tests in this folder.' ELSE 'Run the tests and try the API.' END WHERE kind='job';").unwrap();
        look(&mut c.f.app);
        let buffer = render_buffer(&mut c.f.app, w, h);
        let rows: Vec<Vec<Value>> = buffer.content.chunks_exact(usize::from(w)).map(|row| {
            let mut runs: Vec<(String, String, String, u16)> = Vec::new();
            for cell in row {
                let (fg, bg, how) = (format!("{:?}", cell.fg), format!("{:?}", cell.bg), cell.modifier.bits());
                match runs.last_mut() {
                    Some(run) if (&run.1, &run.2, run.3) == (&fg, &bg, how) => run.0.push_str(cell.symbol()),
                    _ => runs.push((cell.symbol().into(), fg, bg, how)),
                }
            }
            runs.into_iter().map(|run| json!(run)).collect()
        }).collect();
        std::fs::write(to.join(format!("{name}.json")), json!({"w": w, "h": h, "rows": rows}).to_string()).unwrap();
    };
    const FIRST: &str = "Vytvor webovu stranku na todos, frontend aj backend. Backend v Node bez externych balickov, REST API a ukladanie do suboru. Nech pekne vyzera aj na mobile.";
    let empty = || {
        let c = crew();
        c.runner.conn.execute("DELETE FROM crew_events", []).unwrap();
        c.runner.rename_session(&c.sid, "todo stranka").unwrap();
        let sid = c.sid.clone();
        let mut c = c;
        c.f.app.show_crew(&sid, false);
        c
    };
    let does = |c: &mut Crew, state| { db::set_state(&c.runner.conn, &c.sid, state).unwrap(); c.f.app.poll_running(); };
    let models = |c: &mut Crew| {
        let fake = crate::live::tests::Fake::default();
        let model = |id: &str, resolved: &str, default, effort: &str| crate::live::ModelInfo { id: id.into(), resolved: resolved.into(), default,
            efforts: ["low", "medium", "high"].map(String::from).into(), default_effort: Some(effort.into()), ..Default::default() };
        let known = [(AgentKind::Claude, vec![model("opus", "claude-opus-5-6", true, "high"), model("sonnet", "claude-sonnet-5-6", false, "high")]),
            (AgentKind::Codex, vec![model("gpt-6.2-sol", "", true, "low")]), (AgentKind::Agy, vec![model("gemini-3.8-pro", "", true, "high")])];
        fake.catalogs.lock().unwrap().extend(known);
        *fake.resets_at_ms.lock().unwrap() = [Some(now_ms() + 2 * 3_600_000), Some(now_ms() + 3 * 86_400_000)];
        c.f.app.live = crate::live::Live::with(std::sync::Arc::new(fake));
        for agent in [AgentKind::Claude, AgentKind::Codex, AgentKind::Agy] { catalog(&mut c.f.app, agent); }
    };
    // The first message with two jobs; `left`: the Tester left something.
    let done = |c: &mut Crew, left: &[&str]| {
        let turn = c.asks(FIRST);
        c.write(Entry::new(Kind::Said, "The folder is empty, so the Executor builds all of it.").role("coordinator").parent(turn));
        c.job(1, "executor", JobState::Done, Some(report(Outcome::Done, "Server, stranka a testy su hotove.", &[])));
        let work = c.turn("executor", Some(1), json!({}));
        c.write(Entry::new(Kind::Said, "The server and its tests are done, now the page.").role("executor").job(Some(1)).parent(work));
        c.write(Entry::new(Kind::Command, "node --test").role("executor").job(Some(1)).parent(work).with(json!({"exit": 0})));
        let files: Vec<Value> = [("server.js", 96, 0), ("store.js", 41, 0), ("public/index.html", 38, 0), ("public/app.js", 124, 6), ("test/api.test.js", 88, 0)].iter()
            .map(|(name, added, removed)| json!({"path": c.folder.join(name), "status": "A", "added": added, "removed": removed})).collect();
        c.write(Entry::new(Kind::Changes, "").role("executor").job(Some(1)).parent(work).with(json!({"files": files, "refs": []})));
        c.write(Entry::new(Kind::Result, "Server, stranka a testy su hotove.").role("executor").job(Some(1)).with(json!({"status": "done", "open": []})));
        c.job(2, "tester", if left.is_empty() { JobState::Done } else { JobState::Partial }, Some(report(if left.is_empty() { Outcome::Done } else { Outcome::Partial }, "API je overene.", left)));
        let check = c.turn("tester", Some(2), json!({}));
        c.write(Entry::new(Kind::Said, "The tests pass, I try the API for real.").role("tester").job(Some(2)).parent(check));
        c.write(Entry::new(Kind::Command, "node --test").role("tester").job(Some(2)).parent(check).with(json!({"exit": 0})));
        c.write(Entry::new(Kind::Result, "API je overene.").role("tester").job(Some(2)).with(json!({"status": "done", "open": []})));
        for (role, job, start, ago) in [("executor", 1, work, 10), ("tester", 2, check, 2), ("coordinator", 0, turn, 11)] {
            if job > 0 { c.write(Entry::new(Kind::TurnEnd, "").role(role).job(Some(job)).parent(start)); }
            c.runner.conn.execute("UPDATE crew_events SET ts=ts-?1 WHERE id=?2", [ago * 60_000, start]).unwrap();
        }
        c.answers(turn, "Todo appka je hotova: `node --test` preslo 16/16 a API reaguje spravne.\n\nSpustenie: `node server.js`, potom http://127.0.0.1:3210.");
        turn
    };
    const LEFT: [&str; 2] = ["Frontend neovereny v prehliadaci: vzhlad na mobile aj klikanie", "Kontrast textu na tlacidlach"];
    let ask = |c: &Crew, kind| {
        let request = OwnedRequest { kind, cwd: c.folder.clone(), agent_note: None };
        db::add_card(&c.runner.conn, &c.sid, "executor", 1, &Card::Permission { what: "x".into(), lasting: !matches!(request.kind, OwnedKind::Skill(_)), request, summary: None }).unwrap()
    };

    let mut c = empty();
    does(&mut c, db::State::Idle);
    shoot(&mut c, "new", 100, 18);
    let turn = c.asks(FIRST);
    c.job(1, "executor", JobState::Runs, None);
    does(&mut c, db::State::Works);
    acts(&c, 1, "executor");
    shoot(&mut c, "works-without-a-plan", 100, 20);
    plans(&c, 1, "executor");
    shoot(&mut c, "works", 100, 20);
    let script = "python3 - <<'EOF'\nimport json\n\n# One task is enough.\nwith open('todos.json', 'w') as file:\n    json.dump([{'text': 'mlieko', 'done': False}], file)\nEOF";
    let work = c.turn("executor", Some(1), json!({}));
    for (line, exit) in [("ls -la && node --version", 0), ("node --test 2>&1 | tail -20", 1), (script, 0)] {
        c.write(Entry::new(Kind::Command, line).role("executor").job(Some(1)).parent(work).with(json!({"exit": exit})));
    }
    c.write(Entry::new(Kind::Thinking, "The tests need a free port. The one of the server can be taken, so port 0 is safer: the system picks one.\n\nThe store writes its file at each change. Two requests at once could mix, so the writes should wait for each other.\n\nThe page reads the list again after each change, that is enough for one user.").role("executor").job(Some(1)).parent(work));
    acts(&c, 1, "executor");
    c.see(100, 20);
    c.key(KeyCode::Up);
    c.key(KeyCode::Enter);
    shoot(&mut c, "detail-works", 100, 34);
    c.key(KeyCode::Esc);
    c.key(KeyCode::Esc);
    let kinds = [("card-command", OwnedKind::Command("cargo install --offline --locked --path .".into())), ("card-edit", OwnedKind::Edit(vec!["/etc/hosts".into()])),
        ("card-skill", OwnedKind::Skill("frontend-design:frontend-design".into())), ("card-network", OwnedKind::Network("https://example.com/api".into()))];
    for (name, kind) in kinds {
        let card = ask(&c, kind);
        if name == "card-command" { db::explain_card(&c.runner.conn, card, "Builds frag from this folder and replaces the installed version.").unwrap(); }
        does(&mut c, db::State::NeedsYou);
        shoot(&mut c, name, 100, 20);
        if name == "card-command" {
            shoot(&mut c, "narrow", 50, 24);
            std::thread::sleep(Duration::from_millis(310));
            c.press('3');
            type_str(&mut c.f.app, "najprv spusti testy");
            shoot(&mut c, "card-refuse", 100, 20);
            c.key(KeyCode::Esc);
        }
        db::settle(&c.runner.conn, card, None).unwrap();
    }
    let reset = Some(crate::model::now_ms() + 5_000_000);
    let cards = [("card-quota", Card::Quota { until: reset, hits: 1, agent: None }), ("card-rounds", Card::Rounds), ("card-goal", Card::Goal { rounds: 10, tokens: 312_000 }),
        ("card-quota-warning", Card::QuotaWarning { job: 1, agent: AgentKind::Codex, alternative: Some(AgentKind::Claude), label: "Weekly".into(), percent: 0.93, reset })];
    for (name, card) in cards {
        let id = db::add_card(&c.runner.conn, &c.sid, "executor", 0, &card).unwrap();
        shoot(&mut c, name, 100, 20);
        db::settle(&c.runner.conn, id, None).unwrap();
    }
    does(&mut c, db::State::Paused);
    shoot(&mut c, "paused", 100, 20);
    c.answers(turn, "Server a stranka su hotove, testy este nie.");
    c.write(Entry::new(Kind::Error, "The Claude process ended: exit 1").role("coordinator").parent(turn));
    db::set_state(&c.runner.conn, &c.sid, db::State::Works).unwrap();
    c.write(Entry::new(Kind::User, "pridaj aj tmavy rezim"));
    shoot(&mut c, "waiting", 100, 20);
    ask(&c, OwnedKind::Command("rm -r data".into()));
    ask(&c, OwnedKind::Command("npm install".into()));
    let long = "V=~/Work/todo-verify; mkdir -p $V && cat > $V/check.js <<'EOF'\n'use strict';\n// Opens the page and adds one task.\nconst { spawn } = require('node:child_process');\nconst URL_ = 'http://127.0.0.1:3210/';\n\nasync function main() {\n  const server = spawn('node', ['server.js'], { stdio: 'ignore' });\n  await new Promise((resolve) => setTimeout(resolve, 700));\n  const tasks = await (await fetch(`${URL_}api/todos`)).json();\n  console.log(tasks.length === 0 ? 'PASS' : 'FAIL');\n  server.kill();\n}\n\nmain();\nEOF\ncd $V && node check.js 2>&1 | tail -5; rm -f \"$V/check.js\"".to_owned();
    does(&mut c, db::State::NeedsYou);
    shoot(&mut c, "cards", 100, 20);
    c.runner.conn.execute("UPDATE crew_inbox SET status='done' WHERE kind='card'", []).unwrap();
    let card = ask(&c, OwnedKind::Command(long));
    db::explain_card(&c.runner.conn, card, "Writes a script to ~/Work/todo-verify and runs it against a local server.").unwrap();
    shoot(&mut c, "card-long", 100, 20);
    c.key(KeyCode::Enter);
    shoot(&mut c, "card-whole", 100, 30);

    let mut c = empty();
    let turn = c.asks(FIRST);
    c.job(1, "executor", JobState::Runs, None);
    does(&mut c, db::State::Works);
    acts(&c, 1, "executor");
    c.write(Entry::new(Kind::User, "tlacidla nech su zelene").with(json!({"images": [], "added": "executor", "turn": turn})));
    let arrived = json!([{"task": {"id": 3, "text": "a este tmavy rezim", "at": now_ms()}, "place": "unknown"}]);
    save(&c, None, queue(&[(1, "napis README k tomuto projektu"), (2, "pozri, preco v omarchy-menu-omni padaju testy")], Value::Null, arrived));
    c.see(100, 30);
    c.key(KeyCode::Up);
    shoot(&mut c, "queue", 100, 30);
    c.key(KeyCode::Esc);
    type_str(&mut c.f.app, "/next");
    c.key(KeyCode::Enter);
    shoot(&mut c, "next", 100, 22);
    c.key(KeyCode::Esc);
    let mut cfg = crate::config::Config::default();
    cfg.btw = Some(crate::crew::aside::Settings { agent: AgentKind::Claude, model: String::new(), effort: String::new() });
    for (question, answer) in [("ktory port pouziva server?", "3210, `server.js` ho cita z `PORT`."),
        ("preco sa uklada do suboru a nie do databazy?", "Zadanie chce backend bez externych balickov. Executor preto zvolil jeden JSON subor:\n\n- `store.js` ho cita pri starte\n- kazda zmena ho zapise cely")] {
        let known = crate::crew::aside::list(&c.runner.conn, &c.sid).unwrap().first().map(|aside| aside.id);
        let id = crate::crew::aside::enqueue(&c.runner, &c.sid, known, question, &cfg).unwrap();
        c.runner.conn.execute("UPDATE aside_messages SET state='done' WHERE aside_id=?1", [id]).unwrap();
        c.runner.conn.execute("INSERT INTO aside_messages(aside_id,kind,text,at,state) VALUES(?1,'answer',?2,?3,'done')", rusqlite::params![id, answer, now_ms()]).unwrap();
    }
    type_str(&mut c.f.app, "/btw");
    c.key(KeyCode::Enter);
    shoot(&mut c, "btw", 100, 22);
    c.key(KeyCode::Esc);
    let older = crate::crew::aside::enqueue(&c.runner, &c.sid, None, "ake balicky pouziva stranka?", &cfg).unwrap();
    c.runner.conn.execute("UPDATE aside_messages SET state='done' WHERE aside_id=?1", [older]).unwrap();
    type_str(&mut c.f.app, "/btw list");
    c.key(KeyCode::Enter);
    shoot(&mut c, "btw-list", 100, 22);
    c.key(KeyCode::Esc);

    let mut c = empty();
    done(&mut c, &[]);
    does(&mut c, db::State::Idle);
    shoot(&mut c, "chat", 100, 34);
    save(&c, None, json!({"coordinator_commands": [{"name": "code-review", "about": "Review the current diff for bugs"}, {"name": "init", "about": "Write a CLAUDE.md for this project"}]}));
    c.press('/');
    shoot(&mut c, "commands", 100, 27);
    c.key(KeyCode::Esc);
    c.key(KeyCode::Backspace);
    for folder in ["src", "test"] { std::fs::create_dir_all(c.folder.join(folder)).unwrap(); }
    std::fs::write(c.folder.join("server.js"), "").unwrap();
    for (name, about) in [("omarchy", "Customize the Omarchy desktop"), ("frontend-design", "Guidance for distinctive visual design")] {
        let skill = c.f.app.ctx.paths.home.join(".claude/skills").join(name);
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(skill.join("SKILL.md"), format!("---\nname: {name}\ndescription: {about}\n---\n")).unwrap();
    }
    type_str(&mut c.f.app, "uprav vzhlad podla @");
    until(&mut c, "the names", |out| out.contains("omarchy") && out.contains("src/"));
    shoot(&mut c, "names", 100, 26);
    type_str(&mut c.f.app, "fr");
    c.key(KeyCode::Tab);
    clip(&mut c, Ok(super::super::paste::Clip::Image(PNG.into())));
    ctrl_v(&mut c);
    until(&mut c, "the image", |out| out.contains("[Image #1]"));
    super::super::pictures::turn_on(true);
    c.key(KeyCode::Enter);
    let Command::Images { text, images, .. } = c.told() else { panic!("no image was sent") };
    let takes = c.write(Entry::new(Kind::User, &text).with(json!({"images": images})));
    let turn = c.turn("coordinator", None, json!({"takes": takes, "message": text}));
    c.write(Entry::new(Kind::Tool, "frontend-design").role("coordinator").parent(turn).with(json!({"id": "1", "name": "Skill"})));
    c.answers(turn, "Vzhlad som upravil podla obrazka.");
    c.see(100, 30);
    shoot(&mut c, "image", 100, 30);
    super::super::pictures::turn_on(false);
    type_str(&mut c.f.app, "/mode");
    c.key(KeyCode::Enter);
    shoot(&mut c, "mode", 100, 26);
    c.key(KeyCode::Esc);
    for _ in 0..2 { c.key(KeyCode::BackTab); }
    shoot(&mut c, "bypass", 100, 22);
    c.key(KeyCode::Esc);

    serves(&c);
    shoot(&mut c, "background", 100, 22);
    c.key(KeyCode::Up);
    c.key(KeyCode::Enter);
    shoot(&mut c, "detail-background", 100, 16);

    let mut c = empty();
    long_work(&c, FIRST, "Todo appka je hotova: `node --test` preslo 16/16 a API reaguje spravne.");
    does(&mut c, db::State::Idle);
    shoot(&mut c, "summary", 100, 18);
    c.key(KeyCode::Enter);
    shoot(&mut c, "summary-open", 100, 22);
    shoot(&mut c, "summary-narrow", 50, 28);
    c.key(KeyCode::Esc);
    contexts(&c);
    look(&mut c.f.app);
    type_str(&mut c.f.app, "/context");
    c.key(KeyCode::Enter);
    c.key(KeyCode::Down);
    shoot(&mut c, "context", 100, 26);
    shoot(&mut c, "context-narrow", 50, 18);
    c.key(KeyCode::Esc);
    let timer = |text: &str, minutes: i64, every| json!({"text": text, "command": Command::Message(text.into()), "at": crate::model::now_ms() + minutes * 60_000, "every": every, "made": 0});
    save(&c, None, json!({"goal": {"text": "all tests pass and the page works on a phone", "rounds": 3, "tokens": 120_000},
        "timers": [timer("check the build", 12, json!({"ms": 1_800_000})), timer("/review", 95, json!(null)), timer("look at the open issues", (crate::crew::later::parse_schedule("daily 9:00 x", crate::model::now_ms()).unwrap().0 - crate::model::now_ms()) / 60_000 + 1, json!({"daily": 540}))]}));
    type_str(&mut c.f.app, "/goal");
    c.key(KeyCode::Enter);
    shoot(&mut c, "goal", 100, 14);
    shoot(&mut c, "goal-narrow", 50, 18);

    let mut c = empty();
    done(&mut c, &LEFT);
    does(&mut c, db::State::Idle);
    shoot(&mut c, "not-finished", 100, 20);
    c.key(KeyCode::Enter);
    c.see(100, 26);
    for _ in 0..4 { c.key(KeyCode::Down); }
    c.key(KeyCode::Enter);
    shoot(&mut c, "not-finished-open", 100, 26);
    for _ in 0..4 { c.key(KeyCode::Up); }
    c.key(KeyCode::Enter);
    c.key(KeyCode::Esc);
    let turn = c.asks("ako to cele spustim?");
    c.answers(turn, "```\ncd ~/Work/todo\nnode server.js\n```\nPotom otvor http://127.0.0.1:3210. Server zastavis cez Ctrl+C.");
    let turn = c.asks("vyzera to dobre");
    c.answers(turn, "Super. Zmeny ostavaju necommitnute, ako si chcel.");
    shoot(&mut c, "later", 100, 32);
    c.key(KeyCode::Up);
    shoot(&mut c, "selected", 100, 32);
    c.key(KeyCode::Enter);
    c.see(100, 32);
    for _ in 0..3 { c.key(KeyCode::Down); }
    c.key(KeyCode::Enter);
    shoot(&mut c, "detail-job", 100, 24);
    c.key(KeyCode::Esc);
    c.key(KeyCode::Esc);

    let mut c = empty();
    let turn = done(&mut c, &[]);
    in_git(&c);
    let store = c.folder.join("store.js");
    std::fs::write(&store, "'use strict';\n\nconst fs = require('node:fs');\nconst count = 1;\n\nfunction load(file) {\n  const list = JSON.parse(fs.readFileSync(file, 'utf8'));\n  return list;\n}\n").unwrap();
    changed(&c, turn, &store);
    does(&mut c, db::State::Idle);
    c.see(100, 24);
    c.key(KeyCode::Enter);
    c.see(100, 24);
    for _ in 0..8 { c.key(KeyCode::Down); }
    c.key(KeyCode::Up);
    c.key(KeyCode::Enter);
    shoot(&mut c, "detail-turn", 100, 40);
    c.press('c');
    shoot(&mut c, "changes", 100, 18);
    c.key(KeyCode::Down);
    c.key(KeyCode::Enter);
    shoot(&mut c, "diff", 100, 22);

    let mut c = with_roles();
    models(&mut c);
    c.runner.rename_session(&c.sid, "todo stranka").unwrap();
    shoot(&mut c, "roles", 100, 18);
    c.key(KeyCode::Down);
    let mut next = CrewDef::built_in().roles["executor"].clone();
    (next.agent, next.model, next.effort) = (AgentKind::Claude, "opus".into(), "high".into());
    save(&c, None, json!({"next_roles": {"executor": next}}));
    shoot(&mut c, "roles-change", 100, 18);
    shoot(&mut c, "roles-narrow", 46, 20);
    c.key(KeyCode::Enter);
    shoot(&mut c, "roles-model", 100, 18);
    c.key(KeyCode::Esc);
    for _ in 0..2 { c.key(KeyCode::Right); }
    c.key(KeyCode::Enter);
    shoot(&mut c, "roles-more", 100, 18);
    for _ in 0..5 { c.key(KeyCode::Down); }
    c.key(KeyCode::Enter);
    shoot(&mut c, "role-form", 100, 18);
    for _ in 0..2 { c.key(KeyCode::Esc); }
    c.press('s');
    type_str(&mut c.f.app, "two-claudes");
    shoot(&mut c, "roles-preset", 100, 18);
    c.key(KeyCode::Esc);
    c.key(KeyCode::Esc);
    type_str(&mut c.f.app, "/usage");
    c.key(KeyCode::Enter);
    let end = Instant::now() + Duration::from_secs(5);
    while AgentKind::ALL.into_iter().any(|agent| matches!(c.f.app.live.quota(agent), crate::live::State::Loading)) && Instant::now() < end {
        c.f.app.tick_live(crate::model::now_ms());
        std::thread::sleep(Duration::from_millis(5));
    }
    shoot(&mut c, "usage", 100, 18);
    c.key(KeyCode::Enter);
    shoot(&mut c, "usage-agent", 100, 34);
    for _ in 0..2 { c.key(KeyCode::Esc); }
    does(&mut c, db::State::Works);
    c.key(KeyCode::Esc);
    shoot(&mut c, "list", 100, 18);
    c.press('q');
    shoot(&mut c, "quit", 100, 22);
    c.key(KeyCode::Esc);
    let crews = c.f.app.ctx.cfg.crews.clone();
    c.f.app.ctx.cfg.crews.insert("two-claudes".into(), toml::toml! {
        mode = "auto"
        [roles.coordinator]
        agent = "claude"
        [roles.executor]
        agent = "claude"
        model = "sonnet"
        access = "write"
        [roles.reviewer]
        agent = "agy"
        run = "after_changes"
    }.into());
    let home = c.f.app.ctx.paths.home.clone();
    for name in ["work/todos", "work/todos-old", "work/shop"] { std::fs::create_dir_all(home.join(name)).unwrap(); }
    c.f.app.cwd = home.join("work/shop").to_string_lossy().into_owned();
    c.f.app.ctx.cfg.frag.agents = AgentKind::ALL.map(|agent| agent.as_str().to_owned()).to_vec();
    c.press('n');
    c.key(KeyCode::Up);
    type_str(&mut c.f.app, "~/work/tod");
    shoot(&mut c, "start-folder", 100, 26);
    c.key(KeyCode::Enter);
    super::open_in(&mut c.f.app, "Crew");
    shoot(&mut c, "start", 100, 26);
    super::to_field(&mut c.f.app, crate::tui::open_dialog::Focus::Preset);
    c.key(KeyCode::Right);
    shoot(&mut c, "start-preset", 100, 26);
    super::to_field(&mut c.f.app, crate::tui::open_dialog::Focus::Agent);
    super::open_in(&mut c.f.app, "Solo");
    shoot(&mut c, "solo-start", 100, 26);
    c.f.app.ctx.cfg.crews = crews;
    c.key(KeyCode::Esc);
    c.press(',');
    let at = locate(&mut c.f.app, " Crew");
    click(&mut c.f.app, at);
    models(&mut c);
    shoot(&mut c, "settings", 100, 30);
    let at = locate(&mut c.f.app, " Solo");
    click(&mut c.f.app, at);
    shoot(&mut c, "solo-settings", 100, 18);

    // The settings have loaded the models of every agent.
    let mut settings = std::mem::replace(&mut c, empty());
    std::mem::swap(&mut c.f.app.live, &mut settings.f.app.live);
    let def = crate::crew::def::tests::solo_of_all();
    c.runner.conn.execute("UPDATE crews SET name='solo',def_json=?1 WHERE session_id=?2", [&serde_json::to_string(&def).unwrap(), &c.sid]).unwrap();
    does(&mut c, db::State::Works);
    let sid = c.sid.clone();
    c.f.app.show_crew(&sid, false);
    let takes = c.write(Entry::new(Kind::User, FIRST));
    let turn = c.turn("coordinator", None, json!({"takes": takes, "agent": "claude"}));
    c.write(Entry::new(Kind::Said, "The folder is empty. I write the server first, then the page.").role("coordinator").parent(turn));
    c.write(Entry::new(Kind::Changes, "").role("coordinator").parent(turn).with(json!({"files": [{"path": c.folder.join("server.js"), "status": "A", "added": 96, "removed": 0}]})));
    c.write(Entry::new(Kind::Subagent, "Compare ways to store the todos").role("coordinator").parent(turn).with(json!({"native_id": "a"})));
    c.write(Entry::new(Kind::Tool, "store.js").role("coordinator").parent(turn).with(json!({"id": "1", "name": "Read", "agent": "a"})));
    shoot(&mut c, "solo-works", 100, 20);
    c.write(Entry::new(Kind::Subagent, "").role("coordinator").parent(turn).with(json!({"native_id": "a", "ended": true, "ok": true, "tokens": {"new": 11_000, "cached": 0, "out": 900}})));
    c.write(Entry::new(Kind::TurnEnd, "").role("coordinator").parent(turn).with(json!({"tokens": {"new": 38_000, "cached": 0, "out": 3_000}})));
    c.job(1, "codex", JobState::Done, Some(report(Outcome::Done, "Two writes at once could lose a todo.", &[])));
    let work = c.turn("codex", Some(1), json!({"agent": "codex"}));
    c.write(Entry::new(Kind::Said, "I look at how the store writes its file.").role("codex").job(Some(1)).parent(work));
    c.write(Entry::new(Kind::Command, "node --test").role("codex").job(Some(1)).parent(work).with(json!({"exit": 0})));
    c.write(Entry::new(Kind::TurnEnd, "").role("codex").job(Some(1)).parent(work));
    c.answers(turn, "Todo appka je hotova: `node --test` preslo 16/16. Codex nasiel subeh dvoch zapisov, opravil som ho.\n\nSpustenie: `node server.js`, potom http://127.0.0.1:3210.");
    does(&mut c, db::State::Idle);
    shoot(&mut c, "solo-answer", 100, 26);
    type_str(&mut c.f.app, "/agent");
    c.key(KeyCode::Enter);
    shoot(&mut c, "solo-agent", 100, 14);
    c.key(KeyCode::Esc);
    type_str(&mut c.f.app, "/model");
    c.key(KeyCode::Enter);
    shoot(&mut c, "solo-model", 100, 26);
    c.key(KeyCode::Esc);
    c.write(Entry::new(Kind::Notice, "From here on the crew default works in this session: coordinator Claude, executor Codex, planner Claude, reviewer Agy, tester Claude."));
    c.runner.conn.execute("UPDATE crews SET name='default',def_json=?1 WHERE session_id=?2", [&serde_json::to_string(&CrewDef::built_in()).unwrap(), &c.sid]).unwrap();
    let turn = c.asks("Pridaj filter hotovych uloh.");
    c.write(Entry::new(Kind::Said, "The Executor adds the filter to the page.").role("coordinator").parent(turn));
    c.write(Entry::new(Kind::TurnEnd, "").role("coordinator").parent(turn).with(json!({"tokens": {"new": 8_000, "cached": 0, "out": 500}})));
    c.answers(turn, "Filter je na stranke.");
    does(&mut c, db::State::Idle);
    shoot(&mut c, "solo-turned", 100, 34);
}

/// Takes the place of the file manager: what was to be shown, and what it says.
fn file_manager(c: &mut Crew, says: fn() -> Shown) -> std::sync::mpsc::Receiver<PathBuf> {
    let (tx, rx) = std::sync::mpsc::channel();
    let tx = std::sync::Mutex::new(tx);
    c.f.app.crew_calls.reveal = std::sync::Arc::new(move |path: &Path| { tx.lock().unwrap().send(path.to_owned()).unwrap(); Ok(says()) });
    c.f.app.ctx.cfg.frag.mouse = true;
    rx
}

/// What the line says once the file manager answered.
fn said(c: &mut Crew) -> String {
    let end = Instant::now() + Duration::from_secs(10);
    loop {
        let out = c.see(120, 30);
        if let Some(msg) = &c.f.app.msg { return msg.text.clone(); }
        if c.f.app.mouse.clipboard.status().is_some() { return out; }
        assert!(Instant::now() < end, "no answer: {out}");
    }
}

const SIZES: [(u16, u16); 4] = [(160, 8), (120, 30), (60, 16), (50, 30)];

#[test]
fn o_shows_the_chosen_file_of_the_changes() {
    let mut c = crew();
    in_git(&c);
    let notes = c.folder.join("notes.txt");
    std::fs::write(&notes, "old\n").unwrap();
    let turn = c.asks("change them");
    changed(&c, turn, &notes);
    c.answers(turn, "Changed.");
    let shown = file_manager(&mut c, || Shown::File);
    let got = || shown.recv_timeout(Duration::from_secs(10)).unwrap();
    c.see(100, 30);
    c.key(KeyCode::Enter);
    c.press('c');
    for (w, h) in SIZES { let out = c.see(w, h); assert!(out.contains("o Show in folder"), "{w}x{h}: {out}"); }
    c.see(100, 30);
    c.key(KeyCode::Down);
    c.press('o');
    assert_eq!(got(), c.folder.join("quota.rs"));
    assert_eq!(said(&mut c), "shown in the file manager");
    c.key(KeyCode::Enter);
    for (w, h) in SIZES { let out = c.see(w, h); assert!(out.contains("o Show in folder"), "{w}x{h}: {out}"); }
    let at = locate(&mut c.f.app, "Show in folder");
    click(&mut c.f.app, at);
    assert_eq!(got(), c.folder.join("quota.rs"));
    // The list behind the diff gets one more file before this one.
    let other = c.folder.join("a.txt");
    std::fs::write(&other, "old\n").unwrap();
    let turn = c.asks("more");
    changed(&c, turn, &other);
    c.see(100, 30);
    c.press('o');
    assert_eq!(got(), c.folder.join("quota.rs"));
}

#[test]
fn a_click_on_a_name_shows_the_file_and_the_rest_of_the_row_does_not() {
    let mut c = crew();
    whole_course(&c, "add the quotas");
    let shown = file_manager(&mut c, || Shown::Folder("/gone".into()));
    for (w, h) in SIZES {
        c.see(w, h);
        assert!(shown.try_recv().is_err());
    }
    c.see(120, 30);
    let (x, y) = locate(&mut c.f.app, "server.js");
    for at in [(x, y), (x + 8, y)] {
        std::thread::sleep(Duration::from_millis(460));
        render(&mut c.f.app, 120, 30);
        click(&mut c.f.app, at);
        assert_eq!(shown.recv_timeout(Duration::from_secs(10)).unwrap(), c.folder.join("server.js"));
    }
    assert_eq!(said(&mut c), "the file is gone: opened /gone");
    // Behind the name, at its lines, and on the dot before it.
    for at in [(x + 9, y), (x - 2, y)] {
        std::thread::sleep(Duration::from_millis(460));
        render(&mut c.f.app, 120, 30);
        click(&mut c.f.app, at);
    }
    std::thread::sleep(Duration::from_millis(100));
    assert!(shown.try_recv().is_err());
    // Only the name stands out under the mouse.
    render(&mut c.f.app, 120, 30);
    c.f.app.drag_mouse(MouseEvent { kind: MouseEventKind::Moved, column: x, row: y, modifiers: KeyModifiers::NONE });
    let buf = render_buffer(&mut c.f.app, 120, 30);
    let lit: String = (0..120).filter(|&at| buf[(at, y)].modifier.contains(ratatui::style::Modifier::UNDERLINED))
        .map(|at| buf[(at, y)].symbol()).collect();
    assert_eq!(lit, "server.js");
}

#[test]
fn without_a_desktop_the_path_is_copied() {
    let mut c = crew();
    whole_course(&c, "add the quotas");
    let shown = file_manager(&mut c, || Shown::NoDesktop);
    c.see(120, 30);
    let at = locate(&mut c.f.app, "store.js +");
    click(&mut c.f.app, at);
    assert_eq!(shown.recv_timeout(Duration::from_secs(10)).unwrap(), c.folder.join("store.js"));
    let end = Instant::now() + Duration::from_secs(10);
    while !c.see(120, 30).contains("no desktop here: path copied") {
        c.f.app.mouse.clipboard.poll();
        assert!(Instant::now() < end);
    }
}

#[test]
fn btw_conversation_list_keys_and_sizes() {
    use crate::crew::aside;
    let mut c = crew();
    let control = |c: &mut Crew, key| c.f.app.on_key(crossterm::event::KeyEvent::new(KeyCode::Char(key), crossterm::event::KeyModifiers::CONTROL));
    let id = aside::enqueue(&c.runner, &c.sid, None, "why store?", &c.f.app.ctx.cfg).unwrap();
    c.runner.conn.execute("UPDATE aside_messages SET state='done' WHERE aside_id=?1", [id]).unwrap();
    c.runner.conn.execute("INSERT INTO aside_messages(aside_id,kind,text,at,state) VALUES(?1,'answer','**priority**',1,'done')", [id]).unwrap();
    type_str(&mut c.f.app, "/btw");
    c.key(KeyCode::Enter);
    for (w, h) in [(160, 8), (120, 30), (60, 16), (50, 30)] {
        let out = c.see(w, h);
        for word in ["btw", "only reads", "why store?", "priority", "ctrl+s", "esc"] { assert!(out.contains(word), "{word}: {out}"); }
    }
    control(&mut c, 'n');
    assert!(!c.see(120, 30).contains("priority"));
    // Esc closes the list of files first and keeps the question.
    std::fs::create_dir_all(c.f.app.ctx.paths.home.join("src")).unwrap();
    type_str(&mut c.f.app, "why @~/s");
    let out = c.see(120, 30);
    assert!(out.contains("tab Complete") && !out.contains("ctrl+n New"), "{out}");
    c.key(KeyCode::Esc);
    let out = c.see(120, 30);
    assert!(out.contains("why @~/s") && out.contains("ctrl+n New"), "{out}");
    c.key(KeyCode::Esc);
    type_str(&mut c.f.app, "/btw list");
    c.key(KeyCode::Enter);
    assert!(c.see(60, 16).contains("why store?"));
    c.key(KeyCode::Enter);
    control(&mut c, 's');
    assert_eq!(c.told(), Command::Message("**priority**".into()));
    type_str(&mut c.f.app, "/btw");
    c.key(KeyCode::Enter);
    c.f.app.on_paste("/stop");
    control(&mut c, 's');
    assert_eq!(c.told(), Command::Message("/stop".into()));
    type_str(&mut c.f.app, "/btw list");
    c.key(KeyCode::Enter);
    c.key(KeyCode::Esc);
    assert!(!c.see(120, 30).contains("why store?"));
}

#[test]
fn btw_names_what_its_agent_runs_unasked_and_the_list_shows_times() {
    use crate::crew::aside;
    let mut c = crew();
    let rules = c.f.app.ctx.paths.home.join(".codex/rules");
    std::fs::create_dir_all(&rules).unwrap();
    std::fs::write(rules.join("default.rules"), "prefix_rule(pattern=[\"git\", \"tag\"], decision=\"allow\")\n").unwrap();
    let mut cfg = crate::config::Config::default();
    cfg.btw = Some(aside::Settings { agent: AgentKind::Codex, model: String::new(), effort: String::new() });
    let id = aside::enqueue(&c.runner, &c.sid, None, &"a long question ".repeat(20), &cfg).unwrap();
    c.runner.conn.execute("UPDATE aside_messages SET state='done' WHERE aside_id=?1", [id]).unwrap();
    type_str(&mut c.f.app, "/btw list");
    c.key(KeyCode::Enter);
    let time = crate::model::local_time(aside::list(&c.runner.conn, &c.sid).unwrap()[0].at);
    let time = time.split_once(' ').unwrap().1;
    for width in [50, 120] {
        let out = c.see(width, 16);
        let row = out.lines().find(|line| line.contains("❯ a long")).unwrap();
        assert!(row.trim_end().ends_with(time) && row.contains("Codex") == (width > 50) && out.contains("   btw") && out.contains("add the button"), "{out}");
    }
    // Another window adds one: the chosen one stays chosen.
    aside::enqueue(&c.runner, &c.sid, None, "newer", &cfg).unwrap();
    db::event(&c.runner.conn, &c.sid, db::Entry::new(Kind::Notice, "news")).unwrap();
    let out = c.see(120, 16);
    assert!(out.contains("newer") && out.contains("❯ a long"), "{out}");
    c.key(KeyCode::Enter);
    let out = c.see(120, 30);
    assert!(out.contains("Codex runs this without asking frag, also here: command(git tag)"), "{out}");
}

#[test]
fn btw_settings_are_only_agent_model_effort() {
    let mut f = fx();
    open_crew_tab(&mut f.app);
    select_row(&mut f.app, "btw");
    f.app.on_key(code(KeyCode::Enter));
    let Some(Dialog::Settings(st)) = &f.app.dialog else { panic!() };
    assert_eq!(st.role.as_ref().unwrap().fields().len(), 3);
    f.app.on_key(code(KeyCode::Right));
    f.app.on_key(code(KeyCode::Enter));
    assert_eq!(crate::config::Config::load(&f.app.ctx.paths).unwrap().btw.unwrap().agent, AgentKind::Codex);
}

#[test]
fn btw_asks_immediately_retries_and_never_wakes_the_runner() {
    let mut c = crew();
    // Stand in for a live worker, so the window never starts a program in a unit test.
    let lock = std::fs::File::create(c.f.app.ctx.paths.data_dir.join("btw-1.lock")).unwrap();
    lock.lock().unwrap();
    type_str(&mut c.f.app, "/btw why?");
    c.key(KeyCode::Enter);
    let out = c.see(60, 16);
    assert!(out.contains("why?") && out.contains("waiting"), "{out}");
    c.runner.conn.execute("UPDATE aside_messages SET state='running'", []).unwrap();
    let out = c.see(60, 16);
    assert!(out.contains("answering"), "{out}");
    lock.unlock().unwrap();
    let out = c.see(60, 16);
    assert!(out.contains("not answered") && out.contains("Retry"), "{out}");
    lock.lock().unwrap();
    c.key(KeyCode::Enter);
    assert_eq!(crate::crew::aside::messages(&c.runner.conn, 1).unwrap().iter().filter(|m| m.text == "why?").count(), 2);
    c.key(KeyCode::Esc);
    assert!(db::take(&c.runner.conn, &c.sid).unwrap().is_none());
    crate::config::set_crew(&c.f.app.ctx.paths, false).unwrap();
    type_str(&mut c.f.app, "/btw");
    c.key(KeyCode::Enter);
    assert!(c.f.app.msg.as_ref().is_some_and(|m| m.text.contains("crews are off")));
}
