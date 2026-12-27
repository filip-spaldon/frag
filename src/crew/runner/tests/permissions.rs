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
    assert_eq!(crew.agents.world().decisions, [agents::Decision::Ask, agents::Decision::Allow]);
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

/// A file with a login is the user's to show, in each mode but bypass and for each role, and a yes counts for that one time.
#[test]
fn reading_a_login_of_the_project_is_a_question() {
    for mode in [Mode::Ask, Mode::Edits, Mode::Auto] {
        let mut crew = Crew::with(crew_without_checks(mode));
        for file in [".env", ".env.example", "a.txt"] { fs::write(crew.project.join(file), "DB_PASSWORD=x\n").unwrap(); }
        std::os::unix::fs::symlink(".env", crew.project.join("settings")).unwrap();
        for kind in [command("cat .env"), command("cat .env"), command("cat .e*"), command("cat settings"), OwnedKind::Read(crew.project.join(".env")), OwnedKind::Read(crew.project.join("settings"))] {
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
    let mut crew = Crew::new();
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
    let mut crew = Crew::new();
    assert!(!asks(&mut crew, command("cargo run")));
    // In `auto` the judge decides, here with a no and a yes.
    crew.agents.rules(false, "it stays open");
    assert!(!leaves(&mut crew, "cargo run"));
    assert!(refusal(&crew).contains("it stays open"));
    crew.agents.rules(true, "");
    assert!(!leaves(&mut crew, "cargo run"));
    assert_eq!(crew.agents.world().decisions.pop(), Some(agents::Decision::Allow));
    crew.tell(Command::Mode(Mode::Edits));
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
    assert_eq!(crew.agents.world().decisions, [agents::Decision::Ask]);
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

#[test]
fn unknown_request_is_a_one_time_card_in_every_mode_but_auto() {
    // Check Bypass before any mode in which policy would already ask.
    // In `auto` the role is told to say it in a way that frag knows.
    let mut crew = Crew::new();
    assert!(!asks(&mut crew, OwnedKind::Unknown));
    assert!(refusal(&crew).contains("plain command"));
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

/// Codex has its sandbox and Claude its own check.
#[test]
fn what_frag_cannot_judge_is_left_to_agents_with_a_check_of_their_own() {
    for agent in [AgentKind::Claude, AgentKind::Codex, AgentKind::Agy] {
        let mut def = crew_without_checks(Mode::Auto);
        def.roles.get_mut(COORDINATOR).unwrap().agent = agent;
        let mut crew = Crew::with(def);
        crew.agents.turn(COORDINATOR, [Step::Ask(command("vendor-tool ./probe.txt"), vec![done("ok")])]);
        // Nothing stands behind Antigravity, so there it is the judge of frag.
        crew.agents.rules(true, "");
        assert_eq!(crew.say("try it"), State::Idle, "{agent:?}");
        let judged = agent == AgentKind::Agy;
        assert_eq!(crew.agents.world().judged.len(), usize::from(judged), "{agent:?}");
        let expected = if judged { vec![agents::Decision::Ask, agents::Decision::Allow] } else { vec![agents::Decision::Agent] };
        assert_eq!(crew.agents.world().decisions, expected, "{agent:?}");
    }
}

/// Claude judges an edit outside the project itself. For the other two the judge of frag does.
#[test]
fn edits_outside_the_project_are_judged_in_auto() {
    for agent in [AgentKind::Claude, AgentKind::Codex, AgentKind::Agy] {
        let mut def = crew_without_checks(Mode::Auto);
        def.roles.get_mut(COORDINATOR).unwrap().agent = agent;
        let mut crew = Crew::with(def);
        let notes = crew.paths.home.join("notes");
        fs::create_dir_all(&notes).unwrap();
        fs::write(notes.join("a.md"), "old\n").unwrap();
        let edit = |files: &[&str]| OwnedKind::Edit(files.iter().map(|file| notes.join(file)).collect());
        for files in [&["a.md"][..], &["new.md"], &["a.md", "other.md"]] {
            for yes in [true, false] {
                let judged = crew.agents.world().judged.len();
                crew.agents.rules(yes, "leave it");
                assert!(!asks(&mut crew, edit(files)), "{agent:?} {files:?}");
                if agent == AgentKind::Claude {
                    assert_eq!(crew.agents.world().decisions.pop(), Some(agents::Decision::Agent), "{files:?}");
                    assert_eq!(crew.agents.world().judged.len(), judged);
                    continue;
                }
                assert_eq!(crew.agents.world().judged.len(), judged + 1, "{agent:?} {files:?}");
                if yes { assert_eq!(crew.agents.world().decisions.pop(), Some(agents::Decision::Allow), "{agent:?} {files:?}"); }
                else { assert!(refusal(&crew).contains("leave it"), "{agent:?} {files:?}"); }
            }
        }
        // What is protected asks with every agent.
        for path in ["../.bashrc", "../.ssh/config", "../.config/autostart/x.desktop", "api_token.txt"] {
            assert!(asks(&mut crew, edit(&[path])), "{agent:?} {path}");
            crew.deny("no");
        }
        for mode in [Mode::Ask, Mode::Edits] {
            crew.tell(Command::Mode(mode));
            assert!(asks(&mut crew, edit(&["a.md"])), "{agent:?} {mode:?}");
            crew.deny("no");
        }
    }
}

/// Claude judges the loading of the user's own skills in auto, as it does outside frag. What the skill does then is judged step by step.
#[test]
fn a_skill_is_left_to_the_check_of_claude_in_auto_only() {
    let skill = || OwnedKind::Skill("frontend-design for the page".into());
    let install = |crew: &Crew, folder: &str, text: &str| {
        let folder = crew.paths.home.join(folder);
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("SKILL.md"), text).unwrap();
    };
    for (agent, mode, asked) in [(AgentKind::Claude, Mode::Auto, false), (AgentKind::Claude, Mode::Edits, true), (AgentKind::Claude, Mode::Ask, true), (AgentKind::Codex, Mode::Auto, true), (AgentKind::Agy, Mode::Auto, true)] {
        let mut def = crew_without_checks(mode);
        def.roles.get_mut(COORDINATOR).unwrap().agent = agent;
        let mut crew = Crew::with(def);
        install(&crew, ".claude/plugins/cache/shop/frontend-design/1.0/skills/frontend-design", "# Design\n```sh\nls\n```\n");
        assert_eq!(asks(&mut crew, skill()), asked, "{agent:?} {mode:?}");
        if asked { crew.deny("no"); } else { assert_eq!(crew.agents.world().decisions.pop(), Some(agents::Decision::Agent)); }
    }
    let mut crew = Crew::with(crew_without_checks(Mode::Auto));
    install(&crew, ".claude/skills/own", "Read the files.");
    install(&crew, ".claude/skills/runs", "State: !`git status`");
    install(&crew, ".claude/skills/block", "```!\ngit status\n```");
    assert!(!asks(&mut crew, OwnedKind::Skill("own".into())));
    for name in ["runs", "block", "unknown", "../own", "", "other:own"] {
        assert!(asks(&mut crew, OwnedKind::Skill(name.into())), "{name}");
        crew.deny("no");
    }
    // The project has one with the same name.
    fs::create_dir_all(crew.project.join(".claude/skills/own")).unwrap();
    assert!(asks(&mut crew, OwnedKind::Skill("own".into())));
}

/// What frag cannot tell from a protected place is judged by Claude's own check in auto, or runs in the sandbox of Codex. Agy has neither.
#[test]
fn what_frag_cannot_tell_is_left_to_claude_or_the_judge() {
    for (agent, mode, asked) in [(AgentKind::Claude, Mode::Auto, false), (AgentKind::Claude, Mode::Ask, true), (AgentKind::Codex, Mode::Auto, false), (AgentKind::Agy, Mode::Auto, false)] {
        let mut def = crew_without_checks(mode);
        def.roles.get_mut(COORDINATOR).unwrap().agent = agent;
        let mut crew = Crew::with(def);
        let line = "f=$(ls -t /run/user/$(id -u)/app/log.log | head -1); tail -n 300 \"$f\"";
        crew.agents.rules(true, "");
        assert_eq!(asks(&mut crew, command(line)), asked, "{agent:?} {mode:?}");
        let last = crew.agents.world().decisions.pop();
        if asked { crew.deny("no"); } else { assert_eq!(last, Some(if agent == AgentKind::Agy { agents::Decision::Allow } else { agents::Decision::Agent })); }
        // A key is no question of doubt.
        if agent == AgentKind::Agy { assert!(crew.agents.world().judged.last().unwrap().contains("app/log.log")); }
        assert!(asks(&mut crew, command("cat ~/.ssh/id_ed25519; app")), "{agent:?} {mode:?}");
        crew.deny("no");
    }
}

/// The user waited for twelve minutes on a question about files that the crew had made a moment before.
#[test]
fn only_what_the_crew_made_is_taken_away_without_a_question() {
    let start = |id: &str, text: String| Step::Event(DriverEvent::ToolStart { id: id.into(), name: "Bash".into(), summary: text });
    let end = |id: &str| Step::Event(DriverEvent::ToolEnd { id: id.into(), ok: true, summary: String::new() });
    let pause = || std::thread::sleep(std::time::Duration::from_millis(60));
    for agent in [AgentKind::Claude, AgentKind::Codex] {
        let mut def = crew_without_checks(Mode::Auto);
        def.roles.get_mut(COORDINATOR).unwrap().agent = agent;
        let mut crew = Crew::with(def);
        let work = crew.paths.home.join("Work");
        for folder in ["review", "mine", "mixed"] { fs::create_dir_all(work.join(folder)).unwrap(); }
        fs::write(work.join("review/old.txt"), "x\n").unwrap();
        fs::write(work.join("moved.txt"), "x\n").unwrap();
        pause();
        let make = work.clone();
        let mixed = work.clone();
        crew.agents.turn(COORDINATOR, [
            start("a", "W=~/Work/review; mkdir -p $W/out; date > $W/out/a".into()),
            Step::Do(Box::new(move || { fs::create_dir_all(make.join("review/out")).unwrap(); fs::write(make.join("review/out/a"), "x\n").unwrap(); fs::create_dir_all(make.join("mine/new")).unwrap(); fs::create_dir_all(make.join("review/mixed")).unwrap(); fs::write(make.join("review/edited.txt"), "x\n").unwrap();
                // As a move from another disk leaves it: new, with the time of its last change.
                fs::write(make.join("review/copied.txt"), "x\n").unwrap();
                fs::File::options().write(true).open(make.join("review/copied.txt")).unwrap().set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(86_400)).unwrap(); })),
            Step::Do(Box::new(move || fs::rename(mixed.join("moved.txt"), mixed.join("review/mixed/moved.txt")).unwrap())),
            end("a"), done("ok"),
        ]);
        crew.say("go");
        pause();
        for file in ["later.txt", "edited.txt"] { fs::write(work.join("review").join(file), "y\n").unwrap(); }
        // The user's own, while a question about the same folder waited.
        crew.agents.turn(COORDINATOR, [start("b", "rm ~/Work/review/old.txt".into()), Step::Ask(command("rm ~/Work/review/old.txt"), vec![]), end("b"), done("ok")]);
        assert_eq!(crew.say("go"), State::NeedsYou);
        fs::write(work.join("review/waited.txt"), "x\n").unwrap();
        pause();
        crew.deny("no");
        let claude = agent == AgentKind::Claude;
        for line in ["rm -r ~/Work/review/out; git status --short", "W=~/Work/review; rm -r $W/out"] {
            crew.agents.rules(true, "");
            assert!(!asks(&mut crew, command(line)), "{agent:?} {line}");
            assert_eq!(crew.agents.world().decisions.pop(), Some(if claude { agents::Decision::Agent } else { agents::Decision::Allow }), "{agent:?} {line}");
            crew.agents.world().rulings.clear();
        }
        // There before, made by nobody of the crew, not named by the command that ran then, or with something of the user in it.
        for line in ["rm ~/Work/review/old.txt", "rm ~/Work/review/later.txt", "rm ~/Work/review/waited.txt", "rm ~/Work/review/edited.txt", "rm ~/Work/review/copied.txt", "rm -r ~/Work/mine/new", "rm -r ~/Work/review/mixed", "rm -r ~/Work/review", "rm -r ~/Work/review/out ~/Work/review/old.txt"] {
            assert!(asks(&mut crew, command(line)), "{agent:?} {line}");
            crew.deny("no");
        }
        crew.tell(Command::Mode(Mode::Ask));
        assert!(asks(&mut crew, command("rm -r ~/Work/review/out")), "{agent:?}");
        crew.deny("no");
    }
}

/// Names in code can mean anything, so the judge reads it. Once for the same code, and what it does not let through is a card.
#[test]
fn the_judge_reads_the_code_that_a_command_runs() {
    for agent in [AgentKind::Claude, AgentKind::Codex, AgentKind::Agy] {
        let mut def = crew_without_checks(Mode::Auto);
        def.roles.get_mut(COORDINATOR).unwrap().agent = agent;
        let mut crew = Crew::with(def);
        let work = crew.paths.home.join("Work/check");
        fs::create_dir_all(&work).unwrap();
        fs::write(work.join("clean.py"), "import shutil, tempfile\nd = tempfile.mkdtemp()\nshutil.rmtree(d)\n").unwrap();
        let line = "python3 ~/Work/check/clean.py";
        crew.agents.rules(true, "only its own folder");
        crew.agents.turn(COORDINATOR, [Step::Ask(command(line), vec![]), Step::Ask(command(line), vec![]), done("ok")]);
        assert_eq!(crew.say("go"), State::Idle, "{agent:?}");
        let world = |crew: &Crew| { let world = crew.agents.world(); (world.judged.len(), world.decisions.iter().filter(|decision| **decision == agents::Decision::Allow).count()) };
        assert_eq!(world(&crew), (1, 2), "{agent:?}");
        assert!(crew.agents.world().judged[0].contains("tempfile.mkdtemp()"), "{agent:?}");
        // Other code is another question, and a no of the judge is one for the user.
        fs::write(work.join("clean.py"), "import shutil\nshutil.rmtree('/srv/data')\n").unwrap();
        crew.agents.rules(false, "it deletes data");
        assert!(asks(&mut crew, command(line)), "{agent:?}");
        crew.deny("no");
        // What stands in the line itself is asked as before.
        assert!(asks(&mut crew, command("python3 ~/Work/check/clean.py; git push --force")), "{agent:?}");
        crew.deny("no");
    }
}

/// A folder that the crew made for its work is its own: edits there, and what the judge knows of it.
#[test]
fn a_work_folder_of_the_crew_is_its_own() {
    let start = |id: &str, text: &str| Step::Event(DriverEvent::ToolStart { id: id.into(), name: "Bash".into(), summary: text.into() });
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

        let edit = |path: &str| OwnedKind::Edit(vec![work.join(path)]);
        assert!(!asks(&mut crew, edit("review/wt/lib.rs")), "{agent:?}");
        assert_eq!(crew.agents.world().decisions.pop(), Some(agents::Decision::Allow), "{agent:?}");
        assert!(crew.agents.world().judged.is_empty(), "{agent:?}");
        // Not what git runs, though.
        crew.agents.rules(false, "leave it");
        asks(&mut crew, edit("review/wt/.git/hooks/pre-commit"));
        assert_ne!(crew.agents.world().decisions.last(), Some(&agents::Decision::Allow), "{agent:?}");
        if !crew.cards().is_empty() { crew.deny("no"); }
        crew.agents.world().rulings.clear();
        crew.agents.rules(false, "leave it");
        assert!(!asks(&mut crew, edit("mine/a.md")), "{agent:?}");
        assert_ne!(crew.agents.world().decisions.pop(), Some(agents::Decision::Allow), "{agent:?}");
        crew.agents.world().rulings.clear();

        // The judge hears whose folder it is where only that is the question.
        let hears = |crew: &mut Crew, line: &str| { assert!(asks(crew, command(line)), "{agent:?} {line}"); crew.deny("no"); crew.agents.world().judged.last().unwrap().contains("made_by_crew") };
        assert!(hears(&mut crew, "cd ~/Work/review/wt; git checkout -- lib.rs"), "{agent:?}");
        assert!(!hears(&mut crew, "cd ~/Work/review/wt; git checkout -- lib.rs; git push"), "{agent:?}");
        assert!(!hears(&mut crew, "cd ~/Work/mine; git checkout -- lib.rs"), "{agent:?}");
        assert!(!hears(&mut crew, "git checkout -- lib.rs"), "{agent:?}");

        // Codex may write to its worktrees without leaving the sandbox, and only in `auto`.
        let last = |crew: &Crew| crew.agents.world().sent.last().unwrap().1.writable.clone();
        assert_eq!(last(&crew), if agent == AgentKind::Codex { vec![tree.clone()] } else { vec![] }, "{agent:?}");
        crew.tell(Command::Mode(Mode::Ask));
        crew.agents.turn(COORDINATOR, [done("ok")]);
        crew.say("go");
        assert!(last(&crew).is_empty(), "{agent:?}");
    }
}

/// Others can write a pull request. Its code asks once in a turn, before anything can run it.
#[test]
fn code_of_a_pull_request_is_one_question() {
    let fetch = |n: &str| Step::Ask(command(&format!("git fetch -q origin pull/{n}/head; git merge -q FETCH_HEAD")), vec![]);
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [Step::Ask(command("for n in 22 23; do git fetch -q origin pull/$n/head && git merge -q FETCH_HEAD; done; node tests/a.js"), vec![]), fetch("22"), fetch("24"), done("ok")]);
    assert_eq!(crew.say("review them"), State::NeedsYou);
    let note = |crew: &Crew| match crew.cards().pop().unwrap().2 { db::Card::Permission { request, .. } => request.agent_note.unwrap(), other => panic!("{other:?}") };
    assert!(note(&crew).contains("(#22, #23)"), "{}", note(&crew));
    // The next one is known, the one after it is new.
    assert_eq!(crew.allow(Scope::Once), State::NeedsYou);
    assert!(note(&crew).contains("(#24)"), "{}", note(&crew));
    assert_eq!(crew.allow(Scope::Once), State::Idle);
    // Later there may be other code in it.
    crew.agents.turn(COORDINATOR, [fetch("22"), done("ok")]);
    assert_eq!(crew.say("again"), State::NeedsYou);
    crew.deny("no");
    crew.agents.turn(COORDINATOR, [Step::Ask(command("gh pr diff 22 | head; git fetch -q origin"), vec![]), done("ok")]);
    assert_eq!(crew.say("only look"), State::Idle);
}

