//! The tools of a crew's roles, served by `frag mcp --crew`. A call is checked, stored for the runner and
//! answered at once; only `crew_diff` returns something.

use super::JobId;
use super::def::{COORDINATOR, CrewDef};
use super::flow::{Flow, NewJob};
use super::record::Recorder;
use super::report::{Outcome, Report};
use crate::model::{AgentKind, now_ms};
use crate::store::Store;
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// Bytes of one `crew_diff` reply, and of the diff in it: the rest is for the note that more follows.
const DIFF: usize = 16 << 10;
const PAGE: usize = DIFF - 64;
/// Bytes of a call's arguments.
const ARGS: usize = 64 << 10;
/// Characters of a question and of an answer to choose, so that all of it fits into one open item.
const QUESTION: usize = 500;
const OPTION: usize = 100;
const OPTIONS: usize = 4;

/// A checked call; the names are those of the tools.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "tool", content = "args", deny_unknown_fields)]
pub enum Call {
    #[serde(rename = "crew_run")]
    Run(NewJob),
    #[serde(rename = "crew_continue")]
    Continue {},
    #[serde(rename = "crew_cancel")]
    Cancel { job: JobId },
    #[serde(rename = "crew_ask")]
    Ask {
        question: String,
        #[serde(default)]
        options: Vec<String>,
    },
    #[serde(rename = "crew_goal")]
    Goal { status: GoalStatus, why: String },
    #[serde(rename = "crew_later")]
    Later { task: String },
    #[serde(rename = "crew_report")]
    Report(Report),
    #[serde(rename = "crew_diff")]
    Diff {
        path: Option<PathBuf>,
        #[serde(default)]
        offset: usize,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalStatus { Met, Blocked }

/// The server with these tools, and the one of Solo. An agent of Solo hears nothing of crews and roles, also not in the names of its tools.
pub const SERVER: &str = "frag-crew";
pub const SOLO_SERVER: &str = "frag-work";
/// The tools of a crew and how Solo names them. What is stored has the names of the crew.
const NAMES: [(&str, &str); 8] = [("crew_run", "helper_run"), ("crew_continue", "helper_continue"), ("crew_cancel", "helper_cancel"), ("crew_ask", "ask"),
    ("crew_later", "do_later"), ("crew_goal", "goal"), ("crew_report", "job_report"), ("crew_diff", "changes")];

pub fn server(solo: bool) -> &'static str { if solo { SOLO_SERVER } else { SERVER } }

/// Whether it is one of the two servers with frag's tools for its own sessions.
pub fn is_server(name: &str) -> bool { name == SERVER || name == SOLO_SERVER }

/// Whether a tool, by its whole name in Claude, is one of these.
pub fn is_tool(name: &str) -> bool {
    name.strip_prefix("mcp__").and_then(|name| name.split_once("__")).is_some_and(|(server, _)| is_server(server))
}

/// Whether the server has a tool of this name.
pub fn has_tool(server: &str, name: &str) -> bool {
    NAMES.iter().any(|(crew, solo)| match server { SERVER => *crew == name, SOLO_SERVER => *solo == name, _ => false })
}

/// The name of a tool for the agents of a crew or of Solo.
pub fn tool_name(solo: bool, name: &str) -> &str {
    if !solo { return name; }
    NAMES.iter().find(|(crew, _)| *crew == name).map_or(name, |(_, solo)| solo)
}

/// The process that calls: one role of one crew, and the driver that started it.
#[derive(Debug, Clone)]
pub struct Caller {
    pub solo: bool,
    pub session: String,
    pub role: String,
    pub driver: String,
}

impl Caller {
    /// From the variables frag gives a role's process (`RoleStart::environment`).
    pub fn from_env(var: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let var = |name: &str| {
            var(name).filter(|value| !value.is_empty())
                .with_context(|| format!("{name} is not set: frag starts this server itself"))
        };
        Ok(Caller { solo: var("FRAG_SOLO").is_ok(), session: var("FRAG_CREW")?, role: var("FRAG_ROLE")?, driver: var("FRAG_CREW_DRIVER")? })
    }
}

/// The tools of a caller, named for it.
pub fn tools(caller: &Caller) -> Value {
    if caller.solo { solo_tools(&caller.role) } else { crew_tools(&caller.role) }
}

/// The same tools in the words of Solo.
fn solo_tools(role: &str) -> Value {
    let mut tools = crew_tools(role);
    for tool in tools.as_array_mut().into_iter().flatten() {
        let crew = tool["name"].as_str().unwrap_or_default().to_owned();
        tool["name"] = json!(tool_name(true, &crew));
        match crew.as_str() {
            "crew_run" => {
                tool["description"] = json!("Give one of your helpers a job. It starts after your turn.");
                tool["inputSchema"]["required"] = json!(["agent", "instruction"]);
                if let Some(fields) = tool["inputSchema"]["properties"].as_object_mut() { fields.remove("role"); }
                tool["inputSchema"]["properties"]["agent"] = json!({"type": "string", "enum": AgentKind::ALL.map(AgentKind::as_str), "description": "Which helper: one of those you have"});
                tool["inputSchema"]["properties"]["instruction"]["description"] = json!("The goal, the limits and what the helper cannot know");
            }
            "crew_ask" if role != COORDINATOR => tool["description"] = json!("Ask the agent you help what you cannot decide, once, then end your turn. The job counts as partial."),
            "crew_diff" => tool["description"] = json!("What changed in this session, as a diff in pages."),
            _ => {}
        }
    }
    tools
}

/// The tools of a role. None is marked read-only: Codex runs such a tool without telling frag.
fn crew_tools(role: &str) -> Value {
    let tool = |name: &str, description: &str, required: &[&str], properties: Value| {
        json!({"name": name, "description": description, "inputSchema":
            {"type": "object", "additionalProperties": false, "required": required, "properties": properties}})
    };
    let ask = |description: &str| {
        tool("crew_ask", description, &["question"], json!({
            "question": {"type": "string", "maxLength": QUESTION},
            "options": {"type": "array", "maxItems": OPTIONS, "items": {"type": "string", "maxLength": OPTION},
                "description": "Answers to choose from"},
        }))
    };
    let list = |description: &str| json!({"type": "array", "items": {"type": "string"}, "description": description});
    if role == COORDINATOR {
        return json!([
            tool("crew_run", "Give a role a job. It starts after your turn.", &["role", "instruction"], json!({
                "role": {"type": "string"},
                "instruction": {"type": "string", "description": "The goal, the limits and what the role cannot know"},
                "files": list("Where to look first"),
            })),
            tool("crew_continue", "Let the waiting jobs go on as they are.", &[], json!({})),
            tool("crew_cancel", "Drop a waiting job.", &["job"], json!({
                "job": {"type": "integer", "description": "Its number in the list of waiting jobs"},
            })),
            ask("Ask the user what only they can decide, once, then end your turn. The answer is their next message."),
            tool("crew_later", "Put a part of the user's message that has nothing to do with the rest behind this work. You get it later as a message of its own.", &["task"], json!({
                "task": {"type": "string", "description": "That part in the user's words, with all it needs to be understood alone"},
            })),
            tool("crew_goal", "Only for a goal the user has set: it is met, or it cannot go on without them.", &["status", "why"], json!({
                "status": {"type": "string", "enum": ["met", "blocked"]},
                "why": {"type": "string", "description": "What shows it, or what the user has to do", "maxLength": QUESTION},
            })),
        ]);
    }
    json!([
        tool("crew_report", "End your job: what you did and what you did not. Call it last.", &["status", "did"], json!({
            "status": {"type": "string", "enum": ["done", "partial", "blocked"]},
            "did": {"type": "string"},
            "not_done": list("What is left of the job. Leave it out if nothing is"),
            "why": {"type": "string", "description": "What stopped you, unless the job is done"},
            "checks": list("What you ran to check the work, with the result"),
            "waits_for": list("Ids of your background tasks whose result you need to finish"),
        })),
        ask("Ask the Coordinator what you cannot decide, once, then end your turn. The job counts as partial."),
        tool("crew_diff", "What the crew's jobs changed, as a diff in pages.", &[], json!({
            "path": {"type": "string", "description": "Only this file"},
            "offset": {"type": "integer", "minimum": 0, "description": "Given at the end of the page before"},
        })),
    ])
}

/// Opens a turn, under an id this crew has not used yet: the tools work for this caller until it ends.
/// One item of a crew runs at a time, so a turn that is still open was left by a frag that was killed.
pub fn begin_turn(store: &Store, caller: &Caller, turn: &str) -> Result<()> {
    let tx = store.immediate_tx()?;
    close(&tx, &caller.session)?;
    tx.execute(
        "INSERT INTO crew_inbox(session_id,role,turn_id,kind,payload_json,status,created_at) VALUES(?1,?2,?3,'turn',?4,'open',?5)",
        params![caller.session, caller.role, turn, json!({"driver": caller.driver}).to_string(), now_ms()],
    )?;
    Ok(tx.commit()?)
}

pub fn end_turn(store: &Store, session: &str) -> Result<()> {
    close(&store.conn, session)
}

fn close(conn: &Connection, session: &str) -> Result<()> {
    conn.execute("UPDATE crew_inbox SET status='ended' WHERE session_id=?1 AND kind='turn' AND status='open'", [session])?;
    Ok(())
}

/// The calls of a turn in order, with their inbox ids. `own`: the tools the role itself has called, as far as its agent tells who
/// called. A call with an id that is not among them is one of a subagent, or of nobody frag knows.
pub fn of_turn(conn: &Connection, session: &str, turn: &str, own: Option<&std::collections::BTreeSet<String>>) -> Result<Vec<(i64, Call)>> {
    let mut query = conn.prepare(
        "SELECT id,payload_json FROM crew_inbox WHERE session_id=?1 AND turn_id=?2 AND kind='call' AND status='open' ORDER BY id")?;
    let rows = query.query_map([session, turn], |row| Ok((row.get(0)?, row.get::<_, String>(1)?)))?;
    let mut calls = Vec::new();
    for row in rows {
        let (id, call) = row?;
        let mut call: Value = serde_json::from_str(&call)?;
        let native = call.as_object_mut().and_then(|call| call.remove("native"));
        let foreign = native.as_ref().and_then(Value::as_str).is_some_and(|native| own.is_some_and(|own| !own.contains(native)));
        if !foreign { calls.push((id, serde_json::from_value(call)?)); }
    }
    Ok(calls)
}

/// What a role's turn reports: its last `crew_report`, else its last message. A question is an open item,
/// whatever the role reports besides.
pub fn report(calls: &[(i64, Call)], last_message: &str) -> Report {
    let mut report = None;
    let mut asked = None;
    for (_, call) in calls {
        match call {
            Call::Report(said) => report = Some(said.clone()),
            Call::Ask { question, options } => asked = Some((question, options)),
            _ => {}
        }
    }
    let mut report = report.unwrap_or_else(|| Report::from_last_message(last_message));
    if report.status == Outcome::Done {
        // "Nothing left" is not something left. What stands behind it is kept.
        let nothing = |item: &String| {
            let first = item.trim().split(|c: char| !c.is_alphanumeric() && c != '/').next().unwrap_or_default().to_lowercase();
            matches!(&*first, "" | "nothing" | "none" | "n/a" | "nic" | "nichts" | "rien" | "nada")
        };
        let (none, left) = std::mem::take(&mut report.not_done).into_iter().partition::<Vec<_>, _>(nothing);
        report.not_done = left;
        for item in none.iter().filter(|item| item.trim().contains(' ')) { report.did = format!("{} {}", report.did.trim_end(), item.trim()); }
    }
    if let Some((question, options)) = asked {
        report.status = Outcome::Partial;
        let options = if options.is_empty() { String::new() } else { format!(" ({})", options.join(" / ")) };
        report.why = format!("asks: {question}{options}\n{}", report.why);
    }
    report
}

/// Takes back a call by the id its agent gave it. In Copilot a subagent has the same tools, and only the events tell whose a call was.
pub fn take_back(conn: &Connection, session: &str, native: &str) -> Result<()> {
    conn.execute("UPDATE crew_inbox SET status='dropped' WHERE session_id=?1 AND kind='call' AND status='open' AND json_extract(payload_json,'$.native')=?2", [session, native])?;
    Ok(())
}

/// Takes a call from a role's process, if its turn still runs, and answers it. `native`: the id the agent gave the call, if it tells one.
pub fn call(store: &Store, caller: &Caller, name: &str, args: &Value, native: Option<&str>) -> Result<String> {
    let tx = store.immediate_tx()?;
    let turn: Option<String> = tx.query_row(
        "SELECT i.turn_id FROM crew_inbox i JOIN sessions s ON s.id=i.session_id
         WHERE i.session_id=?1 AND i.role=?2 AND i.kind='turn' AND i.status='open'
           AND json_extract(i.payload_json,'$.driver')=?3 AND s.status='active'",
        params![caller.session, caller.role, caller.driver], |row| row.get(0),
    ).optional()?;
    let turn = turn.context("your turn has ended, so frag did not take this call")?;

    let tools = tools(caller);
    let names: Vec<&str> = tools.as_array().into_iter().flatten().filter_map(|tool| tool["name"].as_str()).collect();
    ensure!(names.contains(&name), "no tool '{name}'; yours are {}", names.join(", "));
    let mut args = args.clone();
    let name = if caller.solo { NAMES.iter().find(|(_, solo)| *solo == name).map_or(name, |(crew, _)| crew) } else { name };
    if caller.solo && name == "crew_run" && let Some(args) = args.as_object_mut() {
        ensure!(!args.contains_key("role"), "it takes only 'agent', 'instruction' and 'files'");
        let mut agent = args.remove("agent").context("name the helper in 'agent'")?;
        // Its name as the user writes it does as well.
        if let Some(kind) = agent.as_str().and_then(|name| AgentKind::parse(&name.to_lowercase())) { agent = json!(kind.as_str()); }
        args.insert("role".into(), agent);
    }
    let payload = json!({"tool": name, "args": args});
    ensure!(payload.to_string().len() <= ARGS, "the arguments are longer than 64 KiB");
    let mut kept = payload.clone();
    if let Some(native) = native.filter(|id| id.len() <= 256) { kept["native"] = json!(native); }
    // Solo knows no roles, so its agent does not hear of the field either.
    let call: Call = serde_json::from_value(payload).map_err(|e| anyhow::Error::msg(if caller.solo { e.to_string().replace("`role`", "`agent`") } else { e.to_string() }))?;
    let filled = |field: &str, text: &str| {
        ensure!(!text.trim().is_empty(), "'{field}' is empty");
        Ok(())
    };
    let reply = match &call {
        Call::Run(job) => {
            let crew: CrewDef = saved(&tx, caller, "def_json")?;
            let roles: Vec<&str> = crew.roles.keys().map(String::as_str).filter(|role| *role != COORDINATOR).collect();
            ensure!(roles.contains(&job.role.as_str()), "{} '{}'; {} {}", if caller.solo { "no helper" } else { "no role" }, job.role,
                if caller.solo { "you have" } else { "the crew has" }, roles.join(", "));
            filled("instruction", &job.instruction)?;
            "Queued. Once all jobs are given, end your turn without a message: the results come to you together."
        }
        Call::Continue {} => "The waiting jobs go on after your turn. End it without a message.",
        Call::Cancel { job } => {
            let flow: Flow = saved(&tx, caller, "flow_json")?;
            ensure!(flow.job(*job).is_some(), "no open job {job}");
            "The job will not run."
        }
        Call::Ask { question, options } => {
            filled("question", question)?;
            ensure!(question.chars().count() <= QUESTION, "'question' has more than {QUESTION} characters");
            ensure!(options.len() <= OPTIONS && options.iter().all(|option| (1..=OPTION).contains(&option.chars().count())),
                "'options' are at most {OPTIONS} answers of 1 to {OPTION} characters");
            let asked = of_turn(&tx, &caller.session, &turn, None)?.iter().any(|(_, call)| matches!(call, Call::Ask { .. }));
            ensure!(!asked, "you have asked already: end your turn now");
            if caller.role == COORDINATOR {
                "The user sees the question. End your turn now; the answer is their next message."
            } else if caller.solo {
                "The agent you help gets the question with your result. End your turn now."
            } else {
                "The Coordinator gets the question with your result. End your turn now."
            }
        }
        Call::Goal { status, why } => {
            filled("why", why)?;
            let runtime: Value = saved(&tx, caller, "runtime_json")?;
            ensure!(runtime["goal"].is_object(), "the user has set no goal");
            ensure!(runtime["goal"]["known"] == true, "the user has set a new goal: it comes with your next turn");
            match status {
                GoalStatus::Met => "The goal ends with this turn. Tell the user what came out of it.",
                GoalStatus::Blocked => "The goal waits for the user. End your turn, and say what they have to do.",
            }
        }
        Call::Later { task } => {
            filled("task", task)?;
            // Else a task could put itself behind for ever.
            let (takes, split): (bool, bool) = tx.query_row("SELECT json_extract(payload_json,'$.takes') IS NOT NULL, COALESCE(json_extract(payload_json,'$.split'),0)
                FROM crew_events WHERE session_id=?1 AND id=?2", params![caller.session, turn.parse::<i64>().unwrap_or_default()], |row| Ok((row.get(0)?, row.get(1)?)))
                .optional()?.unwrap_or_default();
            ensure!(takes, "only a message the user has just sent can be divided");
            ensure!(!split, "this is such a part already: do it now");
            "It comes after this work. Do the rest now, and say in your answer in a few words that this part follows."
        }
        Call::Report(report) => {
            filled("did", &report.did)?;
            if report.status != Outcome::Done {
                filled("why", &report.why)?;
            }
            "Reported. End your turn now, without repeating the report."
        }
        Call::Diff { path, offset } => {
            let recorder = saved(&tx, caller, "recorder_json")?;
            // Reading the diff takes a while, and the runner must be able to write.
            drop(tx);
            return page(&recorder, path.as_deref(), *offset);
        }
    };
    tx.execute(
        "INSERT INTO crew_inbox(session_id,role,turn_id,kind,payload_json,status,created_at) VALUES(?1,?2,?3,'call',?4,'open',?5)",
        params![caller.session, caller.role, turn, kept.to_string(), now_ms()],
    )?;
    tx.commit()?;
    Ok(reply.into())
}

/// What the runner saved of the crew.
fn saved<T: DeserializeOwned>(conn: &Connection, caller: &Caller, column: &str) -> Result<T> {
    let text: String = conn.query_row(&format!("SELECT {column} FROM crews WHERE session_id=?1"), [&caller.session], |row| row.get(0))?;
    Ok(serde_json::from_str(&text)?)
}

fn page(recorder: &Recorder, path: Option<&Path>, offset: usize) -> Result<String> {
    // One character more than a page shows whether another one follows.
    let mut text = recorder.diff(None, path, offset, PAGE + 4)?;
    if text.is_empty() {
        return Ok(if offset == 0 { "No changes." } else { "Nothing more." }.into());
    }
    if text.len() > PAGE {
        text.truncate(text.floor_char_boundary(PAGE));
        let next = offset + text.len();
        text.push_str(&format!("\n(more with offset {next})"));
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Paths;
    use crate::crew::flow::Input;
    use crate::crew::report::{Facts, JobResult};

    struct Crew {
        dir: tempfile::TempDir,
        store: Store,
        session: String,
    }

    impl Crew {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let store = Store::open_in_memory().unwrap();
            let session = store.create_session("crew", &dir.path().to_string_lossy(), "frag").unwrap();
            let crew = Crew { dir, store, session };
            crew.add(&crew.session);
            crew
        }

        fn add(&self, session: &str) {
            self.store.conn.execute(
                "INSERT INTO crews(session_id,name,def_json,mode,status,flow_json,recorder_json,created_at,updated_at)
                 VALUES(?1,'default',?2,'auto','running',?3,'{}',0,0)",
                params![session, serde_json::to_string(&CrewDef::built_in()).unwrap(),
                    serde_json::to_string(&Flow::new(Vec::new())).unwrap()],
            ).unwrap();
        }

        fn save(&self, column: &str, text: String) {
            self.store.conn.execute(&format!("UPDATE crews SET {column}=?1 WHERE session_id=?2"), params![text, self.session]).unwrap();
        }

        fn caller(&self, role: &str, driver: &str) -> Caller {
            Caller { solo: false, session: self.session.clone(), role: role.into(), driver: driver.into() }
        }

        /// A role in its running turn.
        fn turn(&self, role: &str, turn: &str) -> Caller {
            let caller = self.caller(role, &format!("driver of {role}"));
            begin_turn(&self.store, &caller, turn).unwrap();
            caller
        }

        fn call(&self, caller: &Caller, name: &str, args: Value) -> std::result::Result<String, String> {
            call(&self.store, caller, name, &args, None).map_err(|e| format!("{e:#}"))
        }

        fn calls(&self, turn: &str) -> Vec<Call> {
            of_turn(&self.store.conn, &self.session, turn, None).unwrap().into_iter().map(|(_, call)| call).collect()
        }
    }

    fn job(role: &str, instruction: &str, files: &[&str]) -> NewJob {
        NewJob { role: role.into(), instruction: instruction.into(), files: files.iter().map(PathBuf::from).collect() }
    }

    #[test]
    fn tools_by_role() {
        let names = |role: &str| -> Vec<String> {
            crew_tools(role).as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap().to_string()).collect()
        };
        assert_eq!(names(COORDINATOR), ["crew_run", "crew_continue", "crew_cancel", "crew_ask", "crew_later", "crew_goal"]);
        for role in ["planner", "executor", "tester", "reviewer", "anything"] {
            assert_eq!(names(role), ["crew_report", "crew_ask", "crew_diff"]);
        }
        for tool in [COORDINATOR, "executor"].iter().flat_map(|role| crew_tools(role).as_array().unwrap().clone()) {
            // Codex runs a tool marked read-only without telling frag.
            assert!(tool.get("annotations").is_none(), "{tool}");
            assert_eq!(tool["inputSchema"]["additionalProperties"], false, "{tool}");
            assert!(tool["description"].as_str().is_some_and(|text| text.len() < 200), "{tool}");
        }

        let crew = Crew::new();
        let executor = crew.turn("executor", "t1");
        for name in ["crew_run", "crew_continue", "crew_cancel", "crew_status", ""] {
            let refused = crew.call(&executor, name, json!({"role": "tester", "instruction": "x"})).unwrap_err();
            assert!(refused.contains("crew_report, crew_ask, crew_diff"), "{refused}");
        }
        let lead = crew.turn(COORDINATOR, "t2");
        for name in ["crew_report", "crew_diff"] {
            assert!(crew.call(&lead, name, json!({"status": "done", "did": "x"})).is_err(), "{name}");
        }
        assert!(crew.calls("t1").is_empty() && crew.calls("t2").is_empty());
    }

    #[test]
    fn calls_are_checked_and_kept_for_the_runner() {
        let crew = Crew::new();
        let mut flow = Flow::new(Vec::new());
        flow.apply(Input::User("Do it.".into())).unwrap();
        flow.next();
        let open = flow.apply(Input::Run(job("planner", "Plan it.", &[]))).unwrap().unwrap();
        crew.save("flow_json", serde_json::to_string(&flow).unwrap());
        let lead = crew.turn(COORDINATOR, "t1");
        for (name, args, says) in [
            ("crew_run", json!({"role": "cook", "instruction": "x"}), "executor, planner, reviewer, tester"),
            ("crew_run", json!({"role": COORDINATOR, "instruction": "x"}), "executor, planner, reviewer, tester"),
            ("crew_run", json!({"role": "executor", "instruction": " \n"}), "instruction"),
            ("crew_run", json!({"role": "executor"}), "instruction"),
            ("crew_run", json!({"role": "executor", "instruction": "x", "model": "big"}), "model"),
            ("crew_run", json!({"role": "executor", "instruction": "x".repeat(70_000)}), "64 KiB"),
            ("crew_continue", json!({"job": 1}), "job"),
            ("crew_cancel", json!({"job": open + 1}), "no open job"),
            ("crew_ask", json!({"question": ""}), "question"),
            ("crew_ask", json!({"question": "x".repeat(501)}), "500"),
            ("crew_ask", json!({"question": "Which?", "options": ["a", "b", "c", "d", "e"]}), "options"),
            ("crew_ask", json!({"question": "Which?", "options": ["x".repeat(101)]}), "options"),
        ] {
            let error = crew.call(&lead, name, args.clone()).unwrap_err();
            assert!(error.contains(says), "{name} {:.80}: {error}", args.to_string());
        }
        assert!(crew.calls("t1").is_empty(), "a refused call is not kept");

        let said = crew.call(&lead, "crew_run", json!({"role": "executor", "instruction": "Fix it.", "files": ["src/a.rs"]})).unwrap();
        // A model takes any number in a reply for a job's number.
        assert!(!said.contains(|c: char| c.is_ascii_digit()), "{said}");
        assert!(said.contains("without a message"), "else the user gets two answers: {said}");
        crew.call(&lead, "crew_run", json!({"role": "tester", "instruction": "Test it."})).unwrap();
        crew.call(&lead, "crew_continue", json!({})).unwrap();
        crew.call(&lead, "crew_cancel", json!({"job": open})).unwrap();
        let said = crew.call(&lead, "crew_ask", json!({"question": "Which?", "options": ["a", "b"]})).unwrap();
        assert!(said.contains("user") && said.contains("End your turn"), "{said}");
        assert!(crew.call(&lead, "crew_ask", json!({"question": "And?"})).unwrap_err().contains("already"));
        assert_eq!(crew.calls("t1"), [
            Call::Run(job("executor", "Fix it.", &["src/a.rs"])), Call::Run(job("tester", "Test it.", &[])),
            Call::Continue {}, Call::Cancel { job: open },
            Call::Ask { question: "Which?".into(), options: vec!["a".into(), "b".into()] },
        ]);
    }

    #[test]
    fn a_role_reports_or_asks() {
        let crew = Crew::new();
        let result = |turn: &str| JobResult { role: "executor".into(), facts: Facts::default(), tokens: Default::default(),
            report: report(&of_turn(&crew.store.conn, &crew.session, turn, None).unwrap(), "Last words.") };

        let role = crew.turn("executor", "t1");
        for (args, says) in [
            (json!({"status": "finished", "did": "x"}), "finished"),
            (json!({"status": "done"}), "did"),
            (json!({"status": "done", "did": " "}), "did"),
            (json!({"status": "blocked", "did": "Nothing."}), "why"),
            (json!({"status": "done", "did": "x", "changed": []}), "changed"),
        ] {
            let error = crew.call(&role, "crew_report", args).unwrap_err();
            assert!(error.contains(says), "{error}");
        }
        crew.call(&role, "crew_report", json!({"status": "blocked", "did": "Nothing.", "why": "No network."})).unwrap();
        // The last report counts.
        crew.call(&role, "crew_report", json!({"status": "done", "did": "Fixed it.", "checks": ["cargo test"]})).unwrap();
        let done = result("t1");
        assert!(done.finished() && done.report.did == "Fixed it." && done.report.checks == ["cargo test"], "{done:?}");

        // "Nothing" is no open item, and what it says besides is not lost.
        let role = crew.turn("executor", "t9");
        crew.call(&role, "crew_report", json!({"status": "done", "did": "Ran the tests.", "not_done": ["Nothing left. The page was not opened.", "none", "N/A"]})).unwrap();
        let done = result("t9");
        assert!(done.finished() && done.report.did == "Ran the tests. Nothing left. The page was not opened.", "{done:?}");
        crew.call(&role, "crew_report", json!({"status": "done", "did": "Ran them.", "not_done": ["The docs"]})).unwrap();
        assert!(!result("t9").finished());

        let role = crew.turn("executor", "t2");
        let said = crew.call(&role, "crew_ask", json!({"question": "Which port?", "options": ["80", "8080"]})).unwrap();
        assert!(said.contains("Coordinator") && said.contains("End your turn"), "{said}");
        assert_eq!(result("t2").open_items(), ["executor: partial: asks: Which port? (80 / 8080)"]);
        assert_eq!(result("t2").report.did, "Last words.");
        // A question stays open whatever else the role reports.
        crew.call(&role, "crew_report", json!({"status": "done", "did": "Fixed it."})).unwrap();
        assert_eq!(result("t2").open_items(), ["executor: partial: asks: Which port? (80 / 8080)"]);

        // What stopped the role stays with the question.
        let role = crew.turn("executor", "blocked");
        crew.call(&role, "crew_ask", json!({"question": "Which token?"})).unwrap();
        crew.call(&role, "crew_report", json!({"status": "blocked", "did": "Nothing.", "why": "No access."})).unwrap();
        let report = result("blocked").report;
        assert_eq!((report.status, report.why.as_str()), (Outcome::Partial, "asks: Which token?\nNo access."));

        // The longest question is an open item as a whole.
        let role = crew.turn("executor", "t3");
        crew.call(&role, "crew_ask", json!({"question": "q".repeat(500), "options": vec!["o".repeat(100); 4]})).unwrap();
        crew.call(&role, "crew_report", json!({"status": "partial", "did": "Half.", "why": "w".repeat(900)})).unwrap();
        assert!(result("t3").open_items()[0].contains(&format!("{})", "o".repeat(100))), "{:?}", result("t3").open_items());

        crew.turn("executor", "t4");
        assert_eq!(result("t4").open_items(), ["executor: partial"]);
    }

    #[test]
    fn solo_has_the_same_tools_under_its_own_names() {
        use crate::crew::def::tests::names_roles;
        let crew = Crew::new();
        let caller = |role: &str| Caller { solo: true, ..crew.caller(role, "driver") };
        for (role, names) in [(COORDINATOR, vec!["helper_run", "helper_continue", "helper_cancel", "ask", "do_later", "goal"]), ("codex", vec!["job_report", "ask", "changes"])] {
            let tools = tools(&caller(role));
            assert_eq!(tools.as_array().unwrap().iter().map(|tool| tool["name"].as_str().unwrap()).collect::<Vec<_>>(), names);
            assert!(names_roles(&tools.to_string()).is_none(), "{:?} in {tools}", names_roles(&tools.to_string()));
            assert!(names.iter().all(|name| has_tool(SOLO_SERVER, name) && !has_tool(SERVER, name)));
        }
        let lead = caller(COORDINATOR);
        begin_turn(&crew.store, &lead, "t1").unwrap();
        crew.save("def_json", serde_json::to_string(&crate::crew::def::tests::solo_of_all()).unwrap());
        for agent in ["codex", "Agy"] { crew.call(&lead, "helper_run", json!({"agent": agent, "instruction": "look"})).unwrap(); }
        assert_eq!(crew.calls("t1"), [Call::Run(job("codex", "look", &[])), Call::Run(job("agy", "look", &[]))]);
        for agent in ["claude", "nobody"] {
            let why = crew.call(&lead, "helper_run", json!({"agent": agent, "instruction": "look"})).unwrap_err();
            assert!(why.contains(agent) && why.contains("codex") && names_roles(&why).is_none(), "{why}");
        }
        for (name, args) in [("crew_run", json!({"instruction": "x"})), ("helper_run", json!({"agent": "codex", "instruction": "x", "role": "y"})), ("helper_run", json!({"instruction": "x"})), ("helper_run", json!({})), ("helper_run", json!({"prompt": "x"})), ("job_report", json!({})), ("nothing", json!({}))] {
            let why = crew.call(&lead, name, args).unwrap_err();
            // What was called stands in the answer, but frag itself adds no such word.
            assert!(names_roles(&why.replace(name, "")).is_none(), "{why}");
        }
    }

    #[test]
    fn stale_role_cannot_call() {
        let crew = Crew::new();
        let roles = [
            (COORDINATOR, vec![("crew_run", json!({"role": "executor", "instruction": "x"})), ("crew_continue", json!({})),
                ("crew_cancel", json!({"job": 1})), ("crew_ask", json!({"question": "Which?"}))]),
            ("executor", vec![("crew_report", json!({"status": "done", "did": "x"})), ("crew_ask", json!({"question": "Which?"})),
                ("crew_diff", json!({}))]),
        ];
        let refused = |caller: &Caller, why: &str| {
            for (role, tools) in &roles {
                for (name, args) in tools {
                    let caller = Caller { role: role.to_string(), ..caller.clone() };
                    let error = crew.call(&caller, name, args.clone()).expect_err(why);
                    assert!(error.contains("your turn has ended"), "{why}, {name}: {error}");
                }
            }
        };
        let old = crew.caller("", "old");
        refused(&old, "no turn yet");
        for (role, _) in &roles {
            let other = roles.iter().map(|(name, _)| name).find(|name| *name != role).unwrap();
            // The process of a role lives over many turns: it may call in each, and not between them.
            let caller = crew.caller(role, "new");
            begin_turn(&crew.store, &caller, &format!("{role} 1")).unwrap();
            refused(&old, "a process that was replaced");
            let error = crew.call(&crew.caller(other, "new"), "crew_ask", json!({"question": "Which?"})).unwrap_err();
            assert!(error.contains("your turn has ended"), "another role: {error}");
            crew.call(&caller, "crew_ask", json!({"question": "Which?"})).unwrap();
            end_turn(&crew.store, &crew.session).unwrap();
            refused(&crew.caller("", "new"), "between turns");
            begin_turn(&crew.store, &caller, &format!("{role} 2")).unwrap();
            crew.call(&caller, "crew_ask", json!({"question": "Which?"})).unwrap();
            assert_eq!((crew.calls(&format!("{role} 1")).len(), crew.calls(&format!("{role} 2")).len()), (1, 1));
        }
        // A new turn ends the one before it, also when frag was killed in between.
        let lead = crew.turn(COORDINATOR, "t1");
        crew.turn("executor", "t2");
        refused(&Caller { role: String::new(), ..lead }, "the turn of another role runs");

        // Another crew with the same driver id is another crew.
        let other = crew.store.create_session("other", "/", "frag").unwrap();
        crew.add(&other);
        let lead = crew.turn(COORDINATOR, "t3");
        refused(&Caller { session: other, ..lead.clone() }, "another crew");
        crew.store.conn.execute("UPDATE sessions SET status='trashed' WHERE id=?1", [&crew.session]).unwrap();
        refused(&lead, "a crew in the trash");
    }

    #[test]
    fn a_caller_is_what_frag_set() {
        let vars = |name: &str| match name {
            "FRAG_CREW" => Some("s1".to_string()),
            "FRAG_ROLE" => Some("tester".to_string()),
            "FRAG_CREW_DRIVER" => Some("d1".to_string()),
            _ => None,
        };
        let caller = Caller::from_env(vars).unwrap();
        assert_eq!((caller.session.as_str(), caller.role.as_str(), caller.driver.as_str()), ("s1", "tester", "d1"));
        for missing in ["FRAG_CREW", "FRAG_ROLE", "FRAG_CREW_DRIVER"] {
            let error = Caller::from_env(|name| vars(name).filter(|_| name != missing)).unwrap_err().to_string();
            assert!(error.contains(missing), "{error}");
            assert!(Caller::from_env(|name| if name == missing { Some(String::new()) } else { vars(name) }).is_err());
        }
    }

    #[test]
    fn crew_diff_comes_in_pages() {
        let crew = Crew::new();
        let (home, project) = (crew.dir.path().join("home"), crew.dir.path().join("home/project"));
        std::fs::create_dir_all(&project).unwrap();
        assert!(std::process::Command::new("git").args(["init", "-q"]).current_dir(&project).status().unwrap().success());
        let mut paths = Paths::with_home(&home);
        paths.data_dir = crew.dir.path().join("data");
        std::fs::create_dir_all(&paths.data_dir).unwrap();
        let mut recorder = Recorder::open(&project, &paths, &crew.session).unwrap();
        crew.save("recorder_json", serde_json::to_string(&recorder).unwrap());
        let role = crew.turn("reviewer", "t1");
        assert_eq!(crew.call(&role, "crew_diff", json!({})).unwrap(), "No changes.");

        let long: String = (0..3_000).map(|n| format!("riadok č. {n}\n")).collect();
        let files = [project.join("long.txt"), project.join("short.txt")];
        recorder.begin(1).unwrap();
        std::fs::write(&files[0], &long).unwrap();
        std::fs::write(&files[1], "krátky\n").unwrap();
        recorder.end(1).unwrap();
        let whole = recorder.diff(None, None, 0, usize::MAX).unwrap();
        crew.save("recorder_json", serde_json::to_string(&recorder).unwrap());

        let (mut read, mut offset) = (String::new(), 0);
        loop {
            let page = crew.call(&role, "crew_diff", json!({"offset": offset})).unwrap();
            assert!(page.len() <= 16 << 10, "{}", page.len());
            let Some((text, next)) = page.rsplit_once("\n(more with offset ") else {
                read.push_str(&page);
                break;
            };
            read.push_str(text);
            offset = next.trim_end_matches(')').parse().unwrap();
            assert_eq!(offset, read.len());
        }
        assert!(read == whole && whole.len() > 2 * (16 << 10), "{} of {}", read.len(), whole.len());
        let short = crew.call(&role, "crew_diff", json!({"path": "short.txt"})).unwrap();
        assert!(short.contains("+krátky") && !short.contains("riadok"), "{short}");
        assert_eq!(crew.call(&role, "crew_diff", json!({"path": "none.txt"})).unwrap(), "No changes.");
        assert_eq!(crew.call(&role, "crew_diff", json!({"offset": whole.len()})).unwrap(), "Nothing more.");
        assert!(crew.calls("t1").is_empty(), "reading leaves nothing for the runner");
    }
}
