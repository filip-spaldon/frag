use super::*;
use super::tasks::{finished, starts, task};
use crate::crew::def::Access;

/// The user's case: the crew could not install frag, and made a job of it.
#[test]
fn install_asks_and_then_runs() {
    let line = "cargo install --offline --locked --path .";
    let mut crew = Crew::with(CrewDef::built_in());
    crew.agents.turn(COORDINATOR, [Step::Ask(command(line), vec![ended(line, 0, ""), done("Nainstalovane.")])]);
    assert_eq!(crew.say("naistaluj to"), State::NeedsYou);
    let (_, role, what) = crew.card();
    assert_eq!((role.as_str(), what.as_str()), (COORDINATOR, line));
    assert_eq!(crew.allow(Scope::Once), State::Idle);
    assert_eq!(crew.answers(), ["Nainstalovane."]);
    assert_eq!(crew.jobs(), 0);
    assert!(crew.cards().is_empty());
    assert_eq!(crew.agents.world().decisions, [agents::Decision::Agent, agents::Decision::Allow]);
}

#[test]
fn denied_permission_reaches_the_coordinator_and_the_user() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [give("executor", "publish it")]);
    crew.agents.turn("executor", [Step::Ask(command("git push origin dev"), vec![]), report("done", "Pushed."), done("")]);
    crew.agents.turn(COORDINATOR, [done("Not pushed.")]);
    assert_eq!(crew.say("push it"), State::NeedsYou);
    crew.deny("not before the review");
    let answer = crew.agents.world().decisions.pop();
    assert_eq!(answer, Some(agents::Decision::Deny { reason: "not before the review".into() }));
    let item = "executor: refused by you: git push origin dev: not before the review";
    assert!(crew.agents.sent(COORDINATOR)[1].contains(item));
    assert_eq!(crew.job(1).state, JobState::Partial);
    assert_eq!(crew.job(1).report.unwrap().status, crate::crew::report::Outcome::Done);
    assert_eq!(crew.open_items(), [item]);
    crew.agents.turn(COORDINATOR, [done("You are welcome.")]);
    crew.say("thanks");
    crew.restore();
    assert_eq!(crew.open_items(), [item]);
    crew.tell(Command::Dismiss(1));
    assert!(crew.open_items().is_empty());
    assert!(crew.refused(Command::Dismiss(7)).contains("job 7"));
}

/// A file with a login is the user's to show, in each mode in which frag decides and for each role, and a yes counts for that one time.
/// In `auto` that is only a role that reads.
#[test]
fn reading_a_login_of_the_project_is_a_question() {
    for mode in [Mode::Ask, Mode::Edits, Mode::Auto] {
        let mut crew = Crew::with(crew_without_checks(mode));
        for file in [".env", ".env.example", "a.txt"] { fs::write(crew.project.join(file), "DB_PASSWORD=x\n").unwrap(); }
        std::os::unix::fs::symlink(".env", crew.project.join("settings")).unwrap();
        for kind in [command("cat .env"), command("cat .env"), command("cat .e*"), command("cat settings"), OwnedKind::Read(crew.project.join(".env")), OwnedKind::Read(crew.project.join("settings"))].into_iter().filter(|_| mode != Mode::Auto) {
            assert!(asks(&mut crew, kind.clone()), "{mode:?} {kind:?}");
            let request = crew.card().0;
            assert!(crew.refused(Command::Decide { request, decision: Decision::Allow, scope: Scope::Crew }).contains("only be allowed once"), "{kind:?}");
            crew.allow(Scope::Once);
        }
        for kind in [command("cat .env.example a.txt"), command("ls -la .env"), command("grep -rn main ."), OwnedKind::Read(crew.project.join(".env.example")), OwnedKind::Read(crew.project.clone())] { assert!(!asks(&mut crew, kind.clone()), "{mode:?} {kind:?}"); }
        crew.agents.turn(COORDINATOR, [give("planner", "look")]);
        crew.agents.turn("planner", [Step::Ask(command("cat .env"), vec![report("done", "ok"), done("")])]);
        crew.agents.turn(COORDINATOR, [done("ok")]);
        assert_eq!(crew.say("look"), State::NeedsYou, "{mode:?}");
        assert_eq!(crew.card().1, "planner");
        crew.deny("no");
    }
}

#[test]
fn every_role_asks_in_ask_mode() {
    for name in [COORDINATOR, "executor", "tester"] {
        let mut crew = Crew::with(CrewDef { mode: Mode::Ask, ..CrewDef::built_in() });
        let ask = |then| Step::Ask(command("cargo test"), then);
        if name == COORDINATOR {
            crew.agents.turn(name, [ask(vec![done("ok")])]);
        } else {
            crew.agents.turn(COORDINATOR, [give(name, "test it")]);
            crew.agents.turn(name, [ask(vec![report("done", "Passed."), done("")])]);
            crew.agents.turn(COORDINATOR, [done("ok")]);
        }
        assert_eq!(crew.say("test it"), State::NeedsYou, "{name}");
        let (_, role, what) = crew.card();
        assert_eq!((role.as_str(), what.as_str()), (name, "cargo test"));
        crew.allow(Scope::Once);
        assert_eq!(crew.answers(), ["ok"]);
    }
}

#[test]
fn planner_may_read_memory() {
    for mode in Mode::ALL {
        let mut crew = Crew::with(crew_without_checks(mode));
        let read = OwnedKind::Tool { server: "frag".into(), name: "memory_read".into() };
        crew.agents.turn(COORDINATOR, [give("planner", "plan it")]);
        crew.agents.turn("planner", [Step::Ask(read, vec![report("done", "Planned."), done("")])]);
        crew.agents.turn(COORDINATOR, [done("ok")]);
        assert_eq!(crew.say("plan it"), State::Idle, "{mode:?}");
        assert_eq!(crew.agents.world().decisions, [agents::Decision::Allow]);
    }
}

/// Asks for `kind` in a turn of the Coordinator and tells whether the user got a card.
fn asks(crew: &mut Crew, kind: OwnedKind) -> bool {
    crew.agents.turn(COORDINATOR, [Step::Ask(kind, vec![]), done("ok")]);
    crew.say("go") == State::NeedsYou
}

#[test]
fn an_answer_for_the_crew_holds_for_the_same_command_of_the_same_role() {
    let line = || command("cargo install --path .");
    let mut crew = Crew::with(crew_without_checks(Mode::Edits));
    assert!(asks(&mut crew, line()));
    crew.allow(Scope::Once);
    assert!(asks(&mut crew, line()));
    crew.allow(Scope::Crew);
    assert!(!asks(&mut crew, line()));
    assert!(asks(&mut crew, command("cargo install --path . --force")));
    crew.deny("no");
    crew.agents.turn(COORDINATOR, [give("executor", "install it")]);
    crew.agents.turn("executor", [Step::Ask(line(), vec![report("done", "ok"), done("")])]);
    crew.agents.turn(COORDINATOR, [done("ok")]);
    assert_eq!(crew.say("go"), State::NeedsYou, "another role");
    crew.allow(Scope::Once);
    // It cannot lift the limits of the mode, and it is gone with the crew.
    crew.tell(Command::Mode(Mode::Plan));
    assert!(!asks(&mut crew, line()));
    assert!(matches!(crew.agents.world().decisions.last(), Some(agents::Decision::Deny { .. })));
    crew.tell(Command::Mode(Mode::Edits));
    assert!(asks(&mut crew, line()), "a stricter mode ended it");
    crew.allow(Scope::Crew);
    crew.tell(Command::Finish);
    assert!(asks(&mut crew, line()));
}

