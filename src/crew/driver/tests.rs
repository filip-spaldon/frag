use super::{DriverEvent, RoleStart, Rpc, process};
use crate::{crew::def::{Access, Mode, RoleDef, RunRule}, model::AgentKind};
use serde_json::json;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

#[test]
fn process_reports_partial_line_and_exit() -> anyhow::Result<()> {
    let mut command = Command::new("sh");
    command.args(["-c", "printf '{\"ok\":true}\n{\"partial\":'; exit 7"]);
    let mut child = process::JsonChild::spawn(&mut command)?;
    let end = Instant::now() + Duration::from_secs(2);
    assert!(matches!(child.read_until(end), Some(process::Item::Json(_))));
    assert!(matches!(child.read_until(end), Some(process::Item::Fault(_))));
    assert!(matches!(child.read_until(end), Some(process::Item::Exited { code: Some(7), .. })));
    assert!(child.poll().is_none());
    Ok(())
}

#[test]
fn a_message_that_begins_with_a_slash_is_no_command_of_the_agent() {
    for text in ["/stop", " /clear"] {
        let sent = super::prefaced(["", ""], text);
        assert!(!sent.trim_start().starts_with('/') && sent.ends_with(&format!("\n\n{text}")), "{sent}");
        assert!(super::prefaced(["a note", ""], text).ends_with(&format!("\n\n{text}")));
    }
    assert_eq!(super::prefaced(["", ""], "stop"), "stop");
}

fn shell(script: &str) -> Command {
    let mut command = Command::new("sh");
    command.args(["-c", script]);
    command
}

#[test]
fn blank_lines_are_no_frames() -> anyhow::Result<()> {
    let mut child = process::JsonChild::spawn(&mut shell("printf '\\n  \\r\\n{\"ok\":true}\\n'"))?;
    let item = child.read_until(Instant::now() + Duration::from_secs(2));
    assert!(matches!(item, Some(process::Item::Json(frame)) if frame["ok"] == true));
    Ok(())
}

#[test]
fn endless_blank_lines_do_not_hold_up_the_role() -> anyhow::Result<()> {
    let mut child = process::JsonChild::spawn(&mut shell("exec timeout 5 yes ''"))?;
    std::thread::sleep(Duration::from_millis(100));
    let start = Instant::now();
    child.set_deadline(Some(start));
    assert!(matches!(child.poll(), Some(process::Item::Fault(why)) if why.contains("timed out")));
    assert!(start.elapsed() < Duration::from_secs(2), "{:?}", start.elapsed());
    Ok(())
}