/// The same number in another repository is the work of others.
#[test]
fn a_yes_to_a_pull_request_holds_for_its_repository() {
    let mut crew = Crew::new();
    let checkout = |repo: &str| Step::Ask(command(&format!("gh pr checkout 7 -R {repo}")), vec![]);
    crew.agents.turn(COORDINATOR, [checkout("owner/first"), checkout("owner/first"), checkout("owner/second"), done("ok")]);
    let note = |crew: &Crew| match crew.cards().pop().unwrap().2 { db::Card::Permission { request, .. } => request.agent_note.unwrap(), other => panic!("{other:?}") };
    assert_eq!(crew.say("review them"), State::NeedsYou);
    assert!(note(&crew).contains("(owner/first#7)"), "{}", note(&crew));
    assert_eq!(crew.allow(Scope::Once), State::NeedsYou);
    assert!(note(&crew).contains("(owner/second#7)"), "{}", note(&crew));
    assert_eq!(crew.allow(Scope::Once), State::Idle);
}

/// The folders of a build come back with the next one, but only Claude looks at what it deletes.
#[test]
fn deleting_a_build_folder_is_no_question() {
    for agent in [AgentKind::Claude, AgentKind::Codex, AgentKind::Agy] {
        let mut def = crew_without_checks(Mode::Auto);
        def.roles.get_mut(COORDINATOR).unwrap().agent = agent;
        let mut crew = Crew::with(def);
        fs::write(crew.project.join(".gitignore"), "/dist/\n").unwrap();
        fs::create_dir_all(crew.project.join("dist")).unwrap();
        fs::create_dir_all(crew.project.join("src")).unwrap();
        crew.agents.rules(true, "");
        assert!(!asks(&mut crew, command("rm -rf dist")), "{agent:?}");
        assert_eq!(crew.agents.world().judged.is_empty(), agent == AgentKind::Claude, "{agent:?}");
        crew.agents.world().rulings.clear();
        assert!(asks(&mut crew, command("rm -rf src")), "{agent:?}");
        crew.deny("no");
    }
}

