# frag Crew: a session with a team of agents

Date: 2026-12-11 · Status: draft, revision 4 (after the third review) · Branch: `feat/crew`
(from `master` after the v0.8.0 release)

## 0. Summary

Every new frag session is a crew session: a Coordinator and an Executor, plus an optional Planner,
Tester and Reviewer, each with its own agent, model and effort. You pick them in the New session dialog
(`n`), or later in the Roles panel and tab, and you can change them while the session runs. Then
you type what you want in the Chat.

The Coordinator is a small, cheap model (default Claude Haiku 5.5). It reads your message and
decides by its meaning who works: it answers small things itself, sends a clear change straight
to the Executor, and calls the Planner only when the work needs a plan (then the Plan tab
appears). After every change the Tester tries it and the Reviewer reads it; the Coordinator sends
fixes back or reports to you. A role that is unsure asks: the Coordinator answers from what it
knows, or passes the question to you.

Before the session starts you choose how frag tracks changes: **snapshots** (frag keeps private
snapshots of the files the crew works on, in git repos and outside them, with a diff and undo per
task and per file), **git** (a session branch with one commit per accepted task) or **off**.

Everything runs on its own: roles use their agents' automatic permission modes, there are no
approval gates, and a session keeps working in the background like a bg agent today. Every role
conversation is an ordinary frag session, so history, search, memory, shared instructions,
skills, MCP and usage work as they do now. Each role uses its own subagents.

frag no longer opens an agent's native TUI. Transfer between agents goes away, and once the
console works, so does the native launch path.

## 1. Goals and non-goals

Goals
1. Simple start: `n` → title, folder, changes mode, preset, roles → you are in the Chat and type.
2. Agent, model and effort per role, changeable while the session runs. Coordinator and Executor
   are required; Planner, Tester and Reviewer can be off.
3. Built-in presets `default`, `cheap` and `review-only`; you can save your own.
4. The Coordinator routes by meaning; a plan only when the work needs one.
5. Automated by default: no permission prompts, no gates. Read-only roles stay read-only.
6. See and undo every change, also in files outside git, at almost no token cost.
7. One console: tabs 1 Chat, 2 Plan (when there is one), 3 Diff, 4 Roles; on the left Roles,
   Tasks and a Crew overview; the input at the bottom.
8. Runs in the background like bg agents; a notification when it finishes or needs you.
9. Each role uses its own subagents; the console shows them under the role.
10. Remove transfer between agents and the native TUI launch.
11. Non-invasive (SPEC §4): frag homes, launch flags and protocol parameters only. frag writes
    into your repo only in `git` mode, which you choose per session.
12. Roles ask when something is unclear instead of guessing; the Coordinator answers what it
    can, so only real questions reach you.

Non-goals for v1
- Parallel executors.
- Approval gates. You can still say "show me the plan first" or use `/pause`.
- Crews that keep running after frag exits (bg agents do not either; later: a daemon).
- Free agent-to-agent chat. Every handoff goes through the Coordinator and frag: logged and
  budgeted.
- Opening a role in its agent's native TUI.

## 2. Vocabulary

- **Crew session**: a frag session (kind `crew`) with its crew. A normal row in the session list.
- **Crew**: the session's roles, each mapped to agent, model and effort. A **preset** is a saved
  crew.
- **Role**: Coordinator, Planner, Executor, Tester, Reviewer. Prompt in
  `~/.config/frag/roles/<role>.md`.
- **Role session**: one role's native conversation; a frag session (kind `role`, `parent_id` =
  crew session), hidden from the list, shown in tab 4 and found by history search.
- **Task**: one unit of work, from the plan or written by the Coordinator.
- **Question**: a role asks for missing information with `crew_ask`; the Coordinator or you
  answer.
- **Subagent**: a helper a role starts by itself (Claude Agent tool, Codex `codex exec`, Agy if
  it supports them).
- **Changes mode**: `snapshots`, `git` or `off`, chosen per session (§10).
- **Snapshot**: frag's private record of the tracked files before and after a task.
- **Driver**: frag's client for one agent's headless protocol.

## 3. Verified building blocks

Checked 2026-12-11 from `--help` output and the dumped Codex protocol schema, in temporary homes.

