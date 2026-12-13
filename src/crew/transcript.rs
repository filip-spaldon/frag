//! A crew role's transcript in frag's DB (Review 4): every driver event of a role turn becomes
//! an item of the role's hidden `crew-role` session, in the tables `history_*` reads, and a new
//! agent process starts from a seed rendered from that transcript.
use super::driver::DriverEvent;
use super::model::Role;
use super::prompts::short;
use crate::model::{AgentKind, now_ms};
use crate::store::{Store, segment_id};
use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::BTreeSet;

/// Tool output kept per tool item.
const OUTPUT_CAP: usize = 8_000;
/// One assistant message never grows past this many bytes.
const MESSAGE_CAP: usize = 100_000;
/// Size budget of a seed, without the assignment that follows it.
pub const SEED_BUDGET: usize = 24 * 1024;
const TURN_CAP: usize = 6_000;
const SUMMARY_LINES: usize = 60;

/// The frag-owned segment of a role session. It has no native file (`transcript_path` empty,
/// `source` = 'crew'): ingest never sees it and trash never moves it.
fn segment(db: &Connection, sid: &str, role: Role) -> Result<Option<String>> {
    let row: Option<(Option<String>, Option<String>, String)> = db.query_row(
        "SELECT r.role_session_id, r.agent, s.cwd FROM crew_roles r JOIN sessions s ON s.id=?1
         WHERE r.session_id=?1 AND r.role=?2", params![sid, role.to_string()],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional()?;
    let Some((Some(session), agent, cwd)) = row else { return Ok(None) };
    if let Some(id) = db.query_row("SELECT id FROM segments WHERE session_id=?1 AND source='crew'", [&session], |r| r.get(0)).optional()? {
        return Ok(Some(id));
    }
    let agent = agent.as_deref().and_then(AgentKind::parse).unwrap_or(AgentKind::Claude);
    let id = segment_id(agent, &format!("crew-{session}"));
    let now = now_ms();
    db.execute("INSERT INTO segments(id,session_id,position,agent,native_id,transcript_path,cwd,title,started_at,last_activity_at,source)
        VALUES(?1,?2,0,?3,?4,'',?5,?6,?7,?7,'crew')", params![id, session, agent.as_str(), format!("crew-{session}"), cwd, role.to_string(), now])?;
    Ok(Some(id))
}

struct Last {
    id: i64,
    kind: String,
    source_ref: String,
    text: String,
}

fn last(db: &Connection, seg: &str) -> Result<Option<Last>> {
    Ok(db.query_row("SELECT id,kind,source_ref,COALESCE(text,'') FROM items WHERE segment_id=?1 ORDER BY ord DESC LIMIT 1",
        [seg], |r| Ok(Last { id: r.get(0)?, kind: r.get(1)?, source_ref: r.get(2)?, text: r.get(3)? })).optional()?)
}

struct Row<'a> {
    kind: &'a str,
    text: Option<&'a str>,
    tool: Option<(&'a str, &'a str, &'a str)>, // call id, name, input
    marker: Option<&'a str>,
    output: Option<(&'a str, bool)>,
    suffix: &'a str,
}

fn push(db: &Connection, seg: &str, key: &str, row: Row<'_>) -> Result<()> {
    let (ord, turn): (i64, i64) = db.query_row("SELECT COALESCE(MAX(ord),-1)+1, COALESCE(MAX(turn),0) FROM items WHERE segment_id=?1",
        [seg], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let starts = row.kind == "user";
    let chars = if row.kind == "tool" { row.marker.map_or(0, |m| m.chars().count()) } else { row.text.map_or(0, |t| t.chars().count()) };
    let io = row.tool.map_or(0, |t| t.2.len()) + row.output.map_or(0, |o| o.0.len());
    db.execute("INSERT INTO items(segment_id,ord,turn,kind,text,tool_name,tool_call_id,marker,tool_input,tool_output,tool_error,chars,io_chars,ts,source_ref)
        VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15)",
        params![seg, ord, turn + starts as i64, row.kind, row.text, row.tool.map(|t| t.1), row.tool.map(|t| t.0), row.marker,
        row.tool.map(|t| t.2), row.output.map(|o| o.0), row.output.map(|o| o.1), chars as i64, io as i64, now_ms(),
        format!("{key}:{ord}{}", row.suffix)])?;
    Ok(())
}

fn marker(db: &Connection, seg: &str, key: &str, text: &str) -> Result<()> {
    push(db, seg, key, Row { kind: "tool", text: None, tool: Some(("", "crew_event", "")), marker: Some(&short(&one_line(text), 300)), output: None, suffix: "" })
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// At most `MESSAGE_CAP` bytes, cut at a character boundary.
fn capped(text: &str) -> &str {
    &text[..text.floor_char_boundary(MESSAGE_CAP)]
}

fn set_text(db: &Connection, item: i64, text: &str, source_ref: &str) -> Result<()> {
    db.execute("UPDATE items SET text=?2, chars=?3, source_ref=?4 WHERE id=?1", params![item, text, text.chars().count() as i64, source_ref])?;
    Ok(())
}

/// The prompt of a turn: a user item, which starts a history turn.
pub fn user(db: &Connection, sid: &str, role: Role, key: &str, text: &str) -> Result<()> {
    let Some(seg) = segment(db, sid, role)? else { return Ok(()) };
    push(db, &seg, key, Row { kind: "user", text: Some(text), tool: None, marker: None, output: None, suffix: "" })?;
    Store::refresh_segment_stats_on(db, &seg)
}

/// Text deltas of one turn, held in memory until something else is recorded.
#[derive(Default)]
pub struct Deltas {
    role: Option<Role>,
    key: String,
    text: String,
    last_message: Option<String>,
}

/// Records an event and returns any complete streamed message for the crew log.
pub fn buffered(db: &Connection, sid: &str, role: Role, key: &str, event: &DriverEvent, buffer: &mut Deltas) -> Result<Option<String>> {
    let previous = if buffer.key != key {
        let previous = flush(db, sid, buffer)?;
        buffer.key = key.to_owned();
        buffer.last_message = None;
        previous
    } else {
        None
    };
    if let DriverEvent::TextDelta(text) = event {
        buffer.role = Some(role);
        if buffer.text.len() < MESSAGE_CAP {
            buffer.text.push_str(text);
            let end = buffer.text.floor_char_boundary(MESSAGE_CAP);
            buffer.text.truncate(end);
        }
        return Ok(previous);
    }
    if matches!(event, DriverEvent::Thinking(_) | DriverEvent::Ready { .. } | DriverEvent::Usage { .. } | DriverEvent::ContextUsage(_) | DriverEvent::Cost { .. }) {
        return Ok(previous);
    }
    let flushed = flush(db, sid, buffer)?;
    record(db, sid, role, key, event)?;
    Ok(flushed.or(previous))
}

/// Writes the buffered deltas to the transcript and returns the message for the crew log.
pub fn flush(db: &Connection, sid: &str, buffer: &mut Deltas) -> Result<Option<String>> {
    let text = std::mem::take(&mut buffer.text);
    if let Some(role) = buffer.role.take() && !text.is_empty() {
        let event = DriverEvent::TextDelta(text);
        record(db, sid, role, &buffer.key, &event)?;
        if let DriverEvent::TextDelta(text) = event {
            return Ok(Some(text));
        }
    }
    Ok(None)
}

impl Deltas {
    pub fn last_message(&self) -> &str { self.last_message.as_deref().unwrap_or_default() }

    /// Prefer complete text and omit a terminal summary that repeats the last message.
    pub fn event_text(&mut self, event: &DriverEvent, streamed: Option<String>) -> Option<String> {
        let text = match event {
            DriverEvent::Message(text) | DriverEvent::TurnDone { text, .. } if !text.trim().is_empty() => {
                let text = short(text, MESSAGE_CAP);
                if matches!(event, DriverEvent::TurnDone { .. }) && streamed.is_none()
                    && self.last_message.as_ref() == Some(&text) {
                    return None;
                }
                Some(text)
            }
            _ => streamed,
        };
        if let Some(text) = &text {
            self.last_message = Some(text.clone());
        }
        text
    }
}

/// Records one driver event of the role's turn `key`.
pub fn record(db: &Connection, sid: &str, role: Role, key: &str, event: &DriverEvent) -> Result<()> {
    let Some(seg) = segment(db, sid, role)? else { return Ok(()) };
    let mine = format!("{key}:");
    let open = |l: &Last| l.kind == "assistant" && l.source_ref.starts_with(&mine);
    match event {
        DriverEvent::Ready { .. } | DriverEvent::Usage { .. } | DriverEvent::ContextUsage(_) | DriverEvent::Cost { .. } => return Ok(()),
        DriverEvent::Thinking(_) => return Ok(()),
        DriverEvent::TextDelta(text) => match last(db, &seg)? {
            // A run of deltas stays one message until something else is recorded.
            Some(l) if open(&l) && l.source_ref.ends_with(":d") => {
                if l.text.len() < MESSAGE_CAP {
                    set_text(db, l.id, capped(&format!("{}{text}", l.text)), &l.source_ref)?;
                }
            }
            _ => push(db, &seg, key, Row { kind: "assistant", text: Some(capped(text)), tool: None, marker: None, output: None, suffix: ":d" })?,
        },
        DriverEvent::Message(text) | DriverEvent::TurnDone { text, .. } => {
            let done = matches!(event, DriverEvent::TurnDone { .. });
            if !text.trim().is_empty() {
                match last(db, &seg)? {
                    // The complete text replaces the deltas it was streamed as.
                    Some(l) if open(&l) && l.source_ref.ends_with(":d") => {
                        set_text(db, l.id, &short(text, MESSAGE_CAP), l.source_ref.trim_end_matches(":d"))?;
                    }
                    Some(l) if done && open(&l) && l.text == *text => {}
                    _ => push(db, &seg, key, Row { kind: "assistant", text: Some(&short(text, MESSAGE_CAP)), tool: None, marker: None, output: None, suffix: "" })?,
                }
            }
        }
        DriverEvent::ToolStart { id, name, summary, .. } => {
            let summary = short(summary, OUTPUT_CAP);
            let mark = short(&one_line(&format!("{name} {summary}")), 200);
            push(db, &seg, key, Row { kind: "tool", text: None, tool: Some((id, name, &summary)), marker: Some(&mark), output: None, suffix: "" })?;
        }
        DriverEvent::ToolOutputDelta { id, text } => {
            let prior = tool_output(db, &seg, id)?.unwrap_or_default();
            if prior.len() < OUTPUT_CAP {
                end(db, &seg, key, id, &format!("{prior}{text}"), false)?;
            }
        }
        DriverEvent::ToolEnd { id, ok, summary } => {
            let prior = tool_output(db, &seg, id)?.filter(|prior| !prior.is_empty() && !summary.contains(prior));
            if let Some(prior) = prior {
                end(db, &seg, key, id, &format!("{prior}\n{summary}"), !ok)?;
            } else {
                end(db, &seg, key, id, summary, !ok)?;
            }
        }
        DriverEvent::SubagentStart { id, parent, name, model } => {
            let mark = format!("subagent {name}{}", model.as_deref().map(|m| format!(" ({m})")).unwrap_or_default());
            push(db, &seg, key, Row { kind: "tool", text: None, tool: Some((id, "subagent", parent)), marker: Some(&mark), output: None, suffix: "" })?;
        }
        DriverEvent::SubagentEnd { id, tokens, summary } => end(db, &seg, key, id, &format!("{summary}\n({tokens} tokens)"), false)?,
        DriverEvent::FileChange { path, added, removed, .. } => marker(db, &seg, key, &format!("file change {path} +{added} -{removed}"))?,
        DriverEvent::Question { text, options, .. } => marker(db, &seg, key, &format!("question: {text} [{}]", options.join(" | ")))?,
        DriverEvent::Permission { description, .. } => marker(db, &seg, key, &format!("permission request: {description}"))?,
        DriverEvent::PermissionCancelled { id } => marker(db, &seg, key, &format!("permission cancelled: {id}"))?,
        DriverEvent::RateLimited { resets_at } => marker(db, &seg, key, &format!("rate limited{}", resets_at.map(|t| format!(" until {t}")).unwrap_or_default()))?,
        DriverEvent::Exited { code, error } => marker(db, &seg, key, &format!("agent exited code {code:?}: {}", error.as_deref().unwrap_or("")))?,
        DriverEvent::ToolCall { name, arguments } => {
            let input = short(&arguments.to_string(), OUTPUT_CAP);
            let mark = short(&one_line(&format!("{name} {input}")), 200);
            push(db, &seg, key, Row { kind: "tool", text: None, tool: Some(("", name, &input)), marker: Some(&mark), output: None, suffix: "" })?;
        }
        DriverEvent::MockWrite { path, .. } => marker(db, &seg, key, &format!("fixture write {path}"))?,
        DriverEvent::SleepMs { .. } => unreachable!(),
    }
    Store::refresh_segment_stats_on(db, &seg)
}

fn tool_output(db: &Connection, seg: &str, id: &str) -> Result<Option<String>> {
    Ok(db.query_row("SELECT tool_output FROM items WHERE segment_id=?1 AND tool_call_id=?2
        AND kind='tool' ORDER BY ord DESC LIMIT 1", params![seg, id], |row| row.get::<_, Option<String>>(0),
    ).optional()?.flatten())
}

fn end(db: &Connection, seg: &str, key: &str, id: &str, summary: &str, error: bool) -> Result<()> {
    let out = short(summary, OUTPUT_CAP);
    let n = db.execute("UPDATE items SET tool_output=?3, tool_error=?4, io_chars=length(COALESCE(tool_input,''))+length(?3)
        WHERE id=(SELECT id FROM items WHERE segment_id=?1 AND tool_call_id=?2 AND kind='tool' ORDER BY ord DESC LIMIT 1)",
        params![seg, id, out, error])?;
    if n == 0 {
        push(db, seg, key, Row { kind: "tool", text: None, tool: Some((id, "tool", "")), marker: Some("tool result"), output: Some((&out, error)), suffix: "" })?;
    }
    Ok(())
}

struct Turn {
    n: i64,
    prompt: String,
    task: Option<i64>,
    lines: Vec<String>,
    reply: String,
    verbatim: String,
}

/// Earlier turns of the role (every turn but `current`), oldest first.
fn turns(db: &Connection, sid: &str, role: Role, seg: &str, current: &str) -> Result<Vec<Turn>> {
    let private: BTreeSet<_> = if role == Role::Coordinator {
        super::db::memory_turns(db, sid)?.into_iter().map(|(_, key)| key).collect()
    } else {
        BTreeSet::new()
    };
    let tasks: Vec<Option<i64>> = db.prepare("SELECT task_id FROM crew_events WHERE session_id=?1 AND kind='turn' AND role=?2 ORDER BY id")?
        .query_map(params![sid, role.to_string()], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    let mut out: Vec<Turn> = Vec::new();
    let mut statement = db.prepare("SELECT turn,kind,text,marker,tool_output,source_ref FROM items WHERE segment_id=?1 ORDER BY ord")?;
    let mut rows = statement.query([seg])?;
    let mine = format!("{current}:");
    while let Some(row) = rows.next()? {
        let (n, kind): (i64, String) = (row.get(0)?, row.get(1)?);
        let (text, marker, output): (Option<String>, Option<String>, Option<String>) = (row.get(2)?, row.get(3)?, row.get(4)?);
        let source_ref: String = row.get(5)?;
        if source_ref.starts_with(&mine)
            || source_ref.split_once(':').is_some_and(|(key, _)| private.contains(key))
        {
            continue;
        }
        if out.last().is_none_or(|t| t.n != n) {
            let task = usize::try_from(n - 1).ok().and_then(|index| tasks.get(index)).copied().flatten();
            out.push(Turn { n, prompt: String::new(), task, lines: Vec::new(), reply: String::new(), verbatim: String::new() });
        }
        let turn = out.last_mut().expect("pushed above");
        match kind.as_str() {
            "user" => turn.prompt = text.unwrap_or_default(),
            "assistant" => {
                let text = text.unwrap_or_default();
                turn.lines.push(format!("Assistant: {text}"));
                turn.reply = text;
            }
            _ => {
                let mut line = format!("Tool: {}", marker.unwrap_or_default());
                if let Some(output) = output.filter(|o| !o.is_empty()) {
                    line.push_str(&format!(" -> {}", short(&one_line(&output), 300)));
                }
                turn.lines.push(line);
            }
        }
    }
    for turn in &mut out {
        let mut text = format!("--- turn {}{} ---\nPrompt: {}", turn.n, task_label(turn.task), short(&turn.prompt, 1_500));
        for line in &turn.lines {
            text.push('\n');
            text.push_str(&short(line, 1_500));
        }
        turn.verbatim = short(&text, TURN_CAP);
    }
    Ok(out)
}

fn task_label(task: Option<i64>) -> String {
    task.map(|t| format!(" (task {t})")).unwrap_or_default()
}

const CARD_CAP: usize = 4_000;
const DECISIONS_CAP: usize = 3_000;
const PARTIAL_CAP: usize = 5_000;
const NOTE_ROOM: usize = 400;

/// What the current turn already recorded (everything after its prompt), newest lines kept.
fn partial(db: &Connection, seg: &str, current: &str, cap: usize) -> Result<Vec<String>> {
    let mut statement = db.prepare("SELECT kind,text,marker,tool_output FROM items WHERE segment_id=?1 AND kind!='user'
        AND substr(source_ref,1,?2)=?3 ORDER BY ord")?;
    let mine = format!("{current}:");
    let mut rows = statement.query(params![seg, mine.len() as i64, mine])?;
    let mut lines = Vec::new();
    while let Some(row) = rows.next()? {
        let kind: String = row.get(0)?;
        let (text, marker, output): (Option<String>, Option<String>, Option<String>) = (row.get(1)?, row.get(2)?, row.get(3)?);
        lines.push(short(&if kind == "assistant" {
            format!("Assistant: {}", text.unwrap_or_default())
        } else {
            let mut line = format!("Tool: {}", marker.unwrap_or_default());
            if let Some(output) = output.filter(|o| !o.is_empty()) {
                line.push_str(&format!(" -> {}", short(&one_line(&output), 300)));
            }
            line
        }, 1_000));
    }
    let mut size = 0;
    let keep = lines.iter().rev().take_while(|l| { size += l.len() + 1; size <= cap }).count();
    Ok(lines.split_off(lines.len() - keep))
}

/// The history of an older single-agent session in frag's DB as plain text, for a crew that
/// continues it (Review 4: no native resume). Newest lines first until `budget` is used; the note
/// at the top names the omitted older lines. `None` when the session has no dialog.
pub fn history_seed(db: &Connection, session: &str, budget: usize) -> Result<Option<String>> {
    let mut statement = db.prepare("SELECT i.kind,i.text,i.marker,i.tool_output FROM items i JOIN segments s ON s.id=i.segment_id
        WHERE s.session_id=?1 ORDER BY s.position,i.ord")?;
    let mut rows = statement.query([session])?;
    let mut lines = Vec::new();
    while let Some(row) = rows.next()? {
        let kind: String = row.get(0)?;
        let (text, marker, output): (Option<String>, Option<String>, Option<String>) = (row.get(1)?, row.get(2)?, row.get(3)?);
        lines.push(match kind.as_str() {
            "user" => format!("User: {}", short(text.as_deref().unwrap_or_default(), 1_500)),
            "assistant" => format!("Assistant: {}", short(text.as_deref().unwrap_or_default(), 1_500)),
            "tool" => {
                let mut line = format!("Tool: {}", marker.unwrap_or_default());
                if let Some(output) = output.filter(|o| !o.is_empty()) {
                    line.push_str(&format!(" -> {}", short(&one_line(&output), 200)));
                }
                short(&line, 400)
            }
            _ => continue,
        });
    }
    if !lines.iter().any(|line| line.starts_with("User:") || line.starts_with("Assistant:")) {
        return Ok(None);
    }
    let mut room = budget.saturating_sub(NOTE_ROOM);
    let kept = lines.iter().rev().take_while(|line| {
        let fits = line.len() < room;
        room = room.saturating_sub(line.len() + 1);
        fits
    }).count();
    let omitted = lines.len() - kept;
    let mut text = String::new();
    if omitted > 0 {
        text.push_str(&format!("({omitted} older lines omitted. Use history_show with session {session} to read them.)\n"));
    }
    text.push_str(&lines[omitted..].join("\n"));
    Ok(Some(text))
}

/// The first message of a new agent process of `role`: the card, decisions, one line per earlier
/// turn, the newest earlier turns verbatim and what the current turn already did, all within
/// `budget` (card and decisions are capped, the oldest lines and turns are dropped first).
/// `None` when the role has nothing earlier. No LLM call: a deterministic render of frag's transcript.
pub fn seed(db: &Connection, sid: &str, role: Role, current: &str, card: &str, decisions: &[String], budget: usize) -> Result<Option<String>> {
    let Some(seg) = segment(db, sid, role)? else { return Ok(None) };
    let earlier = turns(db, sid, role, &seg, current)?;
    let done = partial(db, &seg, current, PARTIAL_CAP.min(budget / 5))?;
    if earlier.is_empty() && done.is_empty() {
        return Ok(None);
    }
    let session: String = db.query_row("SELECT session_id FROM segments WHERE id=?1", [&seg], |r| r.get(0)).context("role session")?;
    let mut head = format!("Context from your earlier work in this crew. frag keeps your transcript; your previous agent session is gone.\n\n{}\n",
        short(card, CARD_CAP.min(budget / 6)));
    if !decisions.is_empty() {
        let mut list = String::new();
        for decision in decisions.iter().rev().take(20) {
            let line = format!("\n- {}", short(decision, 300));
            if list.len() + line.len() > DECISIONS_CAP.min(budget / 8) {
                break;
            }
            list.insert_str(0, &line);
        }
        head.push_str(&format!("\nDecisions so far:{list}\n"));
    }
    if !earlier.is_empty() {
        head.push_str("\nEarlier turns (one line each):");
        // The summary lines take what is left of the head's half of the budget, newest first.
        let mut left = (budget / 2).saturating_sub(head.len() + 80);
        let mut lines = Vec::new();
        for turn in earlier.iter().rev().take(SUMMARY_LINES) {
            let outcome = if turn.reply.is_empty() { "no reply".to_string() } else { short(&one_line(&turn.reply), 160) };
            let line = format!("\nt{}{}: {} -> {outcome}", turn.n, task_label(turn.task), short(&one_line(&turn.prompt), 100));
            if line.len() > left {
                break;
            }
            left -= line.len();
            lines.push(line);
        }
        let skipped = earlier.len() - lines.len();
        if skipped > 0 {
            head.push_str(&format!("\n... {skipped} older turns not listed"));
        }
        lines.iter().rev().for_each(|line| head.push_str(line));
    }
    let mut now = String::new();
    if !done.is_empty() {
        now = format!("\n\nCurrent turn so far. Resumed after an interruption; check the current diff before redoing work:\n{}", done.join("\n"));
    }
    // Whole turns only, newest first, as many as fit; none when the head alone fills the budget.
    let mut room = budget.saturating_sub(head.len() + now.len() + NOTE_ROOM);
    let mut kept = 0;
    for turn in earlier.iter().rev() {
        let need = turn.verbatim.len() + 2;
        if need > room {
            break;
        }
        room -= need;
        kept += 1;
    }
    let omitted = earlier.len() - kept;
    let mut text = head;
    if !earlier.is_empty() {
        text.push_str("\n\nLast turns, verbatim:");
        if omitted > 0 {
            let first = earlier[omitted - 1].n;
            text.push_str(&format!("\n({omitted} older turns omitted here, up to turn {first}. Use history_show with session {session} to read them.)"));
        }
        for turn in &earlier[omitted..] {
            text.push_str("\n\n");
            text.push_str(&turn.verbatim);
        }
    }
    text.push_str(&now);
    Ok(Some(format!("{text}\n\n=== Current assignment ===\n")))
}