/// The process of a crew ends when nobody needs it for a while. What the user allowed does not.
#[test]
fn an_answer_for_the_crew_outlives_its_process() {
    let line = || command("cargo install --path .");
    let mut crew = Crew::with(crew_without_checks(Mode::Edits));
    let notes = crew.paths.home.join("notes");
    fs::create_dir_all(&notes).unwrap();
    assert!(asks(&mut crew, line()));
    crew.allow(Scope::Crew);
    assert!(asks(&mut crew, OwnedKind::Edit(vec![notes.join("a.md")])));
    crew.allow(Scope::Crew);
    crew.tell(Command::Pause(true));
    crew.restore();
    assert!(!asks(&mut crew, line()));
    assert!(!asks(&mut crew, OwnedKind::Edit(vec![notes.join("b.md")])));
    assert!(asks(&mut crew, command("cargo install --path . --force")), "nothing wider");
    crew.deny("no");
    crew.tell(Command::Finish);
    crew.restore();
    assert!(asks(&mut crew, line()), "the crew has ended");
}

#[test]
fn a_changed_role_or_a_stricter_mode_ends_what_was_allowed() {
    let line = || command("cargo install --path .");
    let changed = |change: fn(&mut RoleDef)| {
        let mut role = crew_without_checks(Mode::Edits).roles.remove("executor").unwrap();
        change(&mut role);
        Command::SetRole { name: "executor".into(), role: Some(role) }
    };
    for (what, command, ends) in [
        ("job", changed(|role| role.job.push_str(" Be brief.")), false),
        ("less strict", Command::Mode(Mode::Auto), false),
        ("agent", changed(|role| role.agent = AgentKind::Claude), true),
        ("access", changed(|role| role.access = crate::crew::def::Access::Tests), true),
        ("stricter", Command::Mode(Mode::Ask), true),
    ] {
        let mut crew = Crew::with(crew_without_checks(Mode::Edits));
        crew.agents.turn(COORDINATOR, [give("executor", "install it")]);
        crew.agents.turn("executor", [Step::Ask(line(), vec![report("done", "ok"), done("")])]);
        crew.agents.turn(COORDINATOR, [done("ok")]);
        assert_eq!(crew.say("go"), State::NeedsYou);
        crew.allow(Scope::Crew);
        crew.tell(command);
        crew.restore();
        assert_eq!(crew.runner.as_ref().unwrap().runtime.grants.is_empty(), ends, "{what}");
    }
}

#[test]
fn an_allowance_that_cannot_be_read_is_none() {
    let line = || command("cargo install --path .");
    for broken in [json!(7), json!({"coordinator": {"gemini": [], "claude": [{"everything": true}, 3]}}),
        json!({"coordinator": {"claude": [{"command": {"line": "cargo install --path ."}}, {"command": {"line": "cargo install --path .", "cwd": "/", "all": 1}}]}})] {
        let mut crew = Crew::with(crew_without_checks(Mode::Edits));
        assert!(asks(&mut crew, line()));
        crew.allow(Scope::Crew);
        crew.kill();
        crew.store.conn.execute("UPDATE crews SET runtime_json=json_set(runtime_json,'$.grants',json(?1))", [broken.to_string()]).unwrap();
        crew.restore();
        assert!(asks(&mut crew, line()), "{broken}");
    }
}

#[test]
fn an_answer_for_the_crew_holds_for_edits_in_the_same_folder() {
    let mut crew = Crew::with(crew_without_checks(Mode::Edits));
    let notes = crew.paths.home.join("notes");
    fs::create_dir_all(notes.join("deep")).unwrap();
    fs::write(crew.paths.home.join("plan.md"), "plan\n").unwrap();
    std::os::unix::fs::symlink(crew.paths.home.join("plan.md"), notes.join("link.md")).unwrap();
    let edit = |files: &[&str]| OwnedKind::Edit(files.iter().map(|file| notes.join(file)).collect());
    assert!(asks(&mut crew, edit(&["a.md"])));
    crew.allow(Scope::Crew);
    assert!(!asks(&mut crew, edit(&["b.md"])));
    for other in [&["deep/c.md"][..], &["../notes-old/a.md"], &["link.md"], &["b.md", "../plan.md"]] {
        assert!(asks(&mut crew, edit(other)), "{other:?}");
        crew.deny("no");
    }
}

/// A link can lead to a file that is not there yet, and an edit makes it.
#[test]
fn an_allowance_for_a_folder_does_not_follow_its_links() {
    let mut crew = Crew::with(crew_without_checks(Mode::Ask));
    let (project, home) = (crew.project.clone(), crew.paths.home.clone());
    fs::create_dir_all(project.join(".git/hooks")).unwrap();
    assert!(asks(&mut crew, OwnedKind::Edit(vec![project.join("lib.rs")])));
    crew.allow(Scope::Crew);
    assert!(!asks(&mut crew, OwnedKind::Edit(vec![project.join("other.rs")])));
    for (link, target) in [("hook", project.join(".git/hooks/pre-commit")), ("start", home.join(".bashrc")), ("near", ".git/hooks/post-commit".into()), ("round", "round".into())] {
        std::os::unix::fs::symlink(&target, project.join(link)).unwrap();
        assert!(asks(&mut crew, OwnedKind::Edit(vec![project.join(link)])), "{link}");
        let request = crew.card().0;
        assert!(crew.refused(Command::Decide { request, decision: Decision::Allow, scope: Scope::Crew }).contains("once"), "{link}");
        crew.deny("no");
    }
    // A command that writes through one is not allowed for longer either.
    assert!(asks(&mut crew, command("cp new.sh hook")));
    let request = crew.card().0;
    assert!(crew.refused(Command::Decide { request, decision: Decision::Allow, scope: Scope::Crew }).contains("once"));
    crew.deny("no");
}

/// The user says yes to the folder that the card was about, not to where its name leads by then.
#[test]
fn an_allowance_is_for_the_folder_of_the_card() {
    let mut crew = Crew::with(crew_without_checks(Mode::Edits));
    let home = crew.paths.home.clone();
    for folder in ["notes", "other"] { fs::create_dir_all(home.join(folder)).unwrap(); }
    let point = |folder: &str| { _ = fs::remove_file(home.join("link")); std::os::unix::fs::symlink(home.join(folder), home.join("link")).unwrap(); };
    let edit = |file: &str| OwnedKind::Edit(vec![home.join(file)]);
    point("notes");
    assert!(asks(&mut crew, edit("link/a.md")));
    let db::Card::Permission { request, .. } = crew.cards().pop().unwrap().2 else { panic!() };
    let notes = home.join("notes").canonicalize().unwrap();
    assert!(request.agent_note.as_deref().is_some_and(|note| note.contains(notes.to_str().unwrap())), "{:?}", request.agent_note);
    point("other");
    let request = crew.card().0;
    assert!(crew.refused(Command::Decide { request, decision: Decision::Allow, scope: Scope::Crew }).contains("once"));
    crew.allow(Scope::Once);
    for file in ["other/b.md", "notes/b.md"] { assert!(asks(&mut crew, edit(file)), "{file}"); crew.deny("no"); }
    // The same folder still: it holds, by its own name too.
    point("notes");
    assert!(asks(&mut crew, edit("link/a.md")));
    crew.allow(Scope::Crew);
    assert!(!asks(&mut crew, edit("notes/c.md")));
    assert!(asks(&mut crew, edit("other/c.md")));
}