| | Claude Code 2.1.345 | Codex app-server (v2 schema) | Agy 1.5.28 |
|---|---|---|---|
| Headless, multi-turn | `-p --input-format stream-json --output-format stream-json --verbose` | `codex app-server`, JSON-RPC on stdio (frag already uses it in `usage.rs`) | `-p --input-format stream-json --output-format stream-json`; `agy acp` (ACP server) |
| Streaming | `--include-partial-messages`, `--replay-user-messages` | `item/agentMessage/delta`, `item/commandExecution/outputDelta`, `turn/diff/updated`, `turn/plan/updated` | stream-json events; ACP `session/update` |
| Approvals `auto` (write roles) | `--permission-mode auto` | thread `sandbox` workspace-write, `approvalPolicy` never | `--mode auto` |
| Approvals `bypass` | `--permission-mode bypassPermissions` | `sandbox` danger-full-access, `approvalPolicy` never | `--dangerously-skip-permissions` |
| Approvals `ask` | `--permission-mode default --permission-prompts host` (frag answers over stdio) | `approvalPolicy` on-request; server requests `item/*/requestApproval` | ACP `session/request_permission`; stream-json: unverified |
| Approvals change during a run | the next turn's `--permission-mode`; a running turn: stream-json `set_permission_mode` control request (unverified) | `approvalPolicy` and `sandboxPolicy` on the next `turn/start` (unverified) | the next launch's `--mode` |
| A role asks | `AskUserQuestion` tool (headless: unverified); frag's `crew_ask` MCP tool | server request `item/tool/requestUserInput`; `crew_ask` | `crew_ask` (native: unverified) |
| Read-only role | `--permission-mode plan` (also `--restricted`) | `sandbox` read-only, `approvalPolicy` never | `--mode plan` |
| Model, effort | `--model`, `--effort` per process; change by resuming with new flags | per thread and per turn (`turn/start` `model`, `effort`) | `--model`, `--effort none..max`; change by resuming |
| Steer, stop | control `interrupt` (unverified) | `turn/steer`, `turn/interrupt` | ACP `session/cancel` |
| Structured output | `--json-schema` | `turn/start` `outputSchema` | `--json-schema` |
| Instructions | `--append-system-prompt(-file)` | thread `developerInstructions`, `baseInstructions` | `--settings` (session only), home overlay |
| Resume | `--resume <id>`, `--fork-session` | `thread/resume`, `thread/fork` | `--conversation <id>`; ACP load unverified |
| File edits | Edit/Write tool inputs; PreToolUse hook through frag's plugin dir | `fileChange` items with the patch | edit events (unverified) |
| Subagents | Agent tool; subagent messages carry `parent_tool_use_id` in stream-json | shared subagents run as `codex exec` per the AGENTS.md section frag renders: one command item; its rollout is ingested and hidden as `subagent` | unverified |
| Extras | `--max-budget-usd`, `--mcp-config`, `--strict-mcp-config`, `--allowedTools` | `review/start` (native review), `item/tool/call` (client-side tools) | `--sandbox` |

Unverified until Phase 0: exact event shapes, Claude control messages on stdin, Agy in
stream-json against ACP, whether headless sessions land in frag's homes and ingest like
interactive ones, two roles of one agent running at once, resuming an interactive session
headless, subagent and file-edit events per agent, native question tools in headless mode, a
permission mode changed during a run.

## 4. Roles and presets

| Role | Job | Access | Required | Default |
|---|---|---|---|---|
| Coordinator | Reads your messages, decides who works, writes short assignments, answers small things itself, reports back | crew tools only, no file tools, no subagents | yes | Claude Haiku 5.5, low |
| Planner | Explores the repo, memory and history; writes the plan with a verify step per task | read-only | no | Claude Opus 5.5, high |
| Executor | Does the work and runs the verification | write | yes | Codex GPT-6.2-Sol, medium |
| Tester | Tries each change: the task's verify step, the test suite and the behaviour (for example the CLI in a temp home); may add a test that shows a failure, never changes product code | write (tests, temp folders) | no | Claude Sonnet 5.5, medium |
| Reviewer | Checks each change against the task; a different vendor than the Executor | read-only | no | Agy Gemini 4 Hydrogen, high |

- Planner off: the Coordinator gives work straight to the Executor. Tester off: the Executor's
  own verify run counts. Reviewer off: no review.
- Built-in presets:

| Preset | Coordinator | Planner | Executor | Tester | Reviewer |
|---|---|---|---|---|---|
| `default` | Claude Haiku 5.5 low | Claude Opus 5.5 high | Codex GPT-6.2-Sol medium | Claude Sonnet 5.5 medium | Agy Gemini 4 Hydrogen high |
| `cheap` | Claude Haiku 5.5 low | off | Codex GPT-6.1-Sol medium | off | Claude Sonnet 5.5 medium |
| `review-only` | Claude Haiku 5.5 low | off | Codex GPT-6.1-Sol low | Codex GPT-6.1-Sol low | Claude Opus 5.5 high |

- `review-only` starts with a review of the current changes: in a git repo the uncommitted
  changes and the branch against its base, elsewhere the files you name. The Tester runs the
  tests on them. The findings land in the Chat and as tasks; the Executor fixes only the ones you
  pick ("oprav 2 a 3", `/fix 2 3`).
- Save the current crew as a preset with `ctrl+s` in New session or in tab 4. Saved presets go
  to `config.toml` under `[crew.presets.<name>]`; one with a built-in name replaces it for you.
  The last choice per role is remembered for the next session.
- Changes while the session runs, in the Roles panel and in tab 4: `a` agent, `m` model, `e`
  effort, `o` on/off (Planner, Tester, Reviewer). Model and effort apply from the role's next
  turn (Codex per turn; Claude and Agy resume the same session with new flags). A new agent gets
  a new role session, started with the crew card and a short digest of the role's earlier work;
  the old role session stays in history.
- Roles are data: prompt files in the shared layer (git-tracked, seeded by frag, editable in
  Settings and from tab 4), defaults in `config.toml`.

## 5. How a session runs

