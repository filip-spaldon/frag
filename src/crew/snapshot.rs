//! Read-only team snapshots of a crew (design §8): the conversation as the window shows it,
//! one line per job with role, agent, result, changed files' names and open items, never the
//! roles' full texts, commands' output or diffs.

use super::JobId;
use super::db::{self, JobState, Kind, State};
use super::def::COORDINATOR;
use super::report::flat;
use super::view::{Job, View};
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

fn display_path(path: &Path, cwd: &Path, home: &str) -> String {
    let shown = path
        .strip_prefix(cwd)
        .ok()
        .map(|rel| rel.to_string_lossy().into_owned())
        .filter(|rel| !rel.is_empty())
        .unwrap_or_else(|| shorten_home(&path.to_string_lossy(), home));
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

fn build_job(view: &View, job: &Job, cwd: &Path, home: &str) -> SnapshotJob {
    let agent = view.def.roles.get(&job.job.role).map(|spec| spec.agent);
    let mut files = Vec::new();
    for changed in job.job.seen.facts.changed.iter().filter(|file| file.named) {
        let name = display_path(&changed.path, cwd, home);
        if !name.is_empty() && !files.contains(&name) {
            files.push(name);
        }
    }
    let open = if job.job.dismissed {
        Vec::new()
    } else {
        job.job
            .open_items_without_output()
            .unwrap_or_default()
            .into_iter()
            .map(|item| flat(&shorten_home(&item, home)))
            .collect()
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

/// Builds the read-only team snapshot of a crew directly from SQLite.
pub fn build(store: &Store, sid: &str, home: &Path) -> Result<Built> {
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

    let snap_jobs: BTreeMap<JobId, SnapshotJob> = view
        .jobs
        .iter()
        .map(|(&id, job)| (id, build_job(&view, job, cwd, &home_str)))
        .collect();

    let coordinator_open: Vec<String> = db::coordinator_seen(&store.conn, sid)?
        .map(|seen| seen.coordinator_items_without_output())
        .unwrap_or_default()
        .into_iter()
        .map(|item| flat(&shorten_home(&item, &home_str)))
        .collect();

    let mut turns: Vec<RemoteSessionTurn> = Vec::new();
    for turn in &view.turns {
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

    let title = shorten_home(&view.title, &home_str);
    let user_turns = turns.iter().filter(|t| t.role == "user").count();
    let summary = match crate::teammate::line_of(&store.session_segments(sid)?) {
        Some(from) => shorten_home(&format!("{from} · crew {} ({user_turns} turns)", view.name), &home_str),
        None => shorten_home(&format!("crew {}: {} ({user_turns} turns)", view.name, view.title), &home_str),
    };
    let agent = view.def.roles.get(COORDINATOR).map_or("", |spec| spec.agent.as_str());
    let last_activity: Option<i64> = store.conn.query_row(
        "SELECT COALESCE(MAX(e.ts), (SELECT updated_at FROM crews WHERE session_id=?1))
         FROM crew_events e WHERE e.session_id=?1",
        [sid],
        |r| r.get(0),
    )?;
    let snapshot = Snapshot {
        format: FORMAT,
        name: shorten_home(&view.name, &home_str),
        state: view.state,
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

/// Builds and runs Gate 1 (`Firewall`) across title, summary, turns and the `crew` JSON object.
pub fn scan(
    store: &Store,
    fw: &Firewall,
    sid: &str,
    home: &Path,
    redact: bool,
) -> Result<std::result::Result<Scanned, Vec<String>>> {
    let built = build(store, sid, home)?;
    let policy = if redact { ScanPolicy::Redact } else { ScanPolicy::Strict };
    let mut blocked = Vec::new();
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
        let secret = format!("{}{}", "ghp_", "0123456789abcdefghijklmnopqrstuvwxyz");
        let u = db::event(&store.conn, &sid, Entry::new(Kind::User, &format!("check {}/a.rs", proj.display()))).unwrap();
        db::event(&store.conn, &sid, Entry::new(Kind::Turn, "t").role(COORDINATOR).with(json!({"takes": u}))).unwrap();
        db::event(&store.conn, &sid, Entry::new(Kind::Job, "j").role("executor").job(Some(1))).unwrap();
        db::add_job(&store.conn, &sid, 1, &NewJob { role: "executor".into(), instruction: "j".into(), files: vec![] }).unwrap();
        db::set_job(&store.conn, &sid, 1, JobState::Partial).unwrap();
        let mut seen = Seen::default();
        seen.facts.failed.push(FailedCommand {
            line: format!("curl -H 'Authorization: Bearer {secret}'"), exit: 22, tail: "TAIL_NEVER_SENT".into(),
            cwd: proj.clone(), refused: false, passed_later: None,
        });
        db::set_seen(&store.conn, &sid, 1, &seen).unwrap();
        db::set_report(&store.conn, &sid, 1, &Report {
            status: Outcome::Partial, did: "DID_NEVER_SENT".into(), not_done: vec![], why: "auth".into(), checks: vec![], waits_for: vec![],
        }).unwrap();
        db::event(&store.conn, &sid, Entry::new(Kind::Question, "Retry?").role(COORDINATOR).with(json!({"options": ["yes", "no"]}))).unwrap();

        let fw = workspace::build_firewall(&[], &[]);
        // Strict mode blocks because the failed command line contains a token.
        assert!(scan(&store, &fw, &sid, dir.path(), false).unwrap().is_err());
        // Redact mode cleans both turns and crew JSON, shortens home, keeps Question options, omits dropped/did/tail.
        let clean = scan(&store, &fw, &sid, dir.path(), true).unwrap().unwrap();
        let all = format!("{:?} {}", clean.turns, clean.crew);
        assert!(!all.contains(&secret), "secret leaked: {all}");
        assert!(!all.contains("DROPPED_DRAFT") && !all.contains("TAIL_NEVER_SENT") && !all.contains("DID_NEVER_SENT"));
        assert!(clean.turns[0].text.contains("~/proj/a.rs"));
        assert!(clean.turns[1].text.contains("Retry?") && clean.turns[1].text.contains("· yes"));
        assert!(!is_legacy(&clean.crew));
        assert!(is_legacy(&json!({"format": 1})));
    }
}