#[test]
fn guarded_files_are_asked_for_every_time() {
    let mut crew = Crew::with(crew_without_checks(Mode::Ask));
    let (project, home) = (crew.project.clone(), crew.paths.home.clone());
    assert!(asks(&mut crew, OwnedKind::Edit(vec![project.join("lib.rs")])));
    crew.allow(Scope::Crew);
    assert!(!asks(&mut crew, OwnedKind::Edit(vec![project.join("other.rs")])));
    for path in [project.join(".mcp.json"), project.join(".claude/settings.json"), project.join(".git/config"), home.join(".bashrc"),
        home.join(".ssh/config")] {
        assert!(asks(&mut crew, OwnedKind::Edit(vec![path.clone()])), "{path:?}");
        assert!(matches!(db::cards(&crew.store.conn, &crew.session).unwrap()[..], [(_, _, Card::Permission { lasting: false, .. })]), "{path:?}");
        crew.deny("no");
    }
    // A command that names such a file changes it too.
    let start = home.join(".bashrc");
    fs::write(&start, "").unwrap();
    for line in ["cp new.json .claude/settings.json".into(), format!("cp new {}", start.display())] {
        assert!(asks(&mut crew, command(&line)));
        assert!(matches!(db::cards(&crew.store.conn, &crew.session).unwrap()[..], [(_, _, Card::Permission { lasting: false, .. })]), "{line}");
        crew.deny("no");
    }
    // Nor does an allowance count that is stored for such a folder, whoever wrote it.
    let grants = &mut crew.runner.as_mut().unwrap().runtime.grants;
    let lists = grants.values_mut().flat_map(|agents| agents.values_mut()).collect::<Vec<_>>();
    assert!(!lists.is_empty());
    for list in lists { list.extend([project.join(".claude"), home.join(".ssh")].map(requests::Grant::Folder)); }
    crew.tell(Command::Pause(true));
    crew.restore();
    assert!(!asks(&mut crew, OwnedKind::Edit(vec![project.join("third.rs")])), "the stored allowances are read");
    for path in [project.join(".claude/settings.json"), home.join(".ssh/config")] {
        assert!(asks(&mut crew, OwnedKind::Edit(vec![path.clone()])), "{path:?}");
        crew.deny("no");
    }
}

#[test]
fn what_frag_does_not_know_is_asked_every_time() {
    let mut crew = Crew::with(crew_without_checks(Mode::Edits));
    let kind = OwnedKind::Tool { server: "github".into(), name: "create_issue".into() };
    assert!(asks(&mut crew, kind.clone()));
    let (request, ..) = crew.card();
    let lasting = Command::Decide { request, decision: Decision::Allow, scope: Scope::Crew };
    assert!(crew.refused(lasting).contains("once"));
    assert_eq!(crew.card().0, request);
    crew.allow(Scope::Once);
    assert!(asks(&mut crew, kind));
    crew.allow(Scope::Once);
}

#[test]
fn what_leaves_the_sandbox_is_not_judged_by_its_text() {
    let leaves = |crew: &mut Crew, line| {
        crew.agents.turn(COORDINATOR, [Step::Escalate(command(line), vec![]), done("ok")]);
        crew.say("go") == State::NeedsYou
    };
    let mut crew = Crew::with(crew_without_checks(Mode::Edits));
    assert!(!asks(&mut crew, command("ls")));
    assert!(leaves(&mut crew, "ls"));
    crew.allow(Scope::Once);
    assert!(leaves(&mut crew, "cargo run"));
    let (request, _, what) = crew.card();
    assert_eq!(what, "cargo run");
    let lasting = Command::Decide { request, decision: Decision::Allow, scope: Scope::Crew };
    assert!(crew.refused(lasting).contains("once"));
    crew.allow(Scope::Once);
    // The answer for the crew was about the command in the sandbox.
    assert!(asks(&mut crew, command("cargo install x")));
    crew.allow(Scope::Crew);
    assert!(!asks(&mut crew, command("cargo install x")));
    assert!(leaves(&mut crew, "cargo install x"));
    crew.allow(Scope::Once);
    crew.tell(Command::Mode(Mode::Plan));
    assert!(!leaves(&mut crew, "ls"));
    let last = crew.agents.world().decisions.pop();
    assert!(matches!(last, Some(agents::Decision::Deny { .. })), "{last:?}");
    crew.tell(Command::Mode(Mode::Bypass));
    assert!(!leaves(&mut crew, "cargo run"));
    let last = crew.agents.world().decisions.pop();
    assert_eq!(last, Some(agents::Decision::Allow));
}

/// The user is told once what no mode of the crew can stop.
#[test]
fn rules_that_run_unasked_are_named_once() {
    let unasked = |rules: &[&str]| Step::Event(DriverEvent::Unasked(rules.iter().map(|rule| rule.to_string()).collect()));
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [give("executor", "tag it")]);
    crew.agents.turn("executor", [unasked(&["command(git tag)"]), report("done", "Tagged."), unasked(&["command(git tag)", "mcp(notes/*)"]), done("")]);
    crew.agents.turn(COORDINATOR, [done("ok")]);
    crew.say("tag it");
    assert_eq!(crew.texts(Kind::Notice), ["Codex runs this without asking frag, whatever the mode: command(git tag)",
        "Codex runs this without asking frag, whatever the mode: mcp(notes/*)"]);
    // Also not again after a restart.
    crew.kill();
    crew.restore();
    crew.agents.turn(COORDINATOR, [give("executor", "again")]);
    crew.agents.turn("executor", [unasked(&["command(git tag)"]), report("done", "Tagged."), done("")]);
    crew.agents.turn(COORDINATOR, [done("ok")]);
    crew.say("again");
    assert_eq!(crew.texts(Kind::Notice).len(), 2, "{:?}", crew.texts(Kind::Notice));
}

#[test]
fn an_answer_counts_only_for_its_open_card() {
    let mut crew = Crew::new();
    assert!(asks(&mut crew, command("cargo install x")));
    let (request, ..) = crew.card();
    let decide = |request| Command::Decide { request, decision: Decision::Allow, scope: Scope::Once };
    assert!(crew.refused(decide(request + 100)).contains("no open question"));
    crew.tell(Command::Stop);
    assert!(crew.cards().is_empty());
    assert!(crew.refused(decide(request)).contains("no open question"));
    assert_eq!(crew.agents.world().decisions, [agents::Decision::Agent]);
}

#[test]
fn plan_withdraws_an_open_write_card() {
    let mut crew = Crew::with(crew_without_checks(Mode::Ask));
    let path = crew.project.join("lib.rs");
    let edit = OwnedKind::Edit(vec![path.clone()]);
    crew.agents.turn(COORDINATOR, [Step::Ask(edit, vec![crew.writes(&path, "changed")]), done("ok")]);
    assert_eq!(crew.say("edit it"), State::NeedsYou);
    let (request, ..) = crew.card();
    crew.tell(Command::Mode(Mode::Plan));
    assert!(crew.cards().is_empty());
    assert!(crew.texts(Kind::Settled).iter().any(|text| text.contains("withdrawn") && text.contains("plan mode")));
    assert!(crew.refused(Command::Decide { request, decision: Decision::Allow, scope: Scope::Once }).contains("no open question"));
    assert!(matches!(crew.agents.world().decisions.last(), Some(agents::Decision::Deny { .. })));
    assert_eq!(fs::read_to_string(path).unwrap(), "fn one() {}\n");
}

#[test]
fn approval_rechecks_current_policy() {
    let mut crew = Crew::with(crew_without_checks(Mode::Ask));
    assert!(asks(&mut crew, command("cargo test")));
    // Leave the old card open to exercise the answer's own check.
    crew.runner.as_mut().unwrap().def.mode = Mode::Plan;
    crew.allow(Scope::Once);
    assert!(matches!(crew.agents.world().decisions.last(), Some(agents::Decision::Deny { reason }) if reason.contains("plan mode")));
    assert!(crew.cards().is_empty());
}

/// The reason of the last refusal an agent got.
fn refusal(crew: &Crew) -> String {
    match crew.agents.world().decisions.last() { Some(agents::Decision::Deny { reason }) => reason.clone(), other => panic!("no refusal: {other:?}") }
}

/// A crew without checks in which the Coordinator has this agent and access.
fn led_by(agent: AgentKind, mode: Mode, access: Access) -> Crew {
    let mut crew = Crew::with({ let mut def = crew_without_checks(mode); def.roles.get_mut(COORDINATOR).unwrap().agent = agent; def });
    crew.runner.as_mut().unwrap().def.roles.get_mut(COORDINATOR).unwrap().access = access;
    crew
}