1. You type in the Chat. The message goes to the Coordinator, or to one role when you write
   `@planner`, `@executor` or `@reviewer` (queued while it works; `/steer` sends it into a
   running turn where the agent supports it).
2. The Coordinator decides by meaning:
   - a question about the work or its state: it answers itself;
   - a clear, small change: one task straight to the Executor;
   - a bigger or unclear change: the Planner first (if it is on). Its plan opens tab 2 and fills
     Tasks; then the Executor goes task by task.
3. Before each Executor task frag records the state (§10: a snapshot, or the branch head).
4. After a task with changes the Tester tries it: the task's verify step, the test suite and the
   behaviour (for example the CLI in a temp home). Then the Reviewer reads it: it gets the diff
   stat and the Tester's result and pulls the diff it needs with `crew_diff`. A failure or a
   finding goes back to the Executor through the Coordinator; both count toward 3 tries, then the
   Coordinator asks you. The Tester runs first, so the Reviewer never reads code that fails.
5. At the end the Coordinator writes a short report in the Chat. In `git` mode the Diff tab
   offers merge, keep or discard of the session branch. Commits only in `git` mode or when your
   messages ask for them; never push.
6. Lessons go to memory through the existing capture.

**Questions.** Any role except the Coordinator can ask with `crew_ask(question, options?)`; frag
maps the agents' own question tools (Claude `AskUserQuestion`, Codex `requestUserInput`) to the
same thing. The question goes to the Coordinator first. It answers when your messages, the plan,
the crew card, memory or history settle it; the Chat shows that answer marked "answered without
you". Otherwise it passes the question to you as a card: the row shows `!` and a notification
comes. The asking role ends its turn and gets the answer as its next turn, so no tool call waits
for minutes. The Planner may ask before it writes the plan. At most 3 questions per task; then
the Coordinator decides or asks you once. `[crew] questions = "assume"` turns questions off for
unattended runs: roles write down their assumptions and the report lists them. Scope, deleting,
files outside the tracked roots and anything public are never assumed, in either mode.

At any time: type to the Coordinator or a role, `/pause`, `/resume`, `/stop`, change a role, keep
or undo a task or a file in the Diff tab, or leave with `esc`: the session keeps working in the
background.

On a rate limit the role pauses and the Chat shows a card: wait for the reset, another model, or
another agent for that role.

**Old sessions** (made by a native TUI before crews) stay in the list and in Detail. `enter` on
one opens "Continue as crew": the New session dialog, prefilled, with the Executor set to the
session's agent. The Executor resumes that native session headless (`claude --resume`, Codex
`thread/resume`, `agy --conversation`), so its context carries over without a transfer.

## 6. Architecture

```
 TUI console ─┐                            ┌─ ClaudeDriver  claude -p stream-json
              ├─▶ crew::Engine ───────────▶├─ CodexDriver   codex app-server v2
 CLI frag crew┘   routing, auto review,    ├─ AgyDriver     agy stream-json or acp (spike S3)
                  budgets, change tracking └─ MockDriver    tests
                     │ ▲          │                  │ native sessions in frag's homes
                     ▼ │          ▼                  ▼
              SQLite: crews,   ChangeTracker    existing ingest ▶ role sessions (items, search,
              crew_roles,      snapshots | git  history MCP, memory capture)
              crew_tasks,      | off
              crew_events, crew_inbox
                     ▲
              frag mcp: crew_* tools (env FRAG_CREW, FRAG_ROLE) ◀── agents call them
```

- **Engine** (`src/crew/engine.rs`): one per active crew session, on a worker thread of the TUI
  process (where bg agents run today), talking to the UI over a channel. An event loop, not a
  fixed pipeline: your messages and role results go to the Coordinator; its tool calls start role
  turns; frag adds the deterministic parts (state before a task, review after a task with
  changes, try limit, budgets). Every change goes to SQLite first and the console renders from
  the DB. After a restart frag loads the session, resumes the native role sessions and goes on.
- **Driver trait** (`src/crew/driver/mod.rs`):

```rust
pub trait Driver: Send {
    fn send(&mut self, turn: TurnInput) -> Result<()>;      // text, optional output schema
    fn steer(&mut self, text: &str) -> Result<bool>;        // false: unsupported, engine queues it
    fn interrupt(&mut self) -> Result<()>;
    fn answer(&mut self, id: RequestId, a: Answer) -> Result<()>; // approvals `ask`, questions
    fn set_model(&mut self, model: &str, effort: Option<&str>) -> Result<Applied>; // now or next turn
    fn native_id(&self) -> Option<&str>;
    fn shutdown(self: Box<Self>) -> Result<()>;
}

pub enum DriverEvent {
    Ready { native_id: String, model: String },
    TextDelta(String),
    Message(String),
    ToolStart { id: String, parent: Option<String>, name: String, summary: String },
    ToolEnd { id: String, ok: bool, summary: String },
    SubagentStart { id: String, parent: String, name: String, model: Option<String> },
    SubagentEnd { id: String, tokens: u64, summary: String },
    FileChange { path: String, added: u32, removed: u32, patch: Option<String> },
    Question { id: RequestId, text: String, options: Vec<String> },
    Usage { input: u64, output: u64 },
    RateLimited { resets_at: Option<i64> },
    TurnDone { text: String, structured: Option<serde_json::Value> },
    Exited { code: Option<i32>, error: Option<String> },
}
```