#[test]
fn a_large_message_reaches_a_role_that_writes_first() -> anyhow::Result<()> {
    let mut child = process::JsonChild::spawn(&mut shell(r#"
        printf '{"filler":"%s"}\n' "$(head -c 300000 /dev/zero | tr '\0' x)"
        head -c 300000 /dev/zero >&2
        printf '{"got":%s}\n' "$(head -n 1 | wc -c)"
    "#))?;
    let message = json!({"text":"y".repeat(200_000)});
    child.send(&message)?;
    let end = Instant::now() + Duration::from_secs(5);
    assert!(matches!(child.read_until(end), Some(process::Item::Json(frame)) if frame["filler"].as_str().unwrap().len() == 300_000));
    assert!(matches!(child.read_until(end), Some(process::Item::Json(frame)) if frame["got"] == message.to_string().len() + 1));
    Ok(())
}

#[test]
fn a_call_keeps_all_that_comes_before_its_reply() -> anyhow::Result<()> {
    let mut rpc = Rpc::spawn(&mut shell(r#"
        IFS= read -r call
        seq 1500 | sed 's/.*/{"method":"delta","params":&}/'
        printf '%s\n' '{"id":1,"result":{"ok":true},"error":null}'
        cat >/dev/null
    "#), false)?;
    assert_eq!(rpc.call("list", json!({}), Duration::from_secs(5))?, json!({"ok":true}));
    for number in 1..=1500 {
        assert!(matches!(rpc.poll(), Some(process::Item::Json(frame)) if frame["params"] == number));
    }
    assert!(rpc.poll().is_none());
    Ok(())
}

#[test]
fn a_call_without_a_reply_leaves_the_role_alone() -> anyhow::Result<()> {
    let mut rpc = Rpc::spawn(&mut shell(r#"
        IFS= read -r first
        IFS= read -r second
        printf '%s\n' '{"id":1,"result":{}}' '{"id":2,"result":{"ok":true}}'
        cat >/dev/null
    "#), false)?;
    assert!(rpc.call("slow", json!({}), Duration::from_millis(50)).is_err());
    assert_eq!(rpc.call("next", json!({}), Duration::from_secs(5))?, json!({"ok":true}));
    assert!(rpc.poll().is_none(), "the late reply is nobody's");
    Ok(())
}

include!("../../test_process.rs");

#[cfg(target_os = "linux")]
#[test]
fn role_group_ends_with_the_host() -> anyhow::Result<()> {
    use std::io::{BufRead, BufReader};
    const HOST: &str = "FRAG_TEST_ROLE_HOST";
    if std::env::var_os(HOST).is_some() {
        let mut role = std::thread::spawn(|| {
            let paths = crate::config::Paths::with_home(Path::new(&std::env::var_os(HOST).unwrap()));
            let mut command = shell(r#"sleep 6 & printf '{"agent":%s,"program":%s}\n' $$ $!; wait"#);
            process::supervise(&mut command, &paths, "host")?;
            process::JsonChild::spawn(&mut command)
        }).join().unwrap()?;
        // The spawning thread ended. Its host still owns a working role.
        let Some(process::Item::Json(pids)) = role.read_until(Instant::now() + Duration::from_secs(2)) else {
            anyhow::bail!("no role after thread exit");
        };
        println!("\npids {pids}");
        std::thread::sleep(Duration::from_secs(8));
        return Ok(());
    }
    let dir = tempfile::tempdir()?;
    let paths = crate::config::Paths::with_home(dir.path());
    std::fs::create_dir_all(paths.active_sessions_dir())?;
    let mut host = Command::new(std::env::current_exe()?).args(["--exact", std::thread::current().name().unwrap(), "--nocapture"])
        .env(HOST, dir.path()).stdout(std::process::Stdio::piped()).spawn()?;
    let line = BufReader::new(host.stdout.take().unwrap()).lines().map_while(Result::ok)
        .find_map(|line| line.strip_prefix("pids ").map(str::to_owned));
    host.kill()?;
    host.wait()?;
    process::wait_for_groups(&paths, "host")?;
    let pids: serde_json::Value = serde_json::from_str(&line.expect("agent started"))?;
    for name in ["agent", "program"] { assert_process_stopped(&pids[name].to_string()); }
    Ok(())
}

#[test]
fn a_role_ends_with_all_its_programs() -> anyhow::Result<()> {
    type End = fn(process::JsonChild);
    let ends: [End; 3] = [|mut child| child.shutdown().unwrap(), drop, |mut child| {
        child.fail("broken".into());
        while child.poll().is_some() {}
    }];
    for end in ends {
        // The agent ignores the end of its input, as Claude does while a task runs.
        let mut child = process::JsonChild::spawn(&mut shell(
            r#"sleep 300 & printf '{"agent":%s,"program":%s}\n' $$ $!; sleep 300"#))?;
        let Some(process::Item::Json(pids)) = child.read_until(Instant::now() + Duration::from_secs(2)) else {
            anyhow::bail!("no pids");
        };
        let lives = |name: &str| // SAFETY: signal 0 only asks whether the process is there.
            unsafe { libc::kill(pids[name].as_i64().unwrap() as i32, 0) == 0 };
        assert!(lives("agent") && lives("program"));
        end(child);
        assert!(!lives("agent"), "the agent is reaped");
        assert_process_stopped(&pids["program"].to_string());
    }
    Ok(())
}

#[test]
fn a_time_limit_does_not_drop_what_came_before_it() -> anyhow::Result<()> {
    let mut child = process::JsonChild::spawn(&mut shell("printf '{\"ok\":true}\\n'; exec sleep 30"))?;
    std::thread::sleep(Duration::from_millis(200));
    child.set_deadline(Some(Instant::now()));
    assert!(matches!(child.poll(), Some(process::Item::Json(_))));
    assert!(matches!(child.poll(), Some(process::Item::Fault(_))));
    Ok(())
}

#[test]
fn continuous_output_does_not_defeat_a_time_limit() -> anyhow::Result<()> {
    let mut child = process::JsonChild::spawn(&mut shell("exec timeout 5 yes '{\"ok\":true}'"))?;
    std::thread::sleep(Duration::from_millis(50));
    let start = Instant::now();
    child.set_deadline(Some(start));
    let mut frames = 0usize;
    let mut fault = None;
    while frames < 2000 && start.elapsed() < Duration::from_secs(2) {
        match child.poll() {
            Some(process::Item::Json(_)) => frames += 1,
            Some(process::Item::Fault(why)) => { fault = Some(why); break; }
            Some(process::Item::Exited { .. }) => break,
            None => std::thread::sleep(Duration::from_millis(5)),
        }
    }
    assert!(fault.as_deref().is_some_and(|why| why.contains("timed out")), "frames={frames}, fault={fault:?}");
    assert!(matches!(child.read_until(Instant::now() + Duration::from_secs(2)), Some(process::Item::Exited { .. })));
    assert!(start.elapsed() < Duration::from_secs(2), "{:?}", start.elapsed());
    Ok(())
}

#[test]
fn process_times_out_when_a_reply_is_due() -> anyhow::Result<()> {
    let mut command = Command::new("sh");
    command.args(["-c", "exec sleep 30"]);
    let mut child = process::JsonChild::spawn(&mut command)?;
    child.set_deadline(Some(Instant::now()));
    assert!(matches!(child.poll(), Some(process::Item::Fault(_))));
    assert!(matches!(child.poll(), Some(process::Item::Exited { .. })));
    Ok(())
}

#[test]
fn process_scrubs_shell_overrides_and_bounds_writes() -> anyhow::Result<()> {
    let mut command = Command::new("sh");
    command.args(["-c", r#"printf '{"rg":"%s","kept":"%s"}\n' "${RIPGREP_CONFIG_PATH-unset}" "${KEEP_VAR}"; exec sleep 30"#])
        .env("RIPGREP_CONFIG_PATH", "override").env("KEEP_VAR", "yes");
    let mut child = process::JsonChild::spawn(&mut command)?;
    let end = Instant::now() + Duration::from_secs(2);
    let Some(process::Item::Json(frame)) = child.read_until(end) else { anyhow::bail!("no frame") };
    assert_eq!(frame, serde_json::json!({"rg":"unset","kept":"yes"}));
    assert!(child.send(&serde_json::json!({"text":"x".repeat(1 << 20)})).is_err());
    assert!(matches!(child.poll(), Some(process::Item::Fault(_))));
    assert!(matches!(child.poll(), Some(process::Item::Exited { .. })));
    Ok(())
}

#[test]
fn process_reports_garbage_and_oversized_frames() -> anyhow::Result<()> {
    let mut command = Command::new("sh");
    command.args(["-c", "printf 'garbage\n'; head -c 4194305 /dev/zero; exec sleep 30"]);
    let mut child = process::JsonChild::spawn(&mut command)?;
    let end = Instant::now() + Duration::from_secs(3);
    assert!(matches!(child.read_until(end), Some(process::Item::Fault(detail)) if detail.contains("invalid")));
    assert!(matches!(child.read_until(end), Some(process::Item::Fault(detail)) if detail.contains("exceeds")));
    assert!(matches!(child.read_until(end), Some(process::Item::Exited { .. })));
    Ok(())
}

/// Claude's arguments after those that every role has.
fn claude_mode(mode: Mode, access: Access) -> Vec<String> {
    let def = RoleDef { agent: AgentKind::Claude, model: String::new(), effort: String::new(), job: String::new(), access,
        run: RunRule::OnRequest, subagents: true, lean: Some(false) };
    let mut command = Command::new("claude");
    crate::adapters::claude::role_command(&mut command, &RoleStart { solo: false, role: "tester", def: &def, mode, cwd: Path::new("/project"),
        resume: None, prompt: "", driver_id: "driver", session: "session" }).unwrap();
    command.get_args().map(|arg| arg.to_str().unwrap().to_owned()).skip_while(|arg| arg != "--permission-mode").collect()
}

#[test]
fn mode_table() {
    const NO_EDITS: [&str; 2] = ["--disallowedTools", "Edit,Write,MultiEdit,NotebookEdit"];
    let limits = |sandbox: &str, approval: &str| {
        let config = if sandbox == "danger-full-access" { json!({}) } else { json!({"sandbox_workspace_write.network_access":false}) };
        let reviewer = if approval == "on-request" { "auto_review" } else { "user" };
        json!({"sandbox":sandbox,"approvalPolicy":approval,"approvalsReviewer":reviewer,"config":config})
    };
    let full = ["bypassPermissions", "--allow-dangerously-skip-permissions"];
    for (mode, access, claude, codex) in [
        (Mode::Ask, Access::Write, vec!["manual"], limits("workspace-write", "untrusted")),
        (Mode::Edits, Access::Write, vec!["manual"], limits("workspace-write", "untrusted")),
        (Mode::Auto, Access::Write, vec!["auto"], limits("workspace-write", "on-request")),
        (Mode::Plan, Access::Write, [&["manual"][..], &NO_EDITS].concat(), limits("read-only", "untrusted")),
        (Mode::Bypass, Access::Write, full.to_vec(), limits("danger-full-access", "never")),
        // Tests may write only tests, also in Bypass, so Codex has to go on asking.
        (Mode::Auto, Access::Tests, vec!["auto"], limits("workspace-write", "on-request")),
        (Mode::Bypass, Access::Tests, full.to_vec(), limits("danger-full-access", "untrusted")),
    ].into_iter().chain(Mode::ALL.map(|mode| // Reading is all a `read` role ever gets.
        (mode, Access::Read, [&["manual"][..], &NO_EDITS].concat(), limits("read-only", "untrusted"))))
    {
        assert_eq!(claude_mode(mode, access), [&["--permission-mode"], &claude[..]].concat(), "{mode:?} {access:?}");
        assert_eq!(crate::adapters::codex::role_mode(mode, access), codex, "{mode:?} {access:?}");
    }
    // Agy has one mode for all five. frag's policy makes the difference.
    assert_eq!(crate::adapters::agy::acp_options("", ""), [("mode", "default")]);
}

#[test]
fn codex_uses_never_only_to_start_unrestricted_roles() {
    for mode in Mode::ALL {
        for access in Access::ALL {
            let never = crate::adapters::codex::role_mode(mode, access)["approvalPolicy"] == "never";
            assert_eq!(never, mode == Mode::Bypass && access == Access::Write, "{mode:?} {access:?}");
            let policy = if mode == Mode::Auto && access != Access::Read { "on-request" } else { "untrusted" };
            assert_eq!(crate::adapters::codex::turn_mode(mode, access, &[])["approvalPolicy"], policy);
        }
    }
}

/// What an agent said of its plan and its context.
pub(super) fn facts(events: &mut std::collections::VecDeque<DriverEvent>) -> Vec<String> {
    std::mem::take(events).into_iter().filter_map(|event| Some(match event {
        DriverEvent::Plan(steps) => steps.iter().map(|step| format!("{}:{:?}", step.text, step.state)).collect::<Vec<_>>().join(" "),
        DriverEvent::Context { used, size } => format!("{used} of {size:?}"),
        DriverEvent::Compacted { before, after } => format!("{before:?} to {after:?}"),
        _ => return None,
    })).collect()
}

/// A command whose first process is gone still gets its time to clean up.
#[test]
fn what_the_agent_left_running_may_clean_up() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let mut command = Command::new("python3");
    command.current_dir(dir.path()).args(["-c", r#"
import json, subprocess, sys
line = "sh -c \"trap 'sleep 0.1; echo x > clean; exit' TERM; echo ready; while :; do sleep 0.01; done\" & wait"
one = subprocess.Popen(["sh", "-c", line], stdout=subprocess.PIPE, start_new_session=True)
one.stdout.readline()
print(json.dumps(dict(ready=True)), flush=True)
one.wait()
sys.stdin.read()
"#]);
    let mut child = process::JsonChild::spawn(&mut command)?;
    child.shells = true;
    assert!(matches!(child.read_until(Instant::now() + Duration::from_secs(10)), Some(process::Item::Json(_))));
    child.shutdown()?;
    assert!(dir.path().join("clean").exists());
    Ok(())
}

/// Something below an agent can go into the group of another one, which is not ended for that.
#[test]
fn a_group_that_another_process_leads_is_not_its_own() -> anyhow::Result<()> {
    use std::io::{BufRead, BufReader};
    use std::os::unix::process::CommandExt;
    let mut other = Command::new("sleep").arg("30").process_group(0).spawn()?;
    let mut root = Command::new("python3").args(["-c", r#"
import os, subprocess, sys
went = subprocess.Popen(["sleep", "30"], process_group=int(sys.argv[1]))
own = subprocess.Popen(["sleep", "30"], process_group=0)
print(own.pid, flush=True)
sys.stdin.read()
went.kill(); own.kill()
"#]).arg(other.id().to_string()).process_group(0).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).spawn()?;
    let mut own = String::new();
    BufReader::new(root.stdout.take().unwrap()).read_line(&mut own)?;
    let found = crate::host::groups_below(root.id() as i32);
    drop(root.stdin.take());
    root.wait()?;
    other.kill()?;
    other.wait()?;
    assert_eq!(found, [own.trim().parse::<i32>()?]);
    Ok(())
}

/// The second group loses its first process by a `SIGTERM`, and what is left of it does not listen to one.
#[test]
fn what_the_agent_left_running_ends_with_it() -> anyhow::Result<()> {
    for shells in [true, false] {
        let mut command = Command::new("python3");
        command.args(["-c", r#"
import json, subprocess, sys
deaf = "sh -c \"trap '' TERM; echo ready; sleep 30; sleep 30\" & wait"
started = [subprocess.Popen(["sh", "-c", line], stdout=subprocess.PIPE, start_new_session=True) for line in ["echo ready; exec sleep 30", deaf]]
for one in started: one.stdout.readline()
print(json.dumps(dict(groups=[one.pid for one in started])), flush=True)
sys.stdin.read()
"#]);
        let mut child = process::JsonChild::spawn(&mut command)?;
        child.shells = shells;
        let Some(process::Item::Json(told)) = child.read_until(Instant::now() + Duration::from_secs(10)) else { panic!("no groups") };
        let groups: Vec<i32> = serde_json::from_value(told["groups"].clone())?;
        // SAFETY: signals to groups this test has started, 0 only asks.
        let runs = |group: &i32| unsafe { libc::kill(-group, 0) == 0 };
        assert!(groups.iter().all(runs));
        child.shutdown()?;
        if !shells {
            assert!(groups.iter().all(runs), "the test shows nothing");
            for group in &groups { unsafe { libc::kill(-group, libc::SIGKILL); } }
        }
        let end = Instant::now() + Duration::from_secs(5);
        while groups.iter().any(runs) {
            assert!(Instant::now() < end, "{shells}: {groups:?}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    Ok(())
}