/// In `auto` frag has no list and no judge: Claude's own check decides, and what Codex or Agy asks is for the user.
#[test]
fn in_auto_the_agent_decides() {
    for agent in AgentKind::ALL {
        for access in [Access::Write, Access::Tests] {
            let mut crew = led_by(agent, Mode::Auto, access);
            fs::write(crew.project.join(".env"), "DB_PASSWORD=x\n").unwrap();
            let home = crew.paths.home.clone();
            for kind in [command("ls"), command("cargo test"), command("vendor-tool ./probe.txt"), command("rm -rf build"), command("git reset --hard"), command("git push origin dev"),
                command("cat .env"), command("gh pr checkout 7"), OwnedKind::Read(crew.project.join(".env")), OwnedKind::Edit(vec![home.join("notes.md")]), OwnedKind::Edit(vec![home.join(".bashrc")]),
                OwnedKind::Edit(vec![crew.project.join("tests/one.rs")]), OwnedKind::Tool { server: "github".into(), name: "create_issue".into() }, OwnedKind::Network("example.com".into()),
                OwnedKind::Skill("own".into()), OwnedKind::Unknown] {
                let what = format!("{agent:?} {access:?} {kind:?}");
                crew.agents.world().decisions.clear();
                if agent == AgentKind::Claude {
                    assert!(!asks(&mut crew, kind), "{what}");
                    assert_eq!(crew.agents.world().decisions, [agents::Decision::Agent], "{what}");
                    continue;
                }
                assert!(asks(&mut crew, kind.clone()), "{what}");
                let request = crew.card().0;
                assert!(crew.refused(Command::Decide { request, decision: Decision::Allow, scope: Scope::Crew }).contains("only be allowed once"), "{what}");
                assert_eq!(crew.allow(Scope::Once), State::Idle, "{what}");
                assert!(asks(&mut crew, kind), "{what}");
                crew.deny("no");
                assert_eq!(crew.agents.world().decisions, [agents::Decision::Ask, agents::Decision::Allow, agents::Decision::Ask, agents::Decision::Deny { reason: "no".into() }], "{what}");
            }
            assert!(crew.texts(Kind::Refused).iter().all(|_| agent != AgentKind::Claude));
            // The crew's own tools never wait for anybody.
            for (server, name) in [("frag-crew", "crew_run"), ("frag", "memory_write"), ("", "TodoWrite")] {
                crew.agents.world().decisions.clear();
                assert!(!asks(&mut crew, OwnedKind::Tool { server: server.into(), name: name.into() }), "{agent:?} {name}");
                assert_eq!(crew.agents.world().decisions, [agents::Decision::Allow], "{agent:?} {name}");
            }
        }
    }
}

/// What Claude's own check gives back is for the user, also outside the sandbox of Codex.
#[test]
fn what_the_check_of_the_agent_gives_back_is_a_card() {
    let mut crew = led_by(AgentKind::Claude, Mode::Auto, Access::Write);
    crew.agents.world().agent_card = true;
    assert!(asks(&mut crew, command("git push origin dev")));
    assert_eq!(crew.allow(Scope::Once), State::Idle);
    assert_eq!(crew.agents.world().decisions, [agents::Decision::Agent, agents::Decision::Allow]);
    for agent in [AgentKind::Codex, AgentKind::Agy] {
        let mut crew = led_by(agent, Mode::Auto, Access::Write);
        crew.agents.turn(COORDINATOR, [Step::Escalate(command("ss -ltn"), vec![]), done("ok")]);
        assert_eq!(crew.say("go"), State::NeedsYou, "{agent:?}");
        crew.allow(Scope::Once);
        assert_eq!(crew.agents.world().decisions, [agents::Decision::Ask, agents::Decision::Allow], "{agent:?}");
    }
}

/// The user runs such a command, never the crew.
#[test]
fn a_command_as_root_is_refused_in_every_mode_but_bypass() {
    for agent in AgentKind::ALL {
        for mode in Mode::ALL {
            for access in [Access::Read, Access::Tests, Access::Write] {
                let mut crew = led_by(agent, mode, access);
                crew.agents.turn(COORDINATOR, [Step::Ask(command("cd /tmp && sudo pacman -Syu"), vec![]), done("ok")]);
                if agent == AgentKind::Agy { crew.agents.turn(COORDINATOR, [done("ok")]); }
                assert_eq!(crew.say("go"), State::Idle, "{agent:?} {mode:?} {access:?}");
                let last = crew.agents.world().decisions.last().cloned();
                let refused = matches!(&last, Some(agents::Decision::Deny { reason }) if reason.contains("write the exact command"));
                assert_eq!(refused, mode != Mode::Bypass, "{agent:?} {mode:?} {access:?} {last:?}");
            }
        }
    }
    // Agy's request to leave its sandbox can be known only by its note, and a card would ask for it.
    let ask = |kind: OwnedKind, note: &str| Step::Event(DriverEvent::Request { id: "x".into(), request: crate::crew::policy::OwnedRequest { kind, cwd: "/".into(), agent_note: Some(note.into()) }, escalated: false });
    for (agent, mode, note, asked) in [(AgentKind::Agy, Mode::Ask, "Agy requests bypassing its sandbox: sudo ls", false), (AgentKind::Agy, Mode::Edits, "Agy requests bypassing its sandbox: echo sudo", true),
        (AgentKind::Claude, Mode::Auto, "Claude tool Monitor", false), (AgentKind::Claude, Mode::Auto, "Subagent one: Claude tool CronCreate", false), (AgentKind::Claude, Mode::Ask, "Claude tool Monitor", true)] {
        let mut crew = led_by(agent, mode, Access::Write);
        crew.agents.turn(COORDINATOR, [ask(OwnedKind::Unknown, note), Step::Wait]);
        crew.say("go");
        assert_eq!((crew.texts(Kind::Card).len(), crew.texts(Kind::Refused).len()), (usize::from(asked), usize::from(!asked)), "{mode:?} {note}");
    }
}

/// The Tester edits only tests. What a command of it changes besides is told, to the user at once.
#[test]
fn a_role_for_tests_that_changes_other_files_is_reported() {
    for agent in AgentKind::ALL {
        let mut crew = led_by(agent, Mode::Auto, Access::Tests);
        let other = OwnedKind::Edit(vec![crew.project.join("lib.rs")]);
        crew.agents.turn(COORDINATOR, [Step::Ask(other, vec![]), done("ok")]);
        if agent == AgentKind::Agy { crew.agents.turn(COORDINATOR, [done("ok")]); }
        assert_eq!(crew.say("go"), State::Idle, "{agent:?}");
        assert!(refusal(&crew).contains("only test files"), "{agent:?}");

        let mut def = crew_without_checks(Mode::Auto);
        let mut tester = CrewDef::built_in().roles.remove("tester").unwrap();
        tester.agent = agent;
        def.roles.insert("tester".into(), tester);
        let mut crew = Crew::with(def);
        fs::create_dir_all(crew.project.join("tests")).unwrap();
        crew.agents.turn(COORDINATOR, [give("tester", "test it")]);
        crew.agents.turn("tester", [crew.writes("lib.rs", "fn two() {}\n"), crew.writes("tests/one.rs", "fn one() {}\n"), report("done", "Passed."), done("")]);
        crew.agents.turn(COORDINATOR, [done("ok")]);
        crew.say("go");
        let text = format!("Tester ({}) may only change tests, but changed lib.rs.", agent.name());
        assert_eq!(crew.texts(Kind::Notice).iter().filter(|notice| **notice == text).count(), 1, "{:?}", crew.texts(Kind::Notice));
        assert!(crew.agents.sent(COORDINATOR)[1].contains("may only change tests, but changed"), "{agent:?}");
    }
}

