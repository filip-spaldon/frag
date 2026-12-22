//! Read-only team snapshots of a crew (design §8): the dialog the session had before it became a crew, then the
//! finished turns as the window shows them, with one line per job: role, agent, result, changed files' names and
//! what frag saw open. Never a role's own words, a command's arguments or output, or a diff.

use super::JobId;
use super::db::{self, JobState, Kind, State};
use super::def::COORDINATOR;
use super::report::{clip, flat};
use super::view::{Job, Turn, View};
use crate::launch::PLACEHOLDER_TITLE;
use crate::model::AgentKind;
use crate::store::Store;
use crate::sync::shorten_home;
use crate::workspace::{self, RemoteSessionTurn, TurnTimestamp};
use anyhow::{Result, bail};
use chrono::{DateTime, SecondsFormat};
use frag_privacy::{Firewall, ScanPolicy};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;

/// Gets a whole field with its name before anything is cut from it, and gives back what may be used.
type Clean<'a> = &'a mut dyn FnMut(&str, &str) -> String;

/// Characters of a title made of a message.
const TITLE: usize = 80;

/// Snapshot format written by the rebuilt crew (format 1 was the pre-rework format with diffs).
pub const FORMAT: u32 = 2;

/// True for a legacy format-1 crew snapshot from before the rework.
pub fn is_legacy(crew: &Value) -> bool {
    crew.get("format").and_then(Value::as_u64) == Some(1)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub format: u32,
    pub name: String,
    pub state: State,
    pub roles: Vec<SnapshotRole>,
    pub jobs: Vec<SnapshotJob>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub open: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotRole {
    pub role: String,
    pub agent: AgentKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotJob {
    pub id: JobId,
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentKind>,
    pub state: JobState,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub open: Vec<String>,
}

pub struct Built {
    pub title: String,
    pub summary: String,
    pub agent: &'static str,
    pub turns: Vec<RemoteSessionTurn>,
    pub crew: Value,
    pub last_activity: Option<i64>,
}

pub struct Scanned {
    pub title: String,
    pub summary: String,
    pub agent: &'static str,
    pub turns: Vec<RemoteSessionTurn>,
    pub crew: Value,
    pub redacted_count: usize,
    pub stripped_count: usize,
}

fn ts_iso(ms: i64) -> Option<TurnTimestamp> {
    (ms > 0)
        .then(|| DateTime::from_timestamp_millis(ms))
        .flatten()
        .map(|dt| TurnTimestamp::Iso(dt.to_rfc3339_opts(SecondsFormat::Secs, true)))
}

fn role_label(role: &str) -> String {
    let mut chars = role.chars();
    chars.next().map(|first| first.to_uppercase().chain(chars).collect()).unwrap_or_default()
}

fn state_word(state: JobState) -> &'static str {
    match state {
        JobState::Queued => "queued",
        JobState::Runs => "works",
        JobState::Waits => "waits",
        JobState::Done => "done",
        JobState::Partial => "partial",
        JobState::Blocked => "blocked",
        JobState::Stopped => "stopped",
    }
}

fn display_path(path: &str, cwd: &Path, home: &str) -> String {
    let shown = Path::new(path)
        .strip_prefix(cwd)
        .ok()
        .map(|rel| rel.to_string_lossy().into_owned())
        .filter(|rel| !rel.is_empty())
        .unwrap_or_else(|| shorten_home(path, home));
    flat(&shown)
}

fn job_line(job: &SnapshotJob) -> String {
    let who = match job.agent {
        Some(agent) => format!("{} ({})", role_label(&job.role), agent.name()),
        None => role_label(&job.role),
    };
    let mut line = format!("- {who}: {}", state_word(job.state));
    if !job.files.is_empty() {
        line.push_str(" · files: ");
        line.push_str(&job.files.join(", "));
    }
    if !job.open.is_empty() {
        line.push_str(" · open: ");
        line.push_str(&job.open.join("; "));
    }
    line
}

fn build_job(view: &View, job: &Job, cwd: &Path, home: &str, clean: Clean) -> SnapshotJob {
    let agent = view.def.roles.get(&job.job.role).map(|spec| spec.agent);
    let mut files = Vec::new();
    for changed in job.job.seen.facts.changed.iter().filter(|file| file.named) {
        let name = display_path(&clean("changed file", &changed.path.to_string_lossy()), cwd, home);
        if !name.is_empty() && !files.contains(&name) {
            files.push(name);
        }
    }
    let open = if job.job.dismissed {
        Vec::new()
    } else {
        job.job.open_facts(&mut |line| clean("failed command", line)).unwrap_or_default()
    };
    SnapshotJob {
        id: job.job.id,
        role: job.job.role.clone(),
        agent,
        state: job.job.state,
        files,
        open,
    }
}

/// The dialog of an ordinary session before a crew took it over. What the Coordinator's agent wrote since then is in
/// the same transcript and stays here, with frag's prompts.
fn dialog_before(store: &Store, sid: &str, last: i64, home: &str) -> Result<Vec<RemoteSessionTurn>> {
    let mut items = store.own_items(sid, false)?;
    items.retain(|item| item.id <= last);
    let mut turns = workspace::dialog(items);
    for turn in &mut turns { turn.text = shorten_home(&turn.text, home); }
    Ok(turns)
}

/// The title for the team. The window's one comes from the first message as soon as it is sent, and later from what the
/// agent calls its session; here it is the user's own, the one from before the crew, or the first shared message.
fn shared_title(store: &Store, sid: &str, before: &str, had_dialog: bool, turns: &[RemoteSessionTurn]) -> Result<String> {
    let (named, title): (bool, String) = store.conn.query_row("SELECT named, title FROM sessions WHERE id=?1", [sid],
        |row| Ok((row.get(0)?, row.get(1)?)))?;
    if named {
        return Ok(title);
    }
    if had_dialog && !["", PLACEHOLDER_TITLE, "untitled"].contains(&before.trim()) {
        return Ok(before.to_owned());
    }
    let first = turns.iter().filter(|turn| turn.role == "user").map(|turn| clip(&flat(&turn.text), TITLE)).find(|text| !text.is_empty());
    Ok(first.unwrap_or_else(|| PLACEHOLDER_TITLE.into()))
}

/// When the last thing in these turns happened.
fn last_activity(view: &View, turns: &[Turn]) -> Option<i64> {
    let said = turns.iter().flat_map(|turn| turn.messages.iter().map(|message| message.at).chain(turn.events.iter().map(|event| event.at)));
    let ended = turns.iter().flat_map(|turn| &turn.jobs).filter_map(|job| view.jobs.get(job)?.ended);
    said.chain(ended).max()
}

/// Builds the read-only team snapshot of a crew directly from SQLite, before the secret filter.
pub fn build(store: &Store, sid: &str, home: &Path) -> Result<Built> {
    build_with(store, sid, home, &mut |_, text| text.to_owned())
}

fn build_with(store: &Store, sid: &str, home: &Path, clean: Clean) -> Result<Built> {
    let sess = store.session(sid)?;
    if sess.status == "trashed" {
        bail!("session '{}' is in the trash", &sid[..8.min(sid.len())]);
    }
    let view = View::open(store, sid)?;
    let home_str = home.to_string_lossy();
    let cwd = Path::new(&view.cwd);

    let role_entry = |name: &str, spec: &super::def::RoleDef| SnapshotRole {
        role: name.to_owned(),
        agent: spec.agent,
        model: (!spec.model.is_empty()).then(|| spec.model.clone()),
        effort: (!spec.effort.is_empty()).then(|| spec.effort.clone()),
    };
    let mut roles: Vec<SnapshotRole> = Vec::with_capacity(view.def.roles.len());
    if let Some(spec) = view.def.roles.get(COORDINATOR) {
        roles.push(role_entry(COORDINATOR, spec));
    }
    for (name, spec) in &view.def.roles {
        if name == COORDINATOR { continue; }
        roles.push(role_entry(name, spec));
    }

    let finished = view.finished();
    let rests = finished.len() == view.turns.len();
    let mut snap_jobs: BTreeMap<JobId, SnapshotJob> = BTreeMap::new();
    for id in finished.iter().flat_map(|turn| &turn.jobs) {
        if let Some(job) = view.jobs.get(id) { snap_jobs.insert(*id, build_job(&view, job, cwd, &home_str, clean)); }
    }

    // They come from all turns, also from one that is not over.
    let coordinator_open: Vec<String> = db::coordinator_seen(&store.conn, sid)?.filter(|_| rests)
        .map(|seen| seen.coordinator_facts(&mut |line| clean("failed command", line)))
        .unwrap_or_default();

    let (last, before): (i64, String) = store.conn.query_row("SELECT before_item, before_title FROM crews WHERE session_id=?1", [sid],
        |row| Ok((row.get(0)?, row.get(1)?)))?;
    let mut turns = dialog_before(store, sid, last, &home_str)?;
    let teammate = crate::teammate::line_of(&store.session_segments(sid)?);
    let had_dialog = !turns.is_empty() || teammate.is_some();
    for turn in finished {
        let user_msgs: Vec<_> = turn
            .messages
            .iter()
            .filter(|m| !m.dropped && !m.text.trim().is_empty())
            .collect();
        if !user_msgs.is_empty() {
            let text = user_msgs
                .iter()
                .map(|m| m.text.trim_end())
                .collect::<Vec<_>>()
                .join("\n\n");
            turns.push(RemoteSessionTurn {
                role: "user".into(),
                text: shorten_home(&text, &home_str),
                ts: ts_iso(user_msgs[0].at),
            });
        }

        let mut parts: Vec<String> = Vec::new();
        let mut answer_ts: Option<i64> = None;
        if let Some(event) = turn.answer() {
            answer_ts = Some(event.at);
            let mut body = event.text.trim().to_owned();
            if event.kind == Kind::Question
                && let Some(options) = event.payload["options"].as_array()
            {
                for opt in options.iter().filter_map(Value::as_str) {
                    if !body.is_empty() { body.push('\n'); }
                    body.push_str("· ");
                    body.push_str(opt);
                }
            }
            if !body.is_empty() {
                parts.push(body);
            }
        }
        let mut job_lines = Vec::new();
        for job_id in &turn.jobs {
            if let Some(job) = snap_jobs.get(job_id) {
                job_lines.push(job_line(job));
                if answer_ts.is_none()
                    && let Some(vj) = view.jobs.get(job_id)
                {
                    answer_ts = vj.ended.or(vj.started);
                }
            }
        }
        if !job_lines.is_empty() {
            parts.push(job_lines.join("\n"));
        }
        if !parts.is_empty() {
            turns.push(RemoteSessionTurn {
                role: "assistant".into(),
                text: shorten_home(&parts.join("\n\n"), &home_str),
                ts: answer_ts.and_then(ts_iso),
            });
        }
    }

    if !coordinator_open.is_empty() {
        let line = format!("Open: {}", coordinator_open.join("; "));
        if let Some(last) = turns.iter_mut().rev().find(|t| t.role == "assistant") {
            last.text.push_str("\n\n");
            last.text.push_str(&line);
        } else {
            turns.push(RemoteSessionTurn {
                role: "assistant".into(),
                text: line,
                ts: None,
            });
        }
    }

    let title = shorten_home(&shared_title(store, sid, &before, had_dialog, &turns)?, &home_str);
    let user_turns = turns.iter().filter(|t| t.role == "user").count();
    let summary = match teammate {
        Some(from) => shorten_home(&format!("{from} · crew {} ({user_turns} turns)", view.name), &home_str),
        None => shorten_home(&format!("crew {}: {} ({user_turns} turns)", view.name, title), &home_str),
    };
    let agent = view.def.roles.get(COORDINATOR).map_or("", |spec| spec.agent.as_str());
    let last_activity = last_activity(&view, finished);
    let snapshot = Snapshot {
        format: FORMAT,
        name: shorten_home(&view.name, &home_str),
        // Of what is shared: a turn that runs is not.
        state: if rests { view.state } else { State::Idle },
        roles,
        jobs: snap_jobs.into_values().collect(),
        open: coordinator_open,
    };

    Ok(Built {
        title,
        summary,
        agent,
        turns,
        crew: serde_json::to_value(&snapshot)?,
        last_activity,
    })
}

/// Builds and runs Gate 1 (`Firewall`): first on the whole fields of which only a part is shared, so that a cut cannot
/// hide a secret from it, then across title, summary, turns and the `crew` JSON object as they go out.
pub fn scan(
    store: &Store,
    fw: &Firewall,
    sid: &str,
    home: &Path,
    redact: bool,
) -> Result<std::result::Result<Scanned, Vec<String>>> {
    let policy = if redact { ScanPolicy::Redact } else { ScanPolicy::Strict };
    let mut blocked = Vec::new();
    let built = build_with(store, sid, home, &mut |field, text| {
        let report = fw.scan(text, policy);
        if report.findings.is_empty() { return text.to_owned(); }
        if !report.allowed { blocked.extend(report.findings.iter().map(|found| format!("{field}: {}", found.rule))); }
        report.sanitized
    })?;
    let mut redacted_count = 0usize;
    let mut stripped_count = 0usize;

    let scanned_turns = match workspace::scan_session_gate1_detailed(fw, &built.title, &built.summary, &built.turns, redact)? {
        Ok(clean) => {
            redacted_count += clean.redacted_count;
            stripped_count += clean.stripped_count;
            Some(clean)
        }
        Err(findings) => {
            blocked.extend(findings);
            None
        }
    };

    let scanned_crew = frag_privacy::scan_json_strings(&built.crew, "crew", true, &mut |field, text| {
        let rep = fw.scan(text, policy);
        stripped_count += rep.stripped.len();
        redacted_count += rep.findings.len();
        if !rep.allowed {
            for f in &rep.findings {
                if f.masked.is_empty() {
                    blocked.push(format!("{field}: {} (line {})", f.rule, f.line));
                } else {
                    blocked.push(format!("{field}: {} ({}, line {})", f.rule, f.masked, f.line));
                }
            }
        }
        rep.sanitized
    });

    if !blocked.is_empty() {
        return Ok(Err(blocked));
    }
    let clean = scanned_turns.expect("clean when no blocked findings");
    let crew = scanned_crew.ok_or_else(|| anyhow::anyhow!("crew snapshot keys collided after redaction"))?;
    Ok(Ok(Scanned {
        title: clean.title,
        summary: clean.summary,
        agent: built.agent,
        turns: clean.turns,
        crew,
        redacted_count,
        stripped_count,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crew::db::{Entry, Seen};
    use crate::crew::def::CrewDef;
    use crate::crew::flow::{Flow, NewJob};
    use crate::crew::record::Recorder;
    use crate::crew::report::{FailedCommand, Outcome, Report};
    use serde_json::json;

    #[test]
    fn snapshot_redacts_secrets_in_turns_and_crew_and_skips_dropped_messages() {
        let dir = tempfile::tempdir().unwrap();
        let paths = crate::config::Paths::with_home(dir.path());
        paths.ensure().unwrap();
        let proj = dir.path().join("proj");
        std::fs::create_dir_all(&proj).unwrap();
        let store = Store::open_in_memory().unwrap();
        let sid = store.create_session("Secret test", &proj.to_string_lossy(), "frag").unwrap();
        let def = CrewDef::built_in();
        let flow = Flow::new(vec![]);
        let rec = Recorder::open(&proj, &paths, &sid).unwrap();
        db::create(&store.conn, &sid, "default", &def, &flow, &rec).unwrap();

        let dropped = db::event(&store.conn, &sid, Entry::new(Kind::User, "DROPPED_DRAFT")).unwrap();
        db::event(&store.conn, &sid, Entry::new(Kind::NotSent, "DROPPED_DRAFT").parent(dropped)).unwrap();
        let secret = "PRIVATEVALUEabcdefghijklmnopqrst";
        let u = db::event(&store.conn, &sid, Entry::new(Kind::User, &format!("check {}/a.rs", proj.display()))).unwrap();
        let start = db::event(&store.conn, &sid, Entry::new(Kind::Turn, "t").role(COORDINATOR).with(json!({"takes": u}))).unwrap();
        db::event(&store.conn, &sid, Entry::new(Kind::Job, "j").role("executor").job(Some(1))).unwrap();
        db::add_job(&store.conn, &sid, 1, &NewJob { role: "executor".into(), instruction: "j".into(), files: vec![] }).unwrap();
        db::set_job(&store.conn, &sid, 1, JobState::Partial).unwrap();
        let mut seen = Seen::default();
        seen.facts.failed.push(FailedCommand {
            line: format!("curl {}{secret}", "a".repeat(280)), exit: 22, tail: "TAIL_NEVER_SENT".into(),
            cwd: proj.clone(), refused: false, passed_later: None,
        });
        db::set_seen(&store.conn, &sid, 1, &seen).unwrap();
        db::set_report(&store.conn, &sid, 1, &Report {
            status: Outcome::Partial, did: "DID_NEVER_SENT".into(), not_done: vec!["COPIED_OUTPUT_NOT_DONE".into()], why: "COPIED_OUTPUT_WHY".into(), checks: vec![], waits_for: vec![],
        }).unwrap();
        db::event(&store.conn, &sid, Entry::new(Kind::TurnEnd, "").role(COORDINATOR).parent(start)).unwrap();
        db::event(&store.conn, &sid, Entry::new(Kind::Question, "Retry?").role(COORDINATOR).with(json!({"options": ["yes", "no"]}))).unwrap();

        let fw = Firewall::new(frag_privacy::ScanOptions { extra_patterns: vec![frag_privacy::CustomRule { name: "test_value".into(), pattern: secret.into() }], ..Default::default() });
        // Strict mode blocks because the failed command line contains a token.
        assert!(scan(&store, &fw, &sid, dir.path(), false).unwrap().is_err());
        // Redact mode cleans both turns and crew JSON, shortens home, keeps Question options, omits dropped/did/tail.
        let clean = scan(&store, &fw, &sid, dir.path(), true).unwrap().unwrap();
        let all = format!("{:?} {}", clean.turns, clean.crew);
        assert!(!all.contains("PRIVATEVALUE"), "secret leaked: {all}");
        assert!(!all.contains("COPIED_OUTPUT") && all.contains("1 open point") && all.contains("curl"));
        assert!(!all.contains("DROPPED_DRAFT") && !all.contains("TAIL_NEVER_SENT") && !all.contains("DID_NEVER_SENT"));
        assert!(clean.turns[0].text.contains("~/proj/a.rs"));
        assert!(clean.turns[1].text.contains("Retry?") && clean.turns[1].text.contains("· yes"));
        assert!(!is_legacy(&clean.crew));
        assert!(is_legacy(&json!({"format": 1})));
    }
}