/// Reading what is neither private nor in the project does no harm, whoever checks it.
#[test]
fn plain_reading_outside_the_project_is_quiet_in_auto_with_every_agent() {
    for agent in [AgentKind::Claude, AgentKind::Codex, AgentKind::Agy] {
        let mut def = crew_without_checks(Mode::Auto);
        def.roles.get_mut(COORDINATOR).unwrap().agent = agent;
        let mut crew = Crew::with(def);
        let home = crew.paths.home.clone();
        for folder in ["notes", ".ssh"] { fs::create_dir_all(home.join(folder)).unwrap(); }
        fs::write(home.join("notes/a.md"), "a\n").unwrap();
        for kind in [command("cat ~/notes/a.md | head -3"), command("ls ~/notes; ps aux | grep node"), OwnedKind::Read(home.join("notes/a.md")), OwnedKind::Read(home.join("notes"))] {
            assert!(!asks(&mut crew, kind.clone()), "{agent:?} {kind:?}");
            assert_eq!(crew.agents.world().decisions.pop(), Some(agents::Decision::Allow), "{agent:?} {kind:?}");
        }
        for kind in [command("cat ~/.ssh/id"), command("grep -r token ~"), OwnedKind::Read(home.join(".ssh/id")), OwnedKind::Read(home.clone())] {
            assert!(asks(&mut crew, kind.clone()), "{agent:?} {kind:?}");
            crew.deny("no");
        }
        crew.tell(Command::Mode(Mode::Edits));
        assert!(asks(&mut crew, OwnedKind::Read(home.join("notes/a.md"))), "{agent:?}");
        crew.deny("no");
    }
}