/// Such a role stays as strict as it was: nobody is asked, and only what shows something nobody has to hide goes on.
#[test]
fn a_role_that_only_reads_changes_nothing() {
    for agent in AgentKind::ALL {
        let mut crew = led_by(agent, Mode::Auto, Access::Read);
        for (line, allowed) in [("git log --oneline -3 | cat", true), ("ls -la ~", true), ("touch a", false), ("git push", false), ("cat ~/.ssh/id", false), ("vendor-tool", false), ("cargo test", false)] {
            crew.agents.world().decisions.clear();
            crew.agents.turn(COORDINATOR, [Step::Ask(command(line), vec![]), done("ok")]);
            if agent == AgentKind::Agy && !allowed { crew.agents.turn(COORDINATOR, [done("ok")]); }
            assert_eq!(crew.say("go"), State::Idle, "{agent:?} {line}");
            assert_eq!(crew.agents.world().decisions == [agents::Decision::Allow], allowed, "{agent:?} {line}");
        }
    }
}

#[test]
fn unknown_request_is_a_one_time_card_in_every_mode_but_auto() {
    // Check Bypass before any mode in which policy would already ask.
    for mode in [Mode::Bypass, Mode::Plan, Mode::Ask, Mode::Edits] {
        let mut crew = Crew::with(crew_without_checks(mode));
        assert!(asks(&mut crew, OwnedKind::Unknown), "{mode:?}");
        let (request, ..) = crew.card();
        assert!(crew.refused(Command::Decide { request, decision: Decision::Allow, scope: Scope::Crew }).contains("once"));
        crew.allow(Scope::Once);
        assert!(asks(&mut crew, OwnedKind::Unknown), "{mode:?}");
        crew.deny("unrecognized");
    }
}

/// A worktree that the crew made for its work is its own.
#[test]
fn codex_may_write_to_the_worktrees_of_the_crew() {
    let start = |id: &str, text: &str| Step::Event(DriverEvent::ToolStart { id: id.into(), name: "Bash".into(), summary: text.into(), agent: None });
    let end = |id: &str| Step::Event(DriverEvent::ToolEnd { id: id.into(), ok: true, summary: String::new() });
    for agent in [AgentKind::Claude, AgentKind::Codex, AgentKind::Agy] {
        let mut def = crew_without_checks(Mode::Auto);
        def.roles.get_mut(COORDINATOR).unwrap().agent = agent;
        let mut crew = Crew::with(def);
        let (work, project) = (crew.paths.home.join("Work"), crew.project.clone());
        fs::create_dir_all(work.join("mine")).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(60));
        let tree = work.join("review/wt");
        let (make, at) = (tree.clone(), project.clone());
        crew.agents.turn(COORDINATOR, [start("a", "git worktree add ~/Work/review/wt"), Step::Do(Box::new(move || {
            fs::create_dir_all(make.parent().unwrap()).unwrap();
            assert!(Program::new("git").args(["worktree", "add", "-q", "--detach"]).arg(&make).current_dir(&at).status().unwrap().success());
        })), end("a"), done("ok")]);
        crew.say("go");
        // Changed since, also by somebody else.
        std::thread::sleep(std::time::Duration::from_millis(60));
        fs::write(tree.join("lib.rs"), "fn two() {}\n").unwrap();
        crew.agents.turn(COORDINATOR, [done("ok")]);
        crew.say("go");

        // Codex may write to its worktrees without leaving the sandbox, and only in `auto`.
        let last = |crew: &Crew| crew.agents.world().sent.last().unwrap().1.writable.clone();
        assert_eq!(last(&crew), if agent == AgentKind::Codex { vec![tree.clone()] } else { vec![] }, "{agent:?}");
        crew.tell(Command::Mode(Mode::Ask));
        crew.agents.turn(COORDINATOR, [done("ok")]);
        crew.say("go");
        assert!(last(&crew).is_empty(), "{agent:?}");
    }
}

/// A command that waits for the user comes with plain words about it, in every mode. They decide nothing, and no secret goes to the model.
#[test]
fn a_card_says_what_its_command_does() {
    let summary = |crew: &Crew| match crew.cards().pop().unwrap().2 { db::Card::Permission { summary, .. } => summary, other => panic!("{other:?}") };
    for mode in [Mode::Auto, Mode::Ask] {
        let mut crew = Crew::with(crew_without_checks(mode));
        let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = asked.clone();
        crew.runner.as_mut().unwrap().explain = Arc::new(move |prompt, _| { seen.lock().unwrap().push(prompt.to_owned()); Ok("Pushes dev\nto the server.".into()) });
        crew.agents.world().agent_card = true;
        assert!(asks(&mut crew, command("git push origin dev # sk-ant-api03-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA")), "{mode:?}");
        for _ in 0..3 { crew.runner.as_mut().unwrap().step().unwrap(); }
        assert_eq!(summary(&crew).as_deref(), Some("Pushes dev to the server."), "{mode:?}");
        let asked = asked.lock().unwrap();
        assert!(asked.len() == 1 && asked[0].contains("git push origin dev") && !asked[0].contains("AAAAAAAA"), "{mode:?}: {asked:?}");
        crew.deny("no");
    }
    // Without the model the card asks all the same.
    let mut crew = Crew::with(crew_without_checks(Mode::Ask));
    assert!(asks(&mut crew, command("git push origin dev")));
    assert_eq!(summary(&crew), None);
}

/// Claude can take a yes before it asks for it. If the call is another one by then, the user said yes to nothing.
#[test]
fn a_yes_for_the_crew_counts_once_the_agent_has_it() {
    for gets in [true, false] {
        let mut crew = Crew::with(crew_without_checks(Mode::Edits));
        crew.agents.world().later = Some(gets);
        crew.agents.turn(COORDINATOR, [Step::Ask(command("cargo install x"), vec![Step::Wait]), done("ok")]);
        assert_eq!(crew.say("go"), State::NeedsYou);
        let request = crew.card().0;
        let sent = db::send(&crew.store.conn, &crew.session, &Command::Decide { request, decision: Decision::Allow, scope: Scope::Crew }).unwrap();
        let runner = crew.runner.as_mut().unwrap();
        for _ in 0..20 { runner.step().unwrap(); }
        assert_eq!(runner.runtime.grants.is_empty(), !gets);
        assert!(runner.live(COORDINATOR).turn.as_ref().unwrap().requests.is_empty());
        assert_eq!(runner.live(COORDINATOR).commands.len(), usize::from(gets));
        let fate = db::fate(&crew.store.conn, sent).unwrap();
        assert!(if gets { matches!(fate, db::Fate::Applied) } else { matches!(fate, db::Fate::Refused(_)) }, "{gets}");
        assert!(crew.cards().is_empty());
        assert_eq!(crew.texts(Kind::Settled).last().unwrap(), if gets { "allowed until the crew ends" } else { "withdrawn" });
    }
}

/// A stricter mode takes back a yes that is still on its way. One that the agent has got counts, and the log says so.
#[test]
fn a_new_mode_takes_back_only_a_yes_that_the_agent_has_not_got() {
    for gets in [true, false] {
        let mut crew = Crew::with(crew_without_checks(Mode::Edits));
        (crew.agents.world().later, crew.agents.world().untaken) = (Some(true), !gets);
        crew.agents.turn(COORDINATOR, [Step::Ask(command("cargo install x"), vec![Step::Wait])]);
        assert_eq!(crew.say("go"), State::NeedsYou);
        let request = crew.card().0;
        let [sent, mode] = [Command::Decide { request, decision: Decision::Allow, scope: Scope::Crew }, Command::Mode(Mode::Plan)]
            .map(|command| db::send(&crew.store.conn, &crew.session, &command).unwrap());
        assert_eq!(crew.run(), State::Works);
        assert!(matches!(db::fate(&crew.store.conn, mode).unwrap(), Fate::Applied));
        assert!(crew.cards().is_empty());
        let (settled, fate) = (crew.texts(Kind::Settled), db::fate(&crew.store.conn, sent).unwrap());
        assert_eq!(settled.len(), 1, "{settled:?}");
        assert!(if gets { settled[0] == "allowed once" } else { settled[0].starts_with("withdrawn: ") }, "{settled:?}");
        assert!(if gets { matches!(fate, Fate::Applied) } else { matches!(fate, Fate::Refused(_)) }, "{gets}: {fate:?}");
        assert_eq!(crew.texts(Kind::Refused).len(), usize::from(!gets));
        assert!(crew.texts(Kind::Error).is_empty(), "{:?}", crew.texts(Kind::Error));
        let runner = crew.runner.as_mut().unwrap();
        assert!(runner.live(COORDINATOR).turn.as_ref().unwrap().requests.is_empty());
        assert_eq!(runner.live(COORDINATOR).commands.len(), usize::from(gets));
        assert!(runner.runtime.grants.is_empty(), "it was meant for a mode that lets through more");
    }
}

