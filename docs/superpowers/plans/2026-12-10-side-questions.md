# Side questions (`/btw`, `/side`) as part of the frag session — design and plan

## Goal
A side question asked inside an agent (Claude `/btw`, Codex `/side`, Agy `/btw`) belongs to the
frag session of the conversation it was asked in. It never shows up as a session of its own.
frag shows it in that session's history (MCP `history_show` / `history_search`, TUI session
detail) at the turn it was asked. Transfers leave it out: every agent keeps side questions out of
the main conversation's context too.

## What each agent stores (verified 2026-12-10, isolated homes; notes and raw samples in
`~/Work/side-questions/<agent>/NOTES.md`)
- **Claude Code 2.1.340 `/btw`**: the answer is never written to disk (in-memory panel only).
  The question is in the home's `history.jsonl`: `{"display":"/btw <question>", "timestamp":<ms>,
  "project":..., "sessionId":<native id>}`. Nothing in the session JSONL.
- **Codex 0.175.0 `/side`**: a separate rollout, created when `/side` opens. `session_meta`
  payload: `thread_source: "tui_side_chat"`, `forked_from_id: <parent native id>`,
  `forked_from_ordinal_exclusive: N`. No parent history copied. Content: developer
  `<side_conversation>…`, optional `<turn_aborted>`, a user message starting
  `Side conversation boundary.`, then ordinary user/assistant `response_item`s (several Q/A
  possible). Closing the side pane moves the file to `archived_sessions/`. The parent rollout
  gets no record.
- **Agy 1.5.27 `/btw`**: a separate conversation DB `conversations/<side-id>.db`, same schema.
  `trajectory_meta.trajectory_type = 22` (normal: 4); `parent_references` has one row whose
  protobuf field 6 is the parent conversation id; steps before the boundary are a byte copy of
  the parent; boundary step `step_type = 101` with field 114.3 `"side_question_boundary"`; then
  user input (14) and planner response (15). One DB per `/btw`. Agy deletes the DB as soon as
  the overlay is dismissed or the agent exits, so frag must read it while it exists.

## Decisions
- Store: new table `side_questions` (migration v8):
  `id TEXT PRIMARY KEY` (`<agent>:<side native id>#<n>`; Claude `claude:<session id>@<ts>`),
  `segment_id TEXT NOT NULL` (parent segment, no FK: the side can be read before the parent),
  `agent TEXT NOT NULL`, `asked_at INTEGER` (ms), `question TEXT NOT NULL`, `answer TEXT`
  (NULL = the agent keeps none), `source TEXT NOT NULL`. Index on `(segment_id, asked_at)`.
  Rows stay when the native file disappears. Re-reading updates the answer (upsert).
- Parse: `SegmentMeta.side_of: Option<String>` (parent native id) and
  `ParseOutput.side: Vec<SideQa>`. Ingest upserts the rows and creates no segment or session.
- Codex discover also walks `archived_sessions/`, returning only side chats (first line has
  `"thread_source":"tui_side_chat"`).
- Agy live capture: while an Agy launch runs (TUI-hosted and CLI), a watcher thread polls the
  conversations dir every 2 s for DBs changed since launch, reads side DBs (read-only), and
  upserts their rows through its own store connection. One last pass when the agent exits.
- Claude: ingest reads frag's Claude home `history.jsonl` incrementally (`ingest_state` offset)
  for `/btw ` prompts; answer NULL, shown as not saved by Claude Code.
- Display: side rows sit after the last turn whose timestamp is at or before `asked_at`.
  `history_show`: `tN btw user: …` / `tN btw agent: …`. `history_search` matches them too.
  TUI session detail shows them in place with a `btw` label.
- A legacy Agy copy can be repaired after migration by inserting its side Q/A under the
  original segment and moving the duplicate session to Trash.