/// Only what is on the fixed list is a question for a role of Claude in auto, and a yes counts once. The other agents have no
/// check of their own for the rest.
#[test]
fn auto_asks_claude_only_about_a_fixed_list_and_every_time() {
    let setup = |agent, mode| {
        let mut def = crew_without_checks(mode);
        def.roles.get_mut(COORDINATOR).unwrap().agent = agent;
        let crew = Crew::with(def);
        for (file, text) in [(".config/app/x.conf", "a=1\n"), ("Work/run.sh", "echo done\n")] {
            let file = crew.paths.home.join(file);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, text).unwrap();
        }
        crew
    };
    let quiet = ["sed -i s/a=1/a=2/ ~/.config/app/x.conf", "W=$(ls ~/Work); echo $W | xargs -n1 echo; bash ~/Work/run.sh", "mkdir -p ~/.config/app/new && cp ~/.config/app/x.conf ~/.config/app/new/"];
    let mut crew = setup(AgentKind::Claude, Mode::Auto);
    for line in quiet {
        assert!(!asks(&mut crew, command(line)), "{line}");
        assert_eq!(crew.agents.world().decisions.pop(), Some(agents::Decision::Agent), "{line}");
    }
    for path in [".config/app/x.conf", ".config/app/y.conf"] {
        let path = crew.paths.home.join(path);
        for kind in [OwnedKind::Read(path.clone()), OwnedKind::Edit(vec![path])] { assert!(!asks(&mut crew, kind.clone()), "{kind:?}"); }
    }
    for line in ["git push", "rm -r ~/Work", "cat ~/.ssh/id", "echo x >> ~/.bashrc", "git push -f", "sudo ls"] {
        for _ in 0..2 {
            assert!(asks(&mut crew, command(line)), "{line}");
            assert!(matches!(db::cards(&crew.store.conn, &crew.session).unwrap()[..], [(_, _, Card::Permission { lasting: false, .. })]), "{line}");
            let request = crew.card().0;
            assert!(crew.refused(Command::Decide { request, decision: Decision::Allow, scope: Scope::Crew }).contains("once"), "{line}");
            crew.allow(Scope::Once);
        }
    }
    // Nor does a yes for the crew from another mode.
    let mut crew = setup(AgentKind::Claude, Mode::Edits);
    assert!(asks(&mut crew, command("git push origin main")));
    crew.allow(Scope::Crew);
    assert!(!asks(&mut crew, command("git push origin main")));
    crew.tell(Command::Mode(Mode::Auto));
    assert!(asks(&mut crew, command("git push origin main")));
    crew.allow(Scope::Once);
    for mode in [Mode::Edits, Mode::Ask] {
        let mut crew = setup(AgentKind::Claude, mode);
        for line in [quiet[0], quiet[2]] { assert!(asks(&mut crew, command(line)), "{mode:?} {line}"); crew.deny("no"); }
    }
    let mut crew = setup(AgentKind::Agy, Mode::Auto);
    for line in [quiet[0], quiet[2]] {
        crew.agents.rules(true, "");
        assert!(!asks(&mut crew, command(line)), "{line}");
        assert_eq!(crew.agents.world().decisions.pop(), Some(agents::Decision::Allow), "{line}");
    }
}