#[test]
fn failed_permission_commit_never_releases_the_action() {
    let mut crew = Crew::with(crew_without_checks(Mode::Ask));
    let path = crew.project.join("lib.rs");
    let edit = OwnedKind::Edit(vec![path.clone()]);
    crew.agents.turn(COORDINATOR, [Step::Ask(edit, vec![crew.writes(&path, "changed")]), done("ok")]);
    assert_eq!(crew.say("edit it"), State::NeedsYou);
    let (request, ..) = crew.card();
    let answer = Command::Decide { request, decision: Decision::Allow, scope: Scope::Once };
    let sent = db::send(&crew.store.conn, &crew.session, &answer).unwrap();
    let runner = crew.runner.as_mut().unwrap();
    runner.cut_after = Some(1);
    assert!(runner.step().is_err());
    assert_eq!(crew.card().0, request, "the permission was not settled");
    assert_eq!(crew.agents.world().decisions, [agents::Decision::Ask]);

    crew.restore();
    assert!(crew.cards().is_empty());
    let status: String = crew.store.conn.query_row("SELECT status FROM crew_inbox WHERE id=?1", [sent], |row| row.get(0)).unwrap();
    assert_eq!(status, "unknown_outcome");
    assert_eq!(db::fate(&crew.store.conn, sent).unwrap(), Fate::UnknownOutcome);
    crew.store.conn.execute("UPDATE crew_inbox SET status='refused',answer_json=?2 WHERE id=?1",
        rusqlite::params![sent, json!("the crew runner is gone; unknown outcome").to_string()]).unwrap();
    assert_eq!(db::fate(&crew.store.conn, sent).unwrap(), Fate::UnknownOutcome, "older runner");
    assert_eq!(fs::read_to_string(path).unwrap(), "fn one() {}\n");
    assert_eq!(crew.agents.world().decisions, [agents::Decision::Ask]);
}

#[test]
fn a_new_mode_holds_from_the_next_request() {
    let mut def = crew_without_checks(Mode::Auto);
    def.roles.get_mut("planner").unwrap().agent = AgentKind::Agy;
    let mut crew = Crew::with(def);
    crew.agents.turn(COORDINATOR, [give("planner", "plan it")]);
    crew.agents.turn("planner", [report("done", "Planned."), done("")]);
    crew.agents.turn(COORDINATOR, [done("ok")]);
    crew.say("plan it");
    crew.tell(Command::Mode(Mode::Ask));
    crew.agents.turn(COORDINATOR, [Step::Ask(command("cargo test"), vec![]), give("planner", "again")]);
    crew.agents.turn("planner", [report("done", "Planned."), done("")]);
    crew.agents.turn(COORDINATOR, [done("ok")]);
    assert_eq!(crew.say("again"), State::NeedsYou);
    crew.allow(Scope::Once);
    let world = crew.agents.world();
    // Antigravity gets its limits when it starts, the others in the running process.
    let started: Vec<_> = world.started.iter().map(|role| (role.role.as_str(), role.mode, role.resume.is_some())).collect();
    assert_eq!(started, [(COORDINATOR, Mode::Auto, false), ("planner", Mode::Auto, false), ("planner", Mode::Ask, true)]);
}

/// The new limits hold also for the rest of a turn that goes on after a refusal.
#[test]
fn a_refused_turn_goes_on_in_the_process_of_the_new_mode() {
    let mut def = crew_without_checks(Mode::Auto);
    def.roles.get_mut("executor").unwrap().agent = AgentKind::Agy;
    let mut crew = Crew::with(def);
    crew.agents.turn(COORDINATOR, [give("executor", "do it")]);
    crew.agents.turn("executor", [Step::Ask(command("cargo install x"), vec![])]);
    crew.agents.turn("executor", [report("done", "Did the rest."), done("")]);
    crew.agents.turn(COORDINATOR, [done("ok")]);
    assert_eq!(crew.say("do it"), State::NeedsYou);
    crew.tell(Command::Mode(Mode::Ask));
    assert_eq!(crew.deny("not that"), State::Idle);
    assert_eq!((crew.jobs(), crew.job(1).report.unwrap().did.as_str()), (1, "Did the rest."), "its tools work there");
    let started: Vec<_> = crew.agents.world().started.iter().filter(|role| role.role == "executor").map(|role| (role.mode, role.resume.is_some())).collect();
    assert_eq!(started, [(Mode::Auto, false), (Mode::Ask, true)]);
}

/// Claude can fetch a yes while it takes a mode, so that is taken back first. Codex can go on once nothing waits, so it gets the mode first.
#[test]
fn a_yes_is_taken_back_before_the_mode_but_for_codex() {
    for (agent, decided) in [(AgentKind::Claude, 2), (AgentKind::Codex, 1)] {
        let mut def = crew_without_checks(Mode::Edits);
        def.roles.get_mut(COORDINATOR).unwrap().agent = agent;
        let mut crew = Crew::with(def);
        (crew.agents.world().later, crew.agents.world().untaken) = (Some(true), true);
        crew.agents.turn(COORDINATOR, [Step::Ask(command("cargo install x"), vec![Step::Wait])]);
        assert_eq!(crew.say("go"), State::NeedsYou);
        let before = crew.agents.world().decisions.len();
        let request = crew.card().0;
        for command in [Command::Decide { request, decision: Decision::Allow, scope: Scope::Once }, Command::Mode(Mode::Plan)] {
            db::send(&crew.store.conn, &crew.session, &command).unwrap();
        }
        crew.run();
        let world = crew.agents.world();
        assert!(matches!(world.decisions.last(), Some(agents::Decision::Deny { .. })));
        assert_eq!(world.modes, [(COORDINATOR.to_owned(), before + decided)], "{agent:?}");
    }
}

/// The question of a process that ends with its mode is taken back without an error.
#[test]
fn a_question_ends_quietly_with_the_process_that_keeps_its_mode() {
    let mut def = crew_without_checks(Mode::Auto);
    def.roles.get_mut("executor").unwrap().agent = AgentKind::Agy;
    let mut crew = Crew::with(def);
    crew.agents.world().keeps_mode = true;
    crew.agents.turn(COORDINATOR, [give("executor", "do it")]);
    crew.agents.turn("executor", [Step::Ask(command("cargo install x"), vec![Step::Wait])]);
    crew.agents.turn("executor", [report("done", "Planned it."), done("")]);
    crew.agents.turn(COORDINATOR, [done("ok")]);
    assert_eq!(crew.say("do it"), State::NeedsYou);
    assert_eq!(crew.tell(Command::Mode(Mode::Plan)), State::Idle);
    assert!(crew.texts(Kind::Error).is_empty(), "{:?}", crew.texts(Kind::Error));
}