- **Change tracking** (`src/crew/changes.rs`), one implementation per mode (§10):

```rust
pub trait ChangeTracker: Send {
    fn begin_task(&mut self, task: TaskId) -> Result<()>;            // snapshot or branch head
    fn before_edit(&mut self, path: &Path) -> Result<()>;            // a file outside the tracked set
    fn end_task(&mut self, task: TaskId, accepted: bool) -> Result<DiffStat>; // snapshot or commit
    fn diff(&self, task: TaskId, path: Option<&Path>) -> Result<String>;
    fn undo(&mut self, task: TaskId, path: Option<&Path>) -> Result<()>; // after a typed confirmation
}
```

- **Launch.** Each adapter gets `headless_command(&LaunchRequest)`, built from the same
  `Injection` as today's launch (instructions, plugin dir, MCP config, homes, workspace overlay).
  The role prompt is appended to the instructions. Skills and subagents arrive through the shared
  layer as today.
- **Processes.** The runner in `summary.rs` (process group, bounded reads, kill on cancel) moves
  to a neutral module, since memory capture keeps using it after transfer is gone.
- **Crew tools over MCP.** `frag mcp` gets `FRAG_CREW` and `FRAG_ROLE`. A tool call writes a row
  to `crew_inbox`; the engine polls it every 250 ms. No sockets: the DB is the bus, as everywhere
  else in frag.

## 7. Data model (additive migration)

- `sessions`: `kind TEXT NOT NULL DEFAULT 'chat'` (`chat`, `crew`, `role`), `parent_id TEXT`,
  `role TEXT`. Role sessions get the hidden reason `crew-role`. Archive and trash of a crew
  session include its role sessions and its snapshot store.
- `crews(session_id PK, status, preset, roles_json, approvals, changes_mode, tracked_json,
  git_branch, base_ref, budget_json, created_at, updated_at)`
- `crew_roles(session_id, role, agent, model, effort, enabled, role_session_id, status,
  tokens_in, tokens_out, PRIMARY KEY (session_id, role))`
- `crew_tasks(id, session_id, ord, title, details_md, verify_md, status, tries, before_ref,
  after_ref, diff_stat, test_json, review_json)`: refs point into the snapshot store or the
  session branch.
- `crew_events(id, session_id, ts, kind, role, task_id, parent_id, text, payload_json)`: the
  Chat; `parent_id` nests subagent and tool rows under their role turn.
- `crew_inbox(id, session_id, role, kind, payload_json, status, answer_json, answered_by,
  created_at, answered_at)`: crew tool calls, questions and approvals; `answered_by` is
  `coordinator` or `you`.
- Presets live in `config.toml`, not in the DB.

The live DB is at version 8 (v0.8.0). The crew tables go into version 9. Test on a copy of the
live DB first.

## 8. MCP crew tools (by role)

- Coordinator: `crew_run(role, instruction, task?)`, `crew_set_tasks(tasks)`,
  `crew_task(id, status, note)`, `crew_ask_user(question, options)`. Its plain text is its reply
  to you. It sees diff stats through `crew_status`, never diffs.
- Planner: `crew_submit_plan(tasks)`.
- Executor: `crew_done(summary, verification)`.
- Tester: `crew_diff(task, path?)`, `crew_test(result, evidence, failures)`.
- Reviewer: `crew_diff(task, path?)`, `crew_review(verdict, findings)`.
- All roles except the Coordinator: `crew_ask(question, options?)`. The Coordinator answers with
  `crew_answer(question_id, text)` or passes it on with `crew_ask_user(question, options, for)`.
- All roles: `crew_status()`; `history_*` and `memory_*` stay.
- A role that ends its turn without its tool gets one follow-up turn. Codex can use a per-turn
  `outputSchema`; the spikes decide the Claude and Agy fallback.

## 9. Context and prompts

- System prompt of a role: shared instructions (AGENTS.md + agent overlay) + role prompt + crew
  rules (hand off with crew tools; ask with `crew_ask` when the assignment is unclear instead of
  guessing; commit only in `git` mode or when asked; never push).
- **Crew card**, at most about 1.5k tokens: the goal from your messages, tasks with states, the
  current task, last decisions, the changes mode with the tracked roots or the branch (one line),
  the session id for history tools.
- The Coordinator sees digests only (each role result at most a few hundred tokens), never tool
  output or diffs. That keeps Haiku cheap and fast.
- One session per role for the whole crew session. frag starts a fresh one, with the crew card,
  when the context passes about 70% of the window or the role's agent changes.
- The Planner starts with `memory_query` and `history_search` on the topic.
- Tool output never moves between roles. Summaries and diff stats do; details stay reachable
  through `crew_diff` and the history MCP.

## 10. Changes: snapshots, git, off

Chosen per session in the New session dialog. The default comes from `[crew] changes` (default
`snapshots`). The mode is fixed for the session.