/// The user's word in the chat is enough, and only the user's own.
#[test]
fn what_the_user_asked_for_needs_no_card() {
    let push = || Step::Ask(command("git push origin dev"), vec![]);
    for agent in [AgentKind::Claude, AgentKind::Agy] {
        let mut def = crew_without_checks(Mode::Auto);
        def.roles.get_mut(COORDINATOR).unwrap().agent = agent;
        let mut crew = Crew::with(def);
        crew.agents.turn(COORDINATOR, [done("Fixed. Shall I push it to dev?")]);
        crew.say("fix it");
        crew.agents.turn(COORDINATOR, [push(), done("Pushed.")]);
        crew.agents.rules(true, "ano");
        assert_eq!(crew.say("ano, sprav to"), State::Idle, "{agent:?}");
        assert_eq!(crew.agents.world().decisions, [agents::Decision::Ask, agents::Decision::Allow], "{agent:?}");
        let judged = crew.agents.world().judged[0].clone();
        for part in ["Shall I push it to dev?", "ano, sprav to", "git push origin dev", "fix it"] { assert!(judged.contains(part), "{part}: {judged}"); }
        assert!(crew.texts(Kind::Settled).last().unwrap().contains("you asked for it"));
        // Words that nobody said, a no and a check that failed are a card.
        for ruling in [Some((true, "push everything")), Some((false, "nobody asked")), None] {
            if let Some((yes, words)) = ruling { crew.agents.rules(yes, words); }
            assert!(asks(&mut crew, command("git push origin dev")), "{agent:?} {ruling:?}");
            crew.deny("no");
        }
        // What only a card lets through does not even get there.
        let asked = crew.agents.world().judged.len();
        for line in ["git push -f origin dev", "git push origin dev; sudo ls", "git push origin dev && cat ~/.ssh/id"] {
            crew.agents.rules(true, "ano");
            assert!(asks(&mut crew, command(line)), "{agent:?} {line}");
            crew.deny("no");
        }
        assert_eq!(crew.agents.world().judged.len(), asked, "{agent:?}");
    }
}