/// In its own auto Antigravity asks about little, so a turn that does not leave it ends at once, and its work goes on in the new mode.
#[test]
fn a_turn_that_keeps_more_freedom_than_the_mode_ends_and_goes_on() {
    let mut def = crew_without_checks(Mode::Auto);
    def.roles.get_mut("executor").unwrap().agent = AgentKind::Agy;
    let mut crew = Crew::with(def);
    crew.agents.world().keeps_mode = true;
    crew.agents.turn(COORDINATOR, [give("executor", "do it")]);
    crew.agents.turn("executor", [Step::Wait]);
    crew.agents.turn("executor", [report("done", "Did it."), done("")]);
    crew.agents.turn(COORDINATOR, [done("ok")]);
    assert_eq!(crew.say("do it"), State::Works);
    assert_eq!(crew.tell(Command::Mode(Mode::Ask)), State::Idle);
    assert_eq!((crew.jobs(), crew.job(1).state), (1, JobState::Done));
    assert!(crew.agents.sent("executor")[1].contains("do it"));
    let started: Vec<_> = crew.agents.world().started.iter().filter(|role| role.role == "executor").map(|role| (role.mode, role.resume.is_some())).collect();
    assert_eq!(started, [(Mode::Auto, false), (Mode::Ask, true)]);
    let notices = crew.texts(Kind::Notice);
    assert!(notices.iter().any(|text| text.contains("executor") && text.contains("goes on")) && !notices.iter().any(|text| text.contains("keeps the old limits")), "{notices:?}");
}

/// A refusal ends Antigravity's turn; its reason reaches the agent with a further one.
#[test]
fn antigravity_goes_on_after_a_refusal() {
    let mut def = crew_without_checks(Mode::Auto);
    def.roles.get_mut("planner").unwrap().agent = AgentKind::Agy;
    let mut crew = Crew::with(def);
    crew.agents.turn(COORDINATOR, [give("planner", "plan it")]);
    crew.agents.turn("planner", [Step::Ask(command("touch x"), vec![])]);
    crew.agents.turn("planner", [report("done", "Planned."), done("")]);
    crew.agents.turn(COORDINATOR, [done("ok")]);
    assert_eq!(crew.say("plan it"), State::Idle);
    assert_eq!((crew.jobs(), crew.job(1).state), (1, JobState::Done));
    // One that never gives up does not go on for ever.
    crew.agents.turn(COORDINATOR, [give("planner", "again")]);
    for _ in 0..9 { crew.agents.turn("planner", [Step::Ask(command("touch x"), vec![])]); }
    crew.agents.turn(COORDINATOR, [done("ok")]);
    assert_eq!(crew.say("again"), State::Idle);
    assert_eq!(crew.job(2).state, JobState::Partial);
}

/// After a refusal the turn goes on, but not one that broke off, has no quota or has a crew call on its way.
#[test]
fn only_a_whole_turn_goes_on_after_a_refusal() {
    let ends = |cut| Step::Event(DriverEvent::TurnDone { text: "Refused.".into(), refused: true, cut });
    let call = || Step::Event(DriverEvent::ToolStart { id: "1".into(), name: "mcp__frag-crew__crew_report".into(), summary: String::new(), agent: None });
    for (what, steps, sent, state) in [
        ("a refusal alone", vec![ends(false)], 2, State::Idle),
        ("an error", vec![ends(true)], 1, State::Idle),
        ("a used up quota", vec![Step::Event(DriverEvent::RateLimited { resets_at: None }), ends(false)], 1, State::NeedsYou),
        ("a crew call without an end", vec![call(), ends(false)], 1, State::Idle),
    ] {
        let mut crew = Crew::with(crew_without_checks(Mode::Auto));
        crew.agents.turn(COORDINATOR, [give("executor", "publish it")]);
        crew.agents.turn("executor", steps);
        // Only a turn that has a script counts as sent.
        crew.agents.turn("executor", [report("blocked", "Nothing."), done("")]);
        crew.agents.turn(COORDINATOR, [done("Not published.")]);
        assert_eq!(crew.say("publish it"), state, "{what}");
        assert_eq!(crew.agents.sent("executor").len(), sent, "{what}");
    }
}

#[test]
fn review_26b_stop_withdraws_permission_before_a_queued_answer() {
    let line = || command("cargo install x");
    let mut crew = Crew::with(crew_without_checks(Mode::Edits));
    assert!(asks(&mut crew, line()));
    let (request, ..) = crew.card();
    db::send(&crew.store.conn, &crew.session, &Command::Stop).unwrap();
    let answer = Command::Decide { request, decision: Decision::Allow, scope: Scope::Crew };
    let id = db::send(&crew.store.conn, &crew.session, &answer).unwrap();
    crew.run();
    assert!(matches!(db::fate(&crew.store.conn, id).unwrap(), Fate::Refused(why) if why.contains("no open question")));
    assert!(asks(&mut crew, line()), "the stopped request left a grant");
}

#[test]
fn review_26b_uncommitted_permission_outcome_stays_unknown() {
    let line = || command("cargo install x");
    let mut crew = Crew::with(crew_without_checks(Mode::Edits));
    assert!(asks(&mut crew, line()));
    crew.deny("wait");
    assert!(asks(&mut crew, line()));
    let (request, ..) = crew.card();
    let answer = Command::Decide { request, decision: Decision::Allow, scope: Scope::Crew };
    let id = db::send(&crew.store.conn, &crew.session, &answer).unwrap();
    let runner = crew.runner.as_mut().unwrap();
    runner.cut_after = Some(2);
    assert!(runner.step().is_err());
    assert_eq!(crew.agents.world().decisions.last(), Some(&agents::Decision::Allow));
    crew.restore();
    assert!(crew.texts(Kind::Settled).iter().any(|text| text.contains("unknown")));
    assert_eq!(db::fate(&crew.store.conn, id).unwrap(), Fate::UnknownOutcome);
    assert!(!db::open_items(&crew.store.conn, &crew.session).unwrap().is_empty());
}

#[test]
fn review_26b_agent_card_only_attributes_paths_after_confirmation() {
    let mut crew = Crew::new();
    crew.agents.world().agent_card = true;
    let line = "vendor-tool ./probe.txt";
    crew.agents.turn(COORDINATOR, [Step::Ask(command(line), vec![Step::Wait])]);
    assert_eq!(crew.say("try it"), State::NeedsYou);
    let live = &crew.runner.as_ref().unwrap().roles[COORDINATOR];
    assert!(live.commands.is_empty());
    assert!(live.turn.as_ref().unwrap().named.is_empty());
    crew.allow(Scope::Once);
    assert_eq!(crew.runner.as_ref().unwrap().roles[COORDINATOR].commands.len(), 1);
}

#[test]
fn review_26b_duplicate_request_withdraws_the_displaced_card() {
    let mut crew = Crew::new();
    assert!(asks(&mut crew, command("cargo install x")));
    let original = crew.card().0;
    let request = crate::crew::policy::OwnedRequest { kind: command("cargo install x"), cwd: crew.project.clone(), agent_note: None };
    let runner = crew.runner.as_mut().unwrap();
    runner.atomic(|this| this.request(COORDINATOR, "request 1".into(), request, false)).unwrap();
    assert_eq!(crew.cards().len(), 1);
    assert_ne!(crew.card().0, original);
}

#[test]
fn review_26b_a_request_without_a_turn_cannot_open_a_card() {
    let mut crew = Crew::new();
    let request = crate::crew::policy::OwnedRequest { kind: command("cargo install x"), cwd: crew.project.clone(), agent_note: None };
    crew.runner.as_mut().unwrap().atomic(|this| this.request(COORDINATOR, "orphan".into(), request, false)).unwrap();
    assert!(crew.cards().is_empty());
}

/// The earlier refusal of an action that was asked for again, unless it is solved.
fn still_refused(crew: &Crew) -> bool { crew.open_items().iter().any(|item| item.contains("cargo install x")) }