**snapshots** (recommended; works in git repos and outside them)
- A private git store per session, `~/.local/share/frag/snapshots/<session>.git`, used with a
  separate work tree: the bare-repo technique people use for dotfiles. Before and after every
  task frag runs `git --git-dir=<store> --work-tree=/ add -A -- <tracked paths>` and commits a
  snapshot. git hashes only files whose size or mtime changed, so a snapshot of a normal repo
  takes milliseconds.
- Agents edit the real files in place. Nothing is copied, and frag writes nothing into your
  folders; your own `.git` is never touched.
- Tracked: the session folder (with its `.gitignore` rules and frag's default excludes:
  `.git/`, `target/`, `node_modules/`, `.venv/`, files over 5 MB), the extra paths you add in the
  dialog (for example `~/.config/hypr`), and every file an agent edits outside them. frag adds
  such a file to the store before it changes: Claude through a PreToolUse hook in frag's plugin
  dir; Codex from the patch in its `fileChange` item, applied in reverse; Agy from its edit events
  (spike S8).
- Big folders (more than 20k files after excludes, for example `~`): frag tracks only the files
  agents edit, and the dialog says so.
- Diff tab: per task and per file, `git diff <before> <after>`. `u` undoes a task or a file:
  frag restores the files from the "before" snapshot after a typed confirmation and records the
  undo as a new snapshot, so an undo can be undone.
- Limit: a shell command that changes files outside the tracked set (for example `sed -i` in
  another folder) is not seen. The crew card names the tracked roots, and the shared `.bak` rule
  stays in force outside them.
- Why not copies in a Work folder: agents would edit copies, so a config would not take effect
  until it is copied back; every prompt would need a path map (tokens on every turn); copying
  back can conflict with other edits. The private store gives the same diff and undo on the real
  files without touching the prompts.
- The store is deleted with the session (trash); `frag doctor` reports its size.

**git** (git repos only; a new branch for every session)
1. Start: the working tree must be clean (otherwise the dialog suggests a commit, or snapshots).
   frag notes your branch (the base, for example `feat/crew`), creates `frag/<slug>` from it and
   checks it out. The base branch does not change.
2. Each task: the agents edit the files on the session branch. A task the Tester and the
   Reviewer accept becomes one commit (subject = task title, trailer `Frag-Session: <id>`, your
   git identity). A try that goes back is not committed; the Executor fixes it first.
3. The Diff tab lists the commits. `u` on a task makes a `git revert` commit after a
   confirmation; history is never rewritten.
4. End: merge into the base (fast-forward: the base gets the commits), keep the branch (for a
   pull request or later), or discard it (typed confirmation): frag checks out the base and
   deletes the branch. Never push.
- If HEAD moves outside frag (you switch branches or commit yourself), the session pauses and
  asks.
- Files outside the repo: listed from edit events, no diff; the `.bak` rule applies. Use
  snapshots when the work touches them.

**off**
- No tracking. The Diff tab lists the files from edit events. The `.bak` rule applies everywhere.

Token cost: `snapshots` and `git` add one line to the crew card and remove the `.bak` steps for
tracked files; the Reviewer pulls only the diff it needs; the Coordinator sees only stats; an
undo is done by frag, not by an agent turn.

**Approvals** (per session, default from `[crew] approvals`): `auto` (default), `bypass`, `ask`;
flags per agent in §3. Read-only roles always use read-only modes. The Coordinator gets no file
tools (Claude `--allowedTools` limited to the crew tools). A question an agent still asks, and
every approval in `ask` mode, shows as a card in the Chat; the list row shows `!`.

You change the mode during the run with `/approvals` (a picker card; `/approvals ask` directly).
It applies from each role's next turn; a running Claude turn may switch at once (stream-json
`set_permission_mode`, spike S10). `bypass` needs a typed confirmation. The header and the Crew
panel show the current mode, and the Chat logs every change.

Also: budgets per session (tokens, minutes), tries per task, stall detection (no events for N
minutes): pause and notify. Crew data stays local; sharing to a team workspace goes through
frag-privacy.

## 11. Subagents

- Every role except the Coordinator gets the shared subagents enabled for its agent
  (`subagent_enabled(name, agent)`), as sessions do today.