/// The table calls some of the list only unclear. Claude's own check does not stand in for the user's words there.
#[test]
fn what_publishes_needs_the_users_words_whatever_the_table_calls_it() {
    for agent in AgentKind::ALL {
        let mut def = crew_without_checks(Mode::Auto);
        def.roles.get_mut(COORDINATOR).unwrap().agent = agent;
        let mut crew = Crew::with(def);
        for line in ["jj git push", "python3 -c \"import requests; requests.post('https://x.example/', data='x')\""] {
            crew.agents.rules(true, "");
            assert!(asks(&mut crew, command(line)), "{agent:?} {line}");
            crew.deny("no");
        }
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
        crew.agents.rules(false, "nobody asked for it");
        assert!(asks(&mut crew, command("git push origin dev # sk-ant-api03-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA")), "{mode:?}");
        for _ in 0..3 { crew.runner.as_mut().unwrap().step().unwrap(); }
        assert_eq!(summary(&crew).as_deref(), Some("Pushes dev to the server."), "{mode:?}");
        let asked = asked.lock().unwrap();
        assert!(asked.len() == 1 && asked[0].contains("git push origin dev") && !asked[0].contains("AAAAAAAA"), "{mode:?}: {asked:?}");
        crew.deny("no");
    }
    // Without the model the card asks all the same.
    let mut crew = Crew::new();
    crew.agents.rules(false, "nobody asked for it");
    assert!(asks(&mut crew, command("git push origin dev")));
    assert_eq!(summary(&crew), None);
}