/// The agent takes its request back, and frag has not looked at that yet when the user answers.
#[test]
fn review_26b_an_answer_to_a_request_that_is_gone_changes_nothing() {
    let line = || command("cargo install x");
    for decision in [Decision::Allow, Decision::Deny { reason: "never".into() }] {
        let mut crew = Crew::with(crew_without_checks(Mode::Edits));
        assert!(asks(&mut crew, line()));
        crew.deny("wait");
        assert!(asks(&mut crew, line()));
        let (request, ..) = crew.card();
        crew.runner.as_mut().unwrap().live(COORDINATOR).process.as_mut().unwrap().driver.interrupt().unwrap();
        let scope = if decision == Decision::Allow { Scope::Crew } else { Scope::Once };
        assert!(crew.refused(Command::Decide { request, decision, scope }).contains("no open question"));
        assert!(still_refused(&crew) && !crew.open_items().iter().any(|item| item.contains("never")), "{:?}", crew.open_items());
        assert_eq!(crew.texts(Kind::Settled).last().unwrap(), "withdrawn");
        assert!(crew.texts(Kind::Error).is_empty(), "the agent was not asked: {:?}", crew.texts(Kind::Error));
        assert!(asks(&mut crew, line()), "the answer left a grant");
    }
}

/// It can also be taken back while frag keeps the files. The agent is then not asked: that would break its turn.
#[test]
fn review_26b_an_agent_that_took_its_request_back_gets_no_answer() {
    let mut crew = Crew::new();
    assert!(asks(&mut crew, command("cargo install x")));
    let runner = crew.runner.as_mut().unwrap();
    let id = runner.live(COORDINATOR).turn.as_ref().unwrap().requests.keys().next().unwrap().clone();
    runner.live(COORDINATOR).events.push_back(DriverEvent::PermissionCancelled { id: id.clone() });
    assert!(runner.decide(COORDINATOR, &id, agents::Decision::Allow).is_err());
    assert_eq!(crew.agents.world().decisions, [agents::Decision::Agent]);
}

/// Agy takes back what it asked beside something that was refused.
#[test]
fn what_an_agent_took_back_itself_is_no_error() {
    let mut crew = Crew::with(crew_without_checks(Mode::Edits));
    assert!(asks(&mut crew, command("cargo install x")));
    let runner = crew.runner.as_mut().unwrap();
    let id = runner.live(COORDINATOR).turn.as_ref().unwrap().requests.keys().next().unwrap().clone();
    runner.live(COORDINATOR).events.push_back(DriverEvent::PermissionCancelled { id });
    runner.def.mode = Mode::Plan;
    runner.atomic(|runner| runner.withdraw_forbidden_permissions()).unwrap();
    assert!(crew.texts(Kind::Error).is_empty(), "{:?}", crew.texts(Kind::Error));
    assert_eq!(crew.texts(Kind::Refused), ["cargo install x"]);
}

/// Agy lists each command as a task too, also one that it was not allowed to run.
#[test]
fn a_refused_command_is_not_open_as_a_task_as_well() {
    let line = "node tests/one.js";
    let run = |ends: Vec<Step>| {
        let mut crew = Crew::with(crew_without_checks(Mode::Auto));
        crew.agents.turn(COORDINATOR, [give("planner", "look")]);
        let begins = starts(&crew, "planner", vec![task("b1", line)]);
        crew.agents.turn("planner", begins.into_iter().chain(ends).chain([finished("b1", line, Some(false), None, ""), report("done", "Looked."), done("")]));
        crew.agents.turn(COORDINATOR, [done("ok")]);
        crew.say("look");
        (crew.texts(Kind::Refused), crew.open_items())
    };
    assert_eq!(run(vec![Step::Ask(command(line), vec![])]), (vec![line.to_owned()], vec![]));
    assert_eq!(run(vec![]), (vec![], vec![format!("planner: not done: background task '{line}' failed")]));
}

/// The request ends without a word, so only the agent's process knows it.
#[test]
fn review_26b_an_answer_that_the_agent_does_not_take_is_none() {
    for decision in [Decision::Allow, Decision::Deny { reason: "never".into() }] {
        let mut crew = Crew::with(crew_without_checks(Mode::Edits));
        assert!(asks(&mut crew, command("cargo install x")));
        crew.deny("wait");
        assert!(asks(&mut crew, command("cargo install x")));
        let (request, ..) = crew.card();
        let turn = crew.runner.as_mut().unwrap().live(COORDINATOR).turn.as_mut().unwrap();
        let (_, open) = turn.requests.pop_first().unwrap();
        turn.requests.insert("another".into(), open);
        let scope = if decision == Decision::Allow { Scope::Crew } else { Scope::Once };
        assert!(crew.refused(Command::Decide { request, decision, scope }).contains("no answer was possible"));
        assert!(crew.cards().is_empty());
        assert!(crew.runner.as_ref().unwrap().runtime.grants.is_empty());
        assert!(still_refused(&crew) && !crew.open_items().iter().any(|item| item.contains("never")), "{:?}", crew.open_items());
        assert_eq!(crew.texts(Kind::Settled).last().unwrap(), "withdrawn");
    }
}

#[test]
fn review_26b_a_yes_the_agent_cannot_take_is_no_permission() {
    let mut crew = Crew::with(crew_without_checks(Mode::Edits));
    assert!(asks(&mut crew, command("cargo install x")));
    crew.agents.world().no_yes = true;
    let (request, ..) = crew.card();
    let answer = Command::Decide { request, decision: Decision::Allow, scope: Scope::Crew };
    assert!(crew.refused(answer).contains("cannot take a yes"));
    assert!(crew.runner.as_ref().unwrap().runtime.grants.is_empty());
    assert!(crew.texts(Kind::Settled).last().unwrap().starts_with("refused"));
}

/// Also without a card nothing counts as solved before the agent has its answer.
#[test]
fn review_26b_a_kill_before_the_agent_confirms_solves_no_refusal() {
    let mut crew = Crew::new();
    assert!(asks(&mut crew, command("cargo install x")));
    crew.deny("wait");
    crew.tell(Command::Mode(Mode::Bypass));
    crew.agents.turn(COORDINATOR, [Step::Ask(command("cargo install x"), vec![]), done("ok")]);
    db::send(&crew.store.conn, &crew.session, &Command::Message("again".into())).unwrap();
    let agents = crew.agents.clone();
    let allowed = || agents.world().decisions.last() == Some(&agents::Decision::Allow);
    // Dies at the first write after the agent got its answer.
    let runner = crew.runner.as_mut().unwrap();
    while !runner.live(COORDINATOR).events.iter().any(|event| matches!(event, DriverEvent::Request { .. })) {
        runner.obey().unwrap();
        if runner.live(COORDINATOR).turn.is_none() { runner.atomic(Runner::go_on).unwrap(); }
        read_ahead(&mut runner.roles);
    }
    let live = runner.live(COORDINATOR);
    let at = live.events.iter().position(|event| matches!(event, DriverEvent::Request { .. })).unwrap();
    let Some(DriverEvent::Request { id, request, escalated }) = live.events.remove(at) else { panic!("no request") };
    runner.cut_after = Some(2);
    let _ = runner.atomic(|this| this.request(COORDINATOR, id, request, escalated));
    assert!(allowed());
    crew.restore();
    assert!(still_refused(&crew), "{:?}", crew.open_items());
}

/// Its command cannot go on without its turn, so nothing is stopped and the question stays.
#[test]
fn review_26b_a_stop_that_cannot_leave_the_tasks_keeps_the_question() {
    let mut def = crew_without_checks(Mode::Auto);
    def.roles.get_mut(COORDINATOR).unwrap().agent = AgentKind::Agy;
    let mut crew = Crew::with(def);
    let task = BackgroundTask { id: "b1".into(), title: "server".into(), running: true, ok: None };
    crew.agents.world().tasks.insert(COORDINATOR.into(), vec![task]);
    crew.agents.turn(COORDINATOR, [Step::Event(DriverEvent::BackgroundChanged), Step::Ask(command("cargo install x"), vec![])]);
    assert_eq!(crew.say("go"), State::NeedsYou);
    assert!(crew.refused(Command::StopWithTasks { stop_tasks: Some(false) }).contains("server"));
    assert_eq!(crew.cards().len(), 1);
    crew.tell(Command::StopWithTasks { stop_tasks: Some(true) });
    assert!(crew.cards().is_empty());
    assert!(!crew.runner.as_ref().unwrap().in_turn());
}