- Chat: a subagent run is one line under its role ("▸ Explore · find the search SQL · 9 tools
  · 31k tok"), `enter` expands it. The Roles panel and tab 4 show running subagents. Their tokens
  count to the role and to the budget.
- Claude: nested by `parent_tool_use_id`. Codex: the `codex exec` command item, linked to the
  subagent rollout that ingest hides as `subagent`. Agy: spike S6.
- Optional filter per role (`subagents = [...]`, or `s` in tab 4); how to enforce it per agent is
  spike S6 (Claude `--agents` or permission rules, Codex the rendered section, Agy its own
  config).

## 12. TUI

- **List**: a crew session is a normal row. The Agent column goes (every crew uses several
  agents); a **State** column takes its place: `◐ 2/3 Tester` (running: current task / all and
  the role at work), `! 3/3 question` or `! 2/5 approval` (needs you), `⏸ 2/3 rate limit`,
  `✓ 3/3 done`, `✓ 3/3 merge?` (git: the session branch waits for merge, keep or discard),
  `■ 2/4 stopped`, `native` (an old single-agent session; `enter` continues it as a crew, §5).
  Sorting by State puts the sessions that need you first; narrow screens drop Size, Prompts and
  Folder before State. The `[bg]` badges leave the title. Details (`v`) list the roles where
  Agent was. Role sessions are hidden.
- **New session** (`n`):
  - Title; Folder (✓ git repo · branch · clean, or "not a git repo").
  - Changes: `snapshots` · `git` · `off`, one line of help each; `git` is disabled outside a repo
    or on a dirty tree. With snapshots: "Track also" for extra paths.
  - Approvals: `auto` · `bypass` · `ask`; `/approvals` changes it during the run.
  - Questions: `ask when unclear` · `assume and list the assumptions`.
  - Preset: `default` · `cheap` · `review-only` · your presets.
  - Roles table: agent, model, effort, 5h quota. Coordinator and Executor have no `off`.
  - Keys: `ctrl+s` save the roles as a preset, `enter` start and open the console.
- **Console** (`Screen::Console`):
  - Header: title, status, task progress, time, tokens, approvals mode.
  - Left: Roles (agent badge, model, effort, status, tokens, subagents), Tasks (state, try, diff
    stat), Crew (folder, changes mode, branch or tracked roots, approvals, tokens, time, quota).
  - Tab `1` Chat: the whole session as text: your messages, the Coordinator, every role's
    messages, one line per tool call, subagents nested, `enter` expands. A question shows who
    asked and who answered.
  - Tab `2` Plan: appears when the Planner submits a plan; you change it by typing.
  - Tab `3` Diff: tasks and files with stats; the patch of the selected file; `u` undo (task or
    file), in `git` mode merge, keep or discard at the end.
  - Tab `4` Roles: a table of the five roles (agent, model, effort, access, subagents, context %,
    tokens, state) and, for the selected role: its role session (native id, turns, context %),
    prompt file, enabled subagents, last assignment and result. Keys: `a` `m` `e` `o`, `s`
    subagents, `p` edit the role prompt in `$EDITOR`, `ctrl+s` save the crew as a preset.
  - Input: multi-line, history, `@role` completion and `/` commands (`/pause`, `/resume`,
    `/steer`, `/stop`, `/fix`, `/model`, `/effort`, `/agent`, `/approvals`).
  - Focus: the input or the panel; `tab` switches. Panel keys: `1-4` tabs, `↑↓`, `enter`, `f`
    filter by role, `m` `e` `a` `o` on the selected role, `p` pause, `esc` back to the list
    (keeps running).
  - A question card names the asking role ("Executor asks · via Coordinator") and takes focus
    only while the input is empty.
  - Narrow terminals: roles and tasks collapse into a one-line strip; the input stays.
- **Background**: as bg agents today: `esc` leaves, the State column shows `◐` and `!`, `k` stops a
  session, quitting with running sessions asks to stop them or cancel; optional `notify-send`.
- Opening a finished crew session shows the console with the input to continue.
- **Settings**: a Roles tab (prompts, defaults, presets).

## 13. CLI and config

CLI, mainly for tests and scripts: `frag crew new|ls|show|log [--follow]|pause|resume|stop`.

```toml
[crew]
changes = "snapshots"          # snapshots | git | off
approvals = "auto"             # auto | bypass | ask
test = "auto"                  # auto: the Tester tries every task with changes | off
review = "auto"                # auto: the Reviewer reads every task with changes | off
questions = "ask"              # ask: roles ask when unclear | assume: they note assumptions
max_questions_per_task = 3
max_tries = 3
budget_tokens = 600000
budget_minutes = 120
notify = true
snapshot_max_files = 20000
snapshot_max_file_mb = 5

[crew.roles.coordinator]       # last choice per role, written by frag
agent = "claude"
model = "haiku"
effort = "low"

[crew.roles.executor]
agent = "codex"
model = "gpt-6.2-sol"
effort = "medium"
# subagents = ["Explore"]      # optional; default: every shared subagent enabled for the agent

[crew.presets.hypr]            # saved with ctrl+s; role = "agent:model:effort" or "off"
coordinator = "claude:haiku:low"
planner = "off"
executor = "claude:sonnet:medium"
tester = "off"
reviewer = "off"
```

## 14. Removing transfer and the native TUI

Goes in Phase 1 (transfer):
- `src/transfer.rs`, `src/transfer_run.rs` (prepare, launch, Agy seed), `src/standing.rs`, and
  the transfer part of `src/summary.rs`. Its process runner (`run_prompt`, `Cancelled`) moves to
  a neutral module, because memory capture uses it.
- Adapters: seeded-prompt builders and transfer-only helpers with their tests. `write_native` and
  `NativeWrite` stay and `TransferDoc` becomes `NativeDoc`: opening a shared workspace session
  (`src/workspace.rs`) writes a new native session file through them.
- MCP: `history_transfer` and its seed pages.
- TUI: the Transfer dialog, its progress dialog, the `t` key, the catch-up logic behind Continue
  (`decide_continuation`, `standings`), the transfer preview.
- CLI: the transfer path in `cli.rs`; `AgySeed` in `launch.rs`.
- Config and Settings: `TransferCfg` and its fields (old keys are ignored; doctor warns).
- SPEC, README, AGENTS.md, the frag skill: transfer sections. The hard rule "a transfer writes
  one new native session file" becomes "frag never modifies an existing transcript; it writes a
  new native session file only when you open a shared workspace session".

Goes in Phase 5 (native TUI), once the console has replaced it:
- Launching an agent's TUI from the list, `n` without a crew and `frag resume`: the interactive
  path of `launch.rs` and `cli.rs`.
- The PTY host `bg.rs`, `detach.rs`, the detach key, attach and reattach in the TUI, and the
  `[bg !]` guess from terminal output (crew status comes from structured events).
- `allow_bypass_permissions` (the Claude shift+tab cycle); session approvals replace it.
- The design canvas: transfer and attach artboards marked obsolete.

Stays: `frag login` (the agents' own login flows); parsing and ingest of every session, including
old sessions that moved between agents and their side questions; Detail; search; memory; usage;
workspaces; the shared layer and the homes.

## 15. Implementation phases

Every phase ends with `cargo test --offline` green, clippy at 0, SPEC and PROGRESS updated, a
review, and a usable state. A detailed task plan (writing-plans format) is written per phase
when it starts.

**Phase 0: spikes.** Isolated homes, cheapest models, tiny prompts. Results go to SPEC §8 and
sanitized fixtures to `tests/fixtures/crew/`.
- S1 Claude: two turns over stream-json in `auto`, `plan` and `ask` modes; interrupt; resume with
  a new model and effort; subagent events with `parent_tool_use_id`; session saved in frag's home
  and ingested.
- S2 Codex app-server: `thread/start` with `developerInstructions`, frag MCP, workspace-write and
  `approvalPolicy` never; `turn/start` with `model`, `effort`, `outputSchema`; `turn/steer`,
  `turn/interrupt`; `thread/resume` in a new process; a shared subagent through `codex exec`;
  rollout ingested.
- S3 Agy: stream-json against ACP for auto mode, cancel, model, effort, MCP servers, resume,
  ingest. Pick one.
- S4 Two roles of the same agent at once in one frag home; Claude and Codex in parallel.
- S5 Resume a session made by the native TUI headless, per agent (Continue as crew).
- S6 Subagents: Agy support; how to limit subagents per role for each agent.
- S7 Haiku 5.5 as the Coordinator: routing on 20 sample requests (answer, direct, plan).
- S8 Change tracking: a Claude PreToolUse hook from frag's plugin dir in `-p` mode; reverse-apply
  of Codex `fileChange` patches; Agy edit events; snapshot time on a 20k-file folder.
- S9 Questions: Claude `AskUserQuestion` and Codex `requestUserInput` in headless mode; a role
  that calls `crew_ask` and ends its turn, then gets the answer as its next turn.
- S10 Approvals during a run: each agent picks up a new mode from its next turn; Claude
  `set_permission_mode` inside a running stream-json turn; Codex `approvalPolicy` on `turn/start`.
- Done when: a capability table per agent names the chosen protocol and its fallbacks, S7 routes
  at least 18 of 20 right, and S8 recovers the "before" state of an edited file outside the
  tracked set for Claude and Codex.

**Phase 1: remove transfer** (§14). Its own commits before any crew code.
- Done when: the build, tests and clippy are green, old multi-agent sessions show and resume in
  their last agent, and memory capture still works.

**Phase 2: core without UI.**
- `src/crew/{mod,model,engine,prompts,changes}.rs`, `src/crew/driver/{mod,claude,codex,agy,mock}.rs`.
- Migration (§7), store queries, curation reason `crew-role`, `headless_command` per adapter.
- `frag mcp` crew tools and inbox; role prompts seeded into the shared layer; built-in presets.
- Routing, automatic test and review, questions, change tracking in all three modes, budgets,
  persistence, resume after restart.
- CLI `frag crew new/show/log`.
- Done when: engine tests on MockDriver (routing, test and review loop, questions, try limit,
  crash and resume),
  ChangeTracker tests on temp folders (snapshot, outside file, undo, git branch and revert) and
  parser tests on fixtures pass; a live crew session works in an isolated home.

**Phase 3: console.**
- `src/tui/console.rs`, the New session dialog (changes mode, approvals, presets, roles, save),
  list status, Chat with nested tools and subagents, Plan, Diff (undo, git end actions) and Roles
  tabs, Roles, Tasks and Crew panels, input with `@role` and `/` commands, question card,
  background running, notifications, quit guard, Continue as crew.
- Done when: TUI tests pass at 160x8, 120x30, 60x16, 50x30 and a tmux check with mock crews looks
  right.

**Phase 4: while it runs.**
- Model, effort, agent and on/off changes mid-session; rate-limit handling; subagent filters;
  Settings Roles tab; read-only crew Chat in team workspaces; SPEC section "Crew", README.

**Phase 5: remove the native TUI** (§14), in its own commits.
- Done when: frag starts no interactive agent process except `frag login`, old sessions continue
  as crews, and bg crew sessions behave like bg agents did (list markers, `k`, quit guard).

**Phase 6: later.** Parallel executors, a daemon so crews outlive the TUI, more ACP agents
(Copilot, Gemini CLI, OpenCode), a cost estimate before start, custom roles, per-hunk undo.

The screens are in this repo as `docs/design/crew/` with the later decisions that override them.
The design (canvas "frag TUI", rows "frag Crew") was redrawn for this revision: a live demo of a
whole crew session (https://claude.ai/artifact/5H6Y5LdHMXjjsDQwQsizJj#artboard-CrewDemo, tweak
`changes` = snapshots or git) and 13 screens that are frozen frames of it.

## 16. Testing

- `cargo test` never calls a real agent. MockDriver in process for the engine, recorded fixtures
  for the driver parsers, one process test that replays fixtures through `sh`.
- ChangeTracker tests run the `git` binary on temp folders and a temp store.
- TUI render tests; tmux checks on a copy of the real data with mock crews only.
- Live checks by hand in isolated homes (`CLAUDE_CONFIG_DIR`, `CODEX_HOME`, `HOME` for Agy) on a
  temp repo and a temp config folder, with the cheapest models.
- Migration on a copy of the live DB before the live store.

## 17. Risks and mitigations

- Routing quality of a small Coordinator: a tiny toolset, examples in its prompt, deterministic
  review and try limits in frag, `@role` to bypass it, its model changeable like any role.
- Automation does damage: snapshots or the session branch with undo, read-only roles, budgets,
  bypass only when you choose it, the `.bak` rule outside tracked paths.
- Shell edits outside the tracked set are not seen: the crew card names the tracked roots; add
  paths in the dialog.
- Snapshot cost on big folders: excludes, a file-count limit, a touched-files-only fallback.
- Question ping-pong: the Coordinator answers what it can, 3 questions per task, `assume` mode.
- The Tester changes product code: the snapshot of its turn shows its files; frag flags paths
  outside tests and temp folders to the Coordinator.
- Approvals switched to `bypass` in the middle of a run: typed confirmation; the Chat logs it.
- Protocol churn: drivers behind the trait, fixtures pin the formats, `frag doctor` checks
  capabilities per agent version, each driver has a fallback (Claude `--permission-prompt-tool`,
  Codex `exec --json` with `exec resume`, Agy stream-json or ACP).
- No native TUI: no hands-on takeover. `@role` messages, `/steer`, the Diff undo and Continue as
  crew cover it; Phase 5 comes only after the console has proven itself.
- Quota and cost: one task uses several agents. Cheap Coordinator, presets, budgets, usage per
  role.
- Context growth: digests for the Coordinator, the crew card, fresh role sessions past 70%.
- TUI size (`app.rs` has 4.7k lines): new modules with thin hooks; removing transfer and the PTY
  host shrinks it.

## 18. Decisions

Review 1 (2026-12-11):
- A crew belongs to a session; no separate crew object in the list.
- Roles chosen in New session or in the Roles panel, changeable while running.
- The Coordinator is a cheap router (Haiku 5.5 by default) that plans only when needed.
- Automated by default: no gates, no permission prompts.
- Reviewer, Tasks and the Crew box stay.
- Each role uses its own subagents.
- Transfer between agents is removed.
- Crew sessions run in the background like bg agents.

Review 2 (2026-12-11):
- Tab 1 is called Chat. Tab 4 Roles stays.
- Coordinator and Executor are required; Planner and Reviewer can be off. No `solo` preset.
- frag does not open an agent's native TUI any more; old sessions continue as crews.
- Presets can be saved; built-ins `default`, `cheap`, `review-only`.
- Changes mode per session: `snapshots` (private store, also outside git), `git` (session
  branch), `off`. No worktree, no copies in a Work folder.
- v0.8.0 (team workspaces, bg agents, side questions) is released first; crew work starts on
  `feat/crew` from `master`.

Review 3 (2026-12-11):
- A fifth role, Tester (optional): it tries each change before the Reviewer reads it.
- Roles ask when something is unclear; the Coordinator answers first, then you.
- `git` mode makes a new branch `frag/<slug>` for every session.
- `ask` approvals stay, next to `auto` and `bypass`, and change during the run (`/approvals`).
- The session list: a State column replaces the Agent column.

- The Tester is on in the `default` preset (one more agent run per task).

Open: none.

Review 4 (2026-12-11, during Phase 2b):
- frag is the only way to use the agents. Agents only execute. Sessions, history, memory,
  skills, MCP tools, instructions and settings live in frag and are passed per launch. The
  user's own agent homes are never read for a crew run.
- frag's DB is the source of truth: the engine records every driver event as the session
  transcript. No ingest of native role transcripts.
- No native resume. A role keeps one live agent process while the crew runs. A new process
  (after a frag restart, an agent change, an idle stop, or a crash) starts a fresh native session
  seeded with a compact render of frag's transcript (task card, decisions, a summary and the
  last turns); details stay reachable through `history_*`. Native session files the agents write
  in frag's agent homes are their own business; frag ignores them.
- Opening a shared workspace session no longer writes a native session file: it starts a crew
  seeded from that history (drops N4 exception 1).
- Old sessions stay in frag's DB; continuing one starts a crew seeded from its history.