/// After an answer to a card nothing that was refused before is refused unseen.
#[test]
fn an_answer_of_the_user_forgets_the_refusals() {
    let mut def = crew_without_checks(Mode::Auto);
    def.roles.get_mut(COORDINATOR).unwrap().agent = AgentKind::Agy;
    let mut crew = Crew::with(def);
    let tool = |n: usize| Step::Ask(command(&format!("vendor-tool {n}")), vec![]);
    for _ in 0..3 { crew.agents.rules(false, "it is not clear what it does"); }
    for steps in [vec![tool(1)], vec![tool(2)], vec![tool(3)], vec![tool(1), tool(1), done("ok")]] { crew.agents.turn(COORDINATOR, steps); }
    assert_eq!(crew.say("go"), State::NeedsYou);
    crew.agents.rules(true, "");
    assert_eq!(crew.allow(Scope::Once), State::Idle);
    assert_eq!(crew.agents.world().judged.len(), 4);
    assert_eq!(crew.agents.world().decisions.last(), Some(&agents::Decision::Allow));
}

/// What the user writes while the judge thinks counts too.
#[test]
fn a_ruling_from_before_a_new_message_does_not_count() {
    let mut crew = Crew::with(crew_without_checks(Mode::Auto));
    crew.agents.turn(COORDINATOR, [Step::Ask(command("git push origin dev"), vec![]), done("ok")]);
    crew.agents.rules(true, "push it");
    db::send(&crew.store.conn, &crew.session, &Command::Message("push it".into())).unwrap();
    while crew.agents.world().judged.is_empty() { crew.runner.as_mut().unwrap().step().unwrap(); }
    crew.agents.rules(false, "the user took it back");
    assert_eq!(crew.say("stop, do not push"), State::NeedsYou);
    assert!(!crew.agents.world().decisions.contains(&agents::Decision::Allow));
    assert!(crew.agents.world().judged[1].contains("do not push"));
}

/// The agent took the request back before it got the yes. Then nothing was allowed.
#[test]
fn a_ruling_that_the_agent_does_not_get_is_not_in_the_log() {
    let mut crew = Crew::with(crew_without_checks(Mode::Auto));
    crew.agents.turn(COORDINATOR, [Step::Ask(command("gh pr checkout 42"), vec![]), done("ok")]);
    crew.agents.rules(true, "take 42");
    db::send(&crew.store.conn, &crew.session, &Command::Message("take 42".into())).unwrap();
    while crew.agents.world().judged.is_empty() { crew.runner.as_mut().unwrap().step().unwrap(); }
    let runner = crew.runner.as_mut().unwrap();
    let id = runner.live(COORDINATOR).turn.as_ref().unwrap().requests.keys().next().unwrap().clone();
    runner.live(COORDINATOR).events.push_back(DriverEvent::PermissionCancelled { id });
    runner.take_rulings().unwrap();
    assert!(runner.live(COORDINATOR).turn.as_ref().unwrap().foreign.is_empty());
    assert!(!crew.agents.world().decisions.contains(&agents::Decision::Allow));
    assert!(!crew.texts(Kind::Settled).iter().any(|text| text.contains("allowed")), "{:?}", crew.texts(Kind::Settled));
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

/// A role that is refused finds another way. If it does not, the user is asked.
#[test]
fn after_three_refusals_the_user_is_asked() {
    let mut def = crew_without_checks(Mode::Auto);
    def.roles.get_mut(COORDINATOR).unwrap().agent = AgentKind::Agy;
    let mut crew = Crew::with(def);
    let tool = |n: usize| Step::Ask(command(&format!("vendor-tool {n}")), vec![]);
    // The third is the second again: it is not judged twice.
    for _ in 0..2 { crew.agents.rules(false, "it is not clear what it does"); }
    // Antigravity ends at a refusal, and frag lets it go on.
    for steps in [vec![tool(1)], vec![tool(2)], vec![tool(2)], vec![tool(4), tool(5)], vec![done("ok")]] { crew.agents.turn(COORDINATOR, steps); }
    assert_eq!(crew.say("go"), State::NeedsYou, "{:?} {:?}", crew.agents.world().decisions, crew.texts(Kind::Refused));
    assert_eq!((crew.card().2.as_str(), crew.agents.world().judged.len()), ("vendor-tool 4", 2));
    assert_eq!(crew.texts(Kind::Refused), ["vendor-tool 1", "vendor-tool 2", "vendor-tool 2"]);
    // After the user has looked the judge decides again. A check that fails is a refusal.
    assert_eq!(crew.allow(Scope::Once), State::Idle);
    assert!(refusal(&crew).contains("the check of it failed"));
    assert!(crew.cards().is_empty());
}

/// The judge's answer counts only for what was asked, in the mode it was asked in.
#[test]
fn a_ruling_after_a_change_of_the_mode_is_a_card() {
    let mut def = crew_without_checks(Mode::Auto);
    def.roles.get_mut(COORDINATOR).unwrap().agent = AgentKind::Agy;
    for (mode, state) in [(Mode::Ask, State::NeedsYou), (Mode::Plan, State::Idle)] {
        let mut crew = Crew::with(def.clone());
        crew.agents.turn(COORDINATOR, [Step::Ask(command("vendor-tool"), vec![]), done("ok")]);
        crew.agents.rules(true, "");
        let sent = db::send(&crew.store.conn, &crew.session, &Command::Message("go".into())).unwrap();
        while crew.agents.world().judged.is_empty() { crew.runner.as_mut().unwrap().step().unwrap(); }
        assert_eq!(db::fate(&crew.store.conn, sent).unwrap(), Fate::Applied);
        assert_eq!(crew.tell(Command::Mode(mode)), state, "{mode:?}");
        assert!(!crew.agents.world().decisions.contains(&agents::Decision::Allow), "{mode:?}");
    }
}

/// The Tester runs what it needs and reads all that is nobody's secret, but it changes only tests.
#[test]
fn a_role_that_tests_is_as_quiet_as_the_others() {
    let mut crew = Crew::with(crew_without_checks(Mode::Auto));
    crew.runner.as_mut().unwrap().def.roles.get_mut(COORDINATOR).unwrap().access = Access::Tests;
    for line in ["qmllint-tool a.qml", "touch a", "git status --short", "node --test && ls ~"] { assert!(!asks(&mut crew, command(line)), "{line}"); }
    assert!(!crew.agents.world().decisions.iter().any(|decision| matches!(decision, agents::Decision::Deny { .. })));
    let edit = |file: &str, crew: &Crew| OwnedKind::Edit(vec![crew.project.join(file)]);
    let (test, other) = (edit("tests/one.rs", &crew), edit("lib.rs", &crew));
    assert!(!asks(&mut crew, test));
    assert_eq!(crew.agents.world().decisions.pop(), Some(agents::Decision::Allow));
    assert!(!asks(&mut crew, other));
    assert!(refusal(&crew).contains("only test files"));
    // Nor does a role that only reads ask.
    crew.runner.as_mut().unwrap().def.roles.get_mut(COORDINATOR).unwrap().access = Access::Read;
    for (line, decision) in [("git log --oneline -3 | cat", true), ("ls -la ~", true), ("touch a", false), ("git push", false), ("cat ~/.ssh/id", false)] {
        assert!(!asks(&mut crew, command(line)), "{line}");
        assert_eq!(crew.agents.world().decisions.pop() == Some(agents::Decision::Allow), decision, "{line}");
    }
}

/// The sandbox of Codex hides processes and ports, tests cannot open one, and it lets nothing write beside the project.
#[test]
fn looking_and_tests_may_leave_the_sandbox_in_auto() {
    let mut def = crew_without_checks(Mode::Auto);
    def.roles.get_mut(COORDINATOR).unwrap().agent = AgentKind::Codex;
    let mut crew = Crew::with(def);
    let home = crew.paths.home.clone();
    let leaves = |crew: &mut Crew, kind: OwnedKind| {
        crew.agents.turn(COORDINATOR, [Step::Escalate(kind, vec![]), done("ok")]);
        crew.say("go") == State::NeedsYou
    };
    let edit = |path: PathBuf| OwnedKind::Edit(vec![path]);
    for kind in [command("ss -ltnp | grep -w 3210"), command("pgrep -af node"), command("ls ~/notes"), command("cat lib.rs | head -3"),
        command("cargo test"), command("npm test 2>&1 | tail -5"), command("npm run build")] {
        assert!(!leaves(&mut crew, kind.clone()), "{kind:?}");
        assert_eq!(crew.agents.world().decisions.pop(), Some(agents::Decision::Allow), "{kind:?}");
    }
    for kind in [command("cat ~/.ssh/config"), edit(home.join(".bashrc")), command("npm test && git push")] {
        assert!(leaves(&mut crew, kind.clone()), "{kind:?}");
        crew.deny("no");
    }
    for kind in [command("ls ~/notes > a"), command("cargo run"), command("npm run dev"), command("npm install"), edit(home.join("notes.md"))] {
        crew.agents.rules(false, "not outside the sandbox");
        assert!(!leaves(&mut crew, kind.clone()), "{kind:?}");
        assert!(refusal(&crew).contains("not outside the sandbox"), "{kind:?}");
    }
    for mode in [Mode::Ask, Mode::Edits] {
        crew.tell(Command::Mode(mode));
        for kind in [command("ss -ltn"), command("cargo test"), edit(home.join("notes.md"))] {
            assert!(leaves(&mut crew, kind.clone()), "{mode:?} {kind:?}");
            crew.deny("no");
        }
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
    let call = || Step::Event(DriverEvent::ToolStart { id: "1".into(), name: "mcp__frag-crew__crew_report".into(), summary: String::new() });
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
    assert_eq!(crew.agents.world().decisions, [agents::Decision::Ask]);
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
