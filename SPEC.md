# frag — Specification

Status: draft v0.1 · 2026-11-27

## 1. Purpose

frag is a single-binary TUI/CLI that is the source of truth for AI coding-agent sessions.
It creates crews and lets you continue, search, archive and delete sessions from Claude Code,
Codex and Antigravity.
Every agent runs with one shared set of instructions, skills and memory.
Agents run as headless crew roles or directly through `frag <agent>` as a fallback.

## 2. Goals

- **G1** One place to create, continue, search, archive, reopen and delete sessions of all agents.
- **G2** Continue older sessions as crews and keep their full indexed history available,
  including tool details and segments from other agents.
- **G3** One shared layer (instructions, skills, memory) for every agent launched through frag,
  versioned in git.
- **G4** Token-efficient: only what is needed enters the context; the rest is fetched on demand
  with hard caps.
- **G5** Local and private: transcripts never leave the machine and never enter git.
- **G6** Agent-agnostic core: adding an agent means adding an adapter.

## 3. Non-goals (v1)

- Agents other than Claude Code, Codex and Antigravity (the adapter trait keeps the door open: OpenCode,
  Gemini CLI, ...).
- Replacing agent UIs: frag runs the agents headless as crew roles and draws its own console.
  `frag <agent>` runs the agent's own interface directly, and `frag login` runs its login flow.
- Syncing full native transcripts between machines. Team workspaces exchange scanned session
  snapshots (§16.4).
- Running several agents at the same time inside one crew: its roles take turns, one process
  active at once (§16.5).

## 4. Hard requirement: non-invasive

frag must not change how Claude Code or Codex behave, and must not change their settings.

- **N1** frag never creates, edits or deletes agent configuration or global agent state. Protected
  paths include: `~/.claude/settings.json`, `~/.claude/CLAUDE.md`, `~/.claude/skills/`,
  `~/.claude/agents/`, `~/.claude/projects/*/memory/`, `~/.claude.json` (MCP registrations),
  `~/.codex/config.toml`, `~/.codex/hooks.json`, `~/.codex/AGENTS.md`, `~/.codex/skills/`,
  `~/.agents/skills/`. No hooks are installed.
- **N2** Launching `claude` or `codex` directly works exactly as it does without frag.
- **N3** frag injects launch-specific settings through CLI flags, environment variables and the
  agent protocol (§9). Shared settings in frag's private agent homes persist between launches.
- **N4** Agent data is read-only for frag, with one exception: native session files may be
  deleted, only after the user's explicit interactive confirmation (§18). frag never modifies
  or writes an agent transcript, and never writes an agent database (e.g.
  `~/.codex/state_5.sqlite`, `~/.codex/thread_history_1.sqlite`). Opening a shared workspace
  session starts a crew seeded from the session's history in frag's DB (§16.5); no native
  session file is written (Phase 5 task 8).
- **N5** Crew roles use frag's homes and shared settings. The user's own agent configuration
  stays in place. Setup can copy selected settings into frag's homes.
- **N6** `frag doctor --protected` checksums the protected paths before and after a crew run and
  reports any change. It hashes file contents and directory entries (never `.`/`..`, whose mtimes
  change whenever an agent writes into its home). `~/.claude.json` is excluded because Claude
  rewrites it itself on every run; frag still never writes it. Claude also creates
  `~/.claude/projects/<slug>/memory/` itself on the first run in a new cwd; that is not frag.

## 5. Concepts

| Term | Meaning |
|---|---|
| Agent | A coding-agent CLI: `claude`, `codex`. |
| Native session | The agent's own session: a Claude JSONL file, a Codex rollout file. |
| Segment | One native session as known to frag. |
| frag session | Logical session: an ordered chain of segments across agents, e.g. `claude:a1 → codex:b2 → claude:c3`. The unit shown in the TUI. |
| Turn | One user message plus everything the agent did until the next user message. Turn numbers shown to users and agents (`t1..tn`) are session-global, excluding transferred prefixes: the turns of all segments by the time they began (a segment keeps the order of its own turns; items before a segment's first prompt join the turn before them). Segments get continued out of order (a copy that `frag setup --copy sessions` brings up to date, agents taking turns), so turns of different segments can interleave, and a turn brought in later that began earlier shifts the numbers after it. |
| Dialog | User messages and agent text replies only: no tool I/O, no reasoning, no injected context. |
| Marker | One-line summary of a tool call, e.g. `[t58 Bash exit=1] cargo check --workspace`. |
| External session | A native session started outside frag gets its own frag session automatically (`origin = 'external'`, title synced from the segment). `frag attach` / TUI `m` moves its segment into another session; an emptied external session is removed. |

## 6. Architecture

```
            ┌──────────────── frag (single binary) ────────────────┐
  user ───▶ │  TUI / CLI                                            │
            │    │                 │                    │           │
            │  launcher      workspace sync        MCP server       │
            │    │                 │               (frag mcp)       │
            │    └──────── store: SQLite + FTS5 ───────┘            │
            │                      ▲                                │
            │          ingest: rescan + inotify watcher             │
            │                      ▲                                │
            │          adapters:  claude  │  codex                  │
            └──────────────────────┼────────────────────────────────┘
                                   │ read-only
              ~/.claude/projects/**          ~/.codex/sessions/**
```

## 7. Filesystem layout (XDG)

| Path | Content | Git |
|---|---|---|
| `~/.config/frag/` | `config.toml`, `workspaces.local.toml` (0600, gitignored), `AGENTS.md`, `overlays/{claude,codex,agy}.md`, `skills/<name>/SKILL.md`, `agents/claude/*.md`, `memory/` | yes, private remote |
| `~/.local/share/frag/` | `frag.db`, `generated/`, `trash/`, `memory/episodes/`, `quarantine/` (0700 dir / 0600 files), `workspaces/<ws>/`, `env-ws/<ws>/`, `workspaces-state.json`, `session-locks.json` | never |
| `~/.local/state/frag/` | `frag.log` | never |

`~/.local/share/frag/` is created with mode 0700, `frag.db` with 0600. The store uses a dedicated regular file. The data directory and its ancestors can be symlinks. The store, migration backups, launch checks and crew hooks use the resolved directory. Opening another connection preserves process locks.

`generated/` holds per-process artifacts, regenerated when sources change (mtime check when a crew process starts):

- `claude/instructions.md`: `AGENTS.md` + `overlays/claude.md` + the frag tools block
- `claude/` also holds private launch files and temporary crew plugins (§9.1)
- `codex/developer_instructions.md`: `AGENTS.md` + `overlays/codex.md` + the frag tools block +
  subagent catalog (§16)

The frag tools block (`render::FRAG_TOOLS`, ~90 tokens) is built in and goes to every agent: when
the user refers to earlier work, `history_search` with `all_sessions=true` and `history_show`
come before grepping files or backups; facts start with `memory_query`; a note's
`origin_session` opens with `history_show`; `memory_write` saves verified lessons. The MCP
server's `initialize` instructions say the same in one paragraph.

## 8. Agent adapters

```rust
trait Adapter {
    fn kind(&self) -> AgentKind;                                    // Claude | Codex | Agy
    fn discover(&self) -> Result<Vec<PathBuf>>;                     // native transcript files
    fn native_id_from_path(&self, path: &Path) -> Option<String>;
    fn parse(&self, path: &Path, from: u64) -> Result<ParseOutput>; // incremental, tolerant
}
```

The adapter only reads, and frag writes no native session. An agent process runs headless
as a crew role or directly through `frag <agent>`. Each crew driver builds its command from a
`HeadlessRequest` (`src/adapters/mod.rs`: cwd, model, effort, role, approvals and the shared
injection, §9). A role keeps its native session across turns and may resume it in a new process
when compatible (§16.5). The agent owns the native transcript. frag records the same work
through driver events in SQLite and in each role's hidden `crew-role` session. Direct launches
(`frag <agent>`) are indexed like any other native session; native transcripts recorded in
`crew_native_sessions` / `crew_roles` belong to their crew and are skipped by ingest (previously
indexed standalone copies are converted to hidden `crew-role` sessions).
`frag login` runs
the agent's own login flow (§16.2).

Parsers must ignore unknown record types and count them (`frag doctor` reports them), and must
tolerate a partial last line (an agent may be writing it).

**Side questions** (Claude `/btw`, Codex `/side`, Agy `/btw`) belong to the frag session of the
conversation they were asked in. frag keeps them separate from the main conversation. A parser
that reads a side thread sets `SegmentMeta.side_of` (the parent's native id) and fills
`ParseOutput.side` (question, answer, time); ingest stores them in `side_questions` (§13) under
the parent segment and creates no segment. Rows stay when the native file is gone; reading the
thread again updates the answer.

### 8.1 Claude Code

- **Transcripts**: `~/.claude/projects/<slug>/<uuid>.jsonl`. The slug is the cwd with every
  character outside `[A-Za-z0-9]` replaced by `-`.
- The segment folder follows successful `/cd` records and user prompts with a recorded cwd.
  Temporary shell directories in tool traffic do not replace the session folder.
- **Records used**: `user` and `assistant` (`message.content` blocks: `text`, `tool_use`,
  `tool_result`, `thinking`, `image`); `system` with subtype `compact_boundary`; user records
  with `isCompactSummary: true` (plain-text compaction summary); `ai-title`
  (session title). Model and effort come from assistant records (`message.model`, `effort`),
  token usage from `message.usage`.
- **Ignored**: every other record type (`api-request*`, `data-flow-*`, `atis-latch`,
  `session-owner`, `cost-state`, `last-prompt`, `mode`, `queue-operation`, `attachment`,
  `derived-from`, `tools-used`, ...).
- **Sidechains** (`isSidechain: true`, subagents) are stored as tool detail, not dialog.
- **`/btw`** (2.1.340): the answer is never written to disk (an in-memory panel) and the session
  JSONL has no record of it. Only the question is kept, in the home's prompt history
  `history.jsonl` (`{"display":"/btw <question>","timestamp":<ms>,"sessionId":<native id>}`).
  Ingest reads frag's Claude home `history.jsonl` incrementally (its `ingest_state` offset;
  `ingest::sync_claude_btw`) and stores each `/btw` question with answer NULL, id
  `claude:<session id>@<ms>`; frag shows "answer not saved by Claude Code".
- **Thinking blocks** are signed. frag stores the plain thinking text when present.
- **Crew process**: `claude -p --input-format stream-json --output-format stream-json --verbose`
  with `--model`, `--effort`, `--strict-mcp-config`, `--setting-sources ""`, private files for
  `--mcp-config`, `--settings` and `--append-system-prompt-file` (§9.1),
  `--permission-mode`, `--allowedTools mcp__frag` and, per role, `--plugin-dir`, `--tools` and
  `--disallowedTools` (§16.5). The native session id arrives in the `system/init` frame.

### 8.2 Codex

- **Transcripts**: `~/.codex/sessions/YYYY/MM/DD/rollout-<ts>-<uuid>.jsonl`. The rollout is the
  source of truth. `~/.codex/thread_history_1.sqlite` is a derived projection (it tracks
  `next_rollout_byte_offset`) and `~/.codex/state_5.sqlite` is an index. frag does not need them;
  they are read-only if it ever does.
- **Records used**: `session_meta` (`id`, `cwd`, `cli_version`, `context_window`,
  `history_mode`, `source`); `turn_context` (`model`, `effort`, `cwd`); `response_item`
  (`message` user/assistant, `function_call` / `function_call_output`, `custom_tool_call` /
  `custom_tool_call_output`, `reasoning` and `compaction`, which are opaque/encrypted and skipped);
  `event_msg` of type `token_count` (`info.last_token_usage`, `model_context_window`).
- **Injected context to strip from dialog**: `<environment_context>`, `<user_instructions>`,
  AGENTS.md payloads, `base_instructions`.
- **Markers**: the `exec` custom tool carries JavaScript (`tools.exec_command({cmd:"…"})`), so
  extract the `cmd` strings. For `apply_patch`, list the files from `*** Update File:` /
  `*** Add File:` / `*** Delete File:` lines. Otherwise use the first 80 characters.
- **Crew process**: `codex app-server` over stdio in frag's Codex home (§8.4); the role's model,
  effort and instructions go in with `thread/start`, MCP servers as overrides (§9).
  The driver emits tool events for tool items. Function results and subagent lifecycle items
  do not start separate tool events.
- **Instruction size**. The renderer limits the generated Codex instructions to 100 KiB.
  Role instructions travel over app-server stdio.
- **Native write (S2, verified once, no longer used)**: frag wrote a native rollout (top-level
  `ordinal`, `history_mode` `"paginated"`, `item_completed` events) to open a shared workspace
  session in Codex. Phase 5 task 8 removed that path; a shared session now opens as a crew.
- **`/side`** (0.175.0): a separate rollout, created when the side pane opens. Its
  `session_meta` has `thread_source: "tui_side_chat"`, `forked_from_id: <parent id>` and
  `forked_from_ordinal_exclusive`; no parent history is copied. Content: developer
  `<side_conversation>` (and `<turn_aborted>` when the parent turn was running), a user message
  starting `Side conversation boundary.`, then ordinary user/assistant messages (several
  questions possible). Each user message after the boundary is a question (id
  `codex:<side id>#<n>`), the agent replies after it its answer. Closing the pane moves the file
  to `archived_sessions/`. Discovery checks that folder in the canonical and workspace homes,
  caches the header classification and returns only side chats. A rollout without the boundary
  contributes no side turns. The parent rollout gets no record.
  A side chat without `forked_from_id` is skipped like a subagent.
- **Missing rollout (S8, verified)**: resuming a thread whose rollout file is gone fails cleanly
  with "no rollout found for thread id ..."; the index row stays in `state_5.sqlite`.

### 8.3 Google Antigravity CLI (`agy`, 1.5)

- **Home**: frag runs `agy` with `HOME=~/.local/share/frag/env/agy`, so its profile is
  `env/agy/.gemini`. The user's own `~/.gemini` is only read (setup copies); `frag doctor`
  lists it among the protected paths.
- **Transcripts**: one SQLite database per conversation under the profile's conversations
  folder, named `<uuid>.db`. Ingest reads completed chat steps (user and assistant text) from
  frag's own copy or the frag home; the user's original databases are never opened with SQLite,
  because even a read-only connection can touch the `-wal`/`-shm` sidecars. Setup copies a
  closed conversation as plain bytes, refuses one with a non-empty WAL (open in the user's Agy),
  skips it with a warning and copies the rest. Per-conversation title, workspace URIs and the
  internal flag come from the source cache; internal conversations are skipped.
- **Rewind**: Agy reuses step indices after a rewind, so ingest reconciles the conversation
  snapshot by replacing the diverging tail.
- **Crew process**: `agy acp --disable-telemetry` in frag's Agy home (`HOME` set on that child
  only), with model, effort and mode passed as ACP session options (§8.4).
  Clearing an existing model or effort override starts a fresh, seeded session at the next turn.
- **Injection** (`frag render`, §9): rules = `AGENTS.md` + `overlays/agy.md` + the frag tools block +
  a pointer to the shared `memory/MEMORY.md` (for browsing; `memory_query` first), written to `.gemini/AGENTS.md`; skills linked into
  `.gemini/config/skills` (skills Agy installs itself become shared); subagents copied into
  `.gemini/config/agents`; shared MCP servers (no SSE) plus `frag` merged into
  `.gemini/config/mcp_config.json` under a lock, with an ownership record so servers frag
  removed are dropped and Agy's own entries stay; only the portable allowlist
  (`model`, `effort`, `theme`, `pickerGrouping`, `queuedMessages`) syncs between shared
  `agy/settings.json` and `antigravity-cli/settings.json` (changes Agy makes to those keys
  since the last render, such as `/model`, go back to the shared file first; other keys in
  `agy/settings.json` are ignored, and local keys such as `trustedWorkspaces` stay in Agy's
  own home; setup imports only that allowlist from the user's settings).
- **Models**: `agy models` lists one `id<TAB>label` row per model and effort and needs no login.
  frag groups the rows by base id (`gemini-4-hydrogen` with low to xhigh), the id and effort a
  role stores and ACP takes. Agy saves `/model` as a label; frag shows the label until the live
  models (§14) give its id. Nothing is kept in a file.
- **`/btw`** (1.5.27): a separate conversation database `<side id>.db` with the same schema.
  `trajectory_meta.trajectory_type` is 22 (normal: 4); `parent_references` holds one protobuf row
  whose field 6 is the parent conversation id (field 2 the last copied parent step). The steps
  start with a byte copy of the parent's steps, then a boundary step (`step_type` 101 with
  `"side_question_boundary"` in field 114.3), then the question (14) and answer (15); follow-ups
  are further pairs. Only the steps after the boundary are read (id `agy:<side id>#<n>`).
  Agy deletes the database as soon as the overlay is dismissed or the agent exits. frag has no
  Agy side watcher any more (it belonged to the interactive launch, removed in Phase 5): a side
  question is caught only by an index run while its overlay is open. A side database without a
  parent reference is skipped.
- **Login**: `frag login` runs `agy` in frag's home; Agy has no login-status command, so the
  state shows as unknown.

### 8.4 Headless protocol probes for Crew

The probes ran against Claude Code 2.1.345, Codex 0.177.1, and Antigravity 1.5.28 in
disposable homes. `tests/fixtures/crew/` contains sanitized frames for the drivers.

| Adapter | Driver | Verified behavior | Open checks |
|---|---|---|---|
| Claude | Bidirectional `stream-json` with host controls | Local requests for interruption and a permission-mode change are acknowledged. A plain print transcript opens by ID, and an isolated Frag index accepts it. The SDK control channel serves a stub MCP tool to the agent. | Authenticated multi-turn continuity, per-role subagent and question events, and the edit hook on a model-generated edit. |
| Codex | App-server v2 over stdio | A live turn returns JSON conforming to `outputSchema`. A fresh process resumes the same thread. Local probes cover MCP startup, steering, interrupt, a turn-boundary policy change, and Frag ingestion. | Live approval and user-input exchanges, delegation events, and the full add/delete/rename preimage cases. |
| Agy | ACP over stdio, with one-shot stream JSON as a fallback | ACP negotiates a session, streams an agent message and completes a live turn. Print mode returns a streamed result with `--mode plan`. | Effective per-role model, effort and permissions in ACP, resumed conversational context, preimages, and native persistence in the headless driver. |

Claude and Codex both wrote distinct native transcripts during overlapping local starts.
Synthetic Claude pre-tool hook input and a synthetic Codex update patch restored an out-of-root
file byte-for-byte. The first snapshot of 20,000 synthetic files took 0.607 s. The reliable
fallback for changes without a recoverable preimage is to track the affected path before the
turn. Claude Coordinator routing requires at least 18 correct classifications on 20 cases.

## 9. Per-process injection

### 9.1 frag's agent homes

Each agent keeps its login and sessions in a private frag home. Both crew and direct launches
sync the full shared layer. `env::sync` keeps interactive settings and assets available to
`frag <agent>` (§9.2), including hooks, status lines, themes, TUI settings, enabled plugins,
skills, subagents and MCP. Crew drivers trim each role at launch, including on native resume.

| Agent | Home | Crew instructions and MCP |
|---|---|---|
| Claude | `CLAUDE_CONFIG_DIR=~/.local/share/frag/env/claude` | `--append-system-prompt-file`, `--strict-mcp-config`, `--mcp-config` |
| Codex | `CODEX_HOME=~/.local/share/frag/env/codex` | `developerInstructions` and `config.mcp_servers` on `thread/start` or `thread/resume` |
| Agy | `HOME=~/.local/share/frag/env/agy` | First prompt preamble and ACP `mcpServers` on `session/new` or `session/load` |

Claude's home contains shared settings plus `autoMemoryDirectory`, linked skills and themes,
and copies of the shared subagents. Its plugin store contains installs made in frag's home or
copied by setup. Codex and Agy link enabled Claude plugin skills alongside their shared skills.
Codex's home `AGENTS.md` includes the shared rules, overlay and subagent catalog, including
plugin agents. Its config disables native memories. Its hooks come from `codex/hooks.json`.
Agy reads its profile under `.gemini` (§8.3). Sync carries the agent's own changes to shared
settings back key by key, preserves frag-owned keys and adopts locally installed skills.

**Crew startup**

- Claude uses `--setting-sources ""` and a private `--settings` file. It keeps login, environment,
  permissions and memory settings while omitting the status line, theme and user hooks.
  Only the Reviewer enables the installed, enabled `security-guidance` plugin. Other enabled
  plugins contribute only their skills through temporary `--plugin-dir` directories with their
  original namespaces. Their `SessionStart` hooks stay out. The crew plugin exposes shared skills,
  allowed subagents and frag's `PreToolUse` edit hook. The Coordinator has `--tools ""`,
  `--disable-slash-commands`, no plugins and no plugin directories. All roles retain
  `--allowedTools mcp__frag` and host permission handling. Prompts go over stdin. Settings,
  system prompt and MCP files are private (`0600`) and removed when the driver drops.
- Codex threads turn off `features.hooks`, `plugins`, `apps` and `tui_workspace`. The Coordinator
  also sets `features.skip_host_skill_discovery` and disables both multi-agent features. Shared
  rules are delivered once via `$CODEX_HOME/AGENTS.md` (synced before every launch and retained
  across `thread/resume`), while `developerInstructions` carries only the role prompt and, for
  non-Coordinator roles, the subagent scope note.
- Agy runs `acp --disable-telemetry`. Only the Coordinator adds
  `--include-default-customizations=false`. When the caller has no explicit `CARGO_HOME` or
  `RUSTUP_HOME`, the role uses the corresponding existing `.cargo` or `.rustup` directory in
  the caller's home. Each variable is independent. The Agy profile remains isolated; whenever
  its process `HOME` differs from the user's real home, the ACP preamble includes the real
  home and XDG config directory and instructs the role to use absolute paths or explicit
  `HOME`/`XDG_CONFIG_HOME` when running commands against the user's system or config files.

The crew binds `frag mcp --session <id>` to the role session and passes the crew identity
and frag paths to that MCP child. The Coordinator gets only frag among the shared servers.
Direct launches use the full home and unscoped MCP configuration.

### 9.2 Direct fallback

`frag claude`, `frag codex` and `frag agy` run the agent in frag's home from the caller's current
folder. frag forwards all agent arguments in order and replaces itself with the agent, preserving
exit codes and signals. Each agent keeps its own settings, approvals, hooks and plugins, with
frag's shared instructions, skills, subagents, memory and history MCP. No crew hooks or crew
MCP tools are attached. Agy reads its shared rules and MCP settings from its frag home.

Direct launches and `frag login <agent>` skip database setup, migration and backup. Config,
sync or render errors produce one warning and the agent starts with its existing home.
Missing homes or programs require setup or installing/configuring the executable.
For an explicit native resume ID, frag checks for a running crew role through a best-effort
read-only query. An unavailable database never blocks the launch.

Claude gets a private `0600` MCP config file. The next frag start can remove that file once
the agent's PID is gone. Codex and Agy keep shared MCP credentials in private home config files.

## 10. Transcript classification

Parsers keep user prompts and replies separate from injected context. The store keeps
system reminders, hook output, skill bodies and other harness messages outside the main dialog.
A recognized local command wrapper becomes a short `/command args` item. The rules apply to
plain-string content and content blocks. The `[noise].extra_patterns` regexes can classify
additional user-role messages as injected context.

## 11. MCP server (`frag mcp`, stdio)

All outputs are hard-capped (`max_tokens` default 4000, maximum 20000) and carry
`truncated: true` plus a hint for a narrower request when cut; the cap covers the whole reply,
notices included.
`session` defaults to `FRAG_SESSION_ID`. Side questions (§8) sit after the last turn that began
at or before they were asked (turn 0 before the first turn; the last turn when the time is
unknown): `history_show` prints them as `tN btw user: …` / `tN btw agent: …` (Claude:
`[answer not saved by Claude Code]`) inside the same cap, and `history_search` also matches
their question and answer (`<session> tN btw: <snippet>`, same session, workspace and hidden
scoping; when both kinds fill `limit`, side questions take at most half of it).
Search snippets are at most 200 chars and
never come from stored reasoning; unlike local search, they include tool calls and outputs. Turn ranges, turns and offsets
are checked before any arithmetic, so extreme values are errors. `history_sessions` and `history_search` skip hidden sessions (§13, Hidden
sessions) unless the search names a session.
The `memory_*` tools auto-scope from `FRAG_CWD` and `FRAG_AGENT` when `scope` is `"auto"` or
omitted, scrub secrets before writing or indexing, and enforce the same `max_tokens` output cap
(see §16.3).

| Tool | Arguments | Returns |
|---|---|---|
| `history_sessions` | `cwd?`, `query?`, `limit=10` | id, title, agent chain, updated, size |
| `history_search` | `query`, `session?`, `limit=10` | session, turn, kind, snippet ≤ 200 chars; side questions as `btw` |
| `history_show` | `turns` (`"58"` or `"120-140"`), `session?`, `include_tools=true`, `max_tokens` | turn items, side questions, tool outputs truncated to fit |
| `history_tool_output` | `ref` (`"t58#2"`), `offset=0`, `max_tokens` | one tool output, paginated |
| `memory_query` | `query`, `scope="auto"`, `workspace="auto"`, `topic?`, `kind?`, `limit=8`, `include_stale=false`, `include_archive=false`, `max_tokens` | compact ranked hits (`id`, `path`, `workspace`, `kind`, `scope`, `score`, `snippet`) |
| `memory_read` | `id`, `max_tokens` | full note body, metadata, tags, outgoing links and backlinks |
| `memory_write` | `title`, `body`, `kind="fact"`, `scope="project"`, `description?`, `tags?`, `agent?`, `pinned=true`, `supersedes?` | created/updated curated note path and id (secrets redacted) |
| `memory_feedback` | `id`, `signal` (`helpful\|not_helpful\|pin\|unpin\|archive\|restore`) | updated retention/status confirmation |
| `memory_topic` | `topic`, `workspace="auto"`, `max_tokens` | structured topic brief (`rules`, `decisions`, `gotchas`, `procedures`, `facts`) |
| `workspace_sessions` | `workspace?`, `topic?`, `limit=20` | read-only list of cached/remote shared session headers, marked for crew snapshots |
| `workspace_session_read` | `id`, `workspace?`, `turns?`, `max_tokens` | read-only shared turns from cache or remote hub, with crew roles and task statuses for crew snapshots |

## 12. Ingest and sync

- **Startup rescan**: compare inode, size and mtime with `ingest_state`; parse only new bytes.
- **Live**: an inotify watcher on the native roots runs whenever frag runs, including while a
  crew is working.
- **Memory capture** does not run on direct agent exit. It runs from
  `frag memory capture` and `frag watch` idle (§16.3).
- **Direct launch**: frag does not host an agent on a PTY (Phase 5 task 10 removed
  `src/bg.rs`, `src/pty.rs`, `src/detach.rs`, the detach key and `[bg]` rows). Agents run as
  crew roles (§16.5) or through `frag claude|codex|agy [args...]` (§9.2). The TUI and `frag index`
  index the direct agent's native transcript, and history marks sessions that belong to a crew role.
- **Optional `frag watch`**: a long-running watcher (e.g. a user systemd unit) that also indexes
  sessions started directly, syncs the memory index on changes, and runs zero-LLM episode
  capture (plus background LLM extraction if configured) after 5 minutes of session idle. Not
  required.
- **Side questions**: a side thread (§8) is read whole each time it changes (its `ingest_state`
  offset stays 0) and only upserts `side_questions`; Claude's `history.jsonl` is read from its
  offset on every index run.
- **Idempotent**: `UNIQUE(segment_id, source_ref)`, where `source_ref` is the Claude `uuid`, or
  the Codex line number plus payload id.
- No hooks (N1).
- Transcripts whose cwd is under frag's data dir are skipped: they can come from LLM memory capture
  (`claude -p --no-session-persistence` / `codex exec --ephemeral` run there as a safety net).

## 13. Data model

The authoritative schema is `src/store.rs`. Differences from the sketch below: sizes are stored
as characters (`items.chars` for dialog text or marker, `items.io_chars` for tool input+output)
and converted to token estimates with the agent's `chars_per_token`. The `segments` table
caches `title`, `git_branch`, `dialog_chars`, `marker_chars`, `io_chars`, `items_count`, `turns`;
`segments.import_bytes` stores the imported file offset (bytes for JSONL, steps for Agy). The session
origin is `frag | external`. `sessions.named` (v4) marks a title the user gave in frag.
Otherwise newly discovered native titles and explicit renames update the session title: Claude
`custom-title` records, and Codex `thread_name` entries in `session_index.jsonl` (frag's Codex home)
that are not Codex's own name (the first prompt cut short with `…`). A segment first read before
its first prompt (Codex writes its header at launch) takes its title from a later read; native
segments left untitled are filled from their first prompt on the next index run.
Automatically generated titles on workspace imports and legacy transferred segments do not
rename the logical session.
The displayed folder and folder filters use the most recently active segment
with a known folder, falling back to the original session folder.
Store upgrade v5 invalidates Claude ingest offsets so existing folder changes are picked up
on the next scan. Indexed items and native transfer prefix offsets are preserved.
Store upgrade v6 adds the derived memory index tables (`memory_pages`, `memory_tags`,
`memory_projects`, `memory_links`, `memory_access_log`, `memory_capture`, and `memory_fts` with
`porter unicode61` tokenization and diacritic folding; §16.3). All `memory_*` tables are additive
and rebuildable from the Markdown memory files via `frag memory reindex`.
Store upgrade v7 adds the 7 consolidated workspace/sync columns on `sessions` (`workspace`,
`share_mode`, `remote_snap_id`, `remote_version`, `last_synced_item_id`, `sync_status`,
`redact_on_push`), workspace provenance columns (`workspace`, `author`, `confirmations`,
`remote_version`, `verified_at`) on `memory_pages`, `memory_topics`, and `shared_sessions_cache`
for local caching of remote team workspaces (§16.4).
Store upgrade v8 adds `side_questions` (side questions asked with `/btw` or `/side`, §8), its
index and the `side_fts` full-text table; purely additive. Purging a session deletes its side
questions.
The v8 schema still holds legacy data, including the `summaries` table and the
`segments.covers` column. New workspace imports keep the `native` origin and record their
prefix in `import_bytes`. Detail labels them “workspace import”. Legacy transferred segments
keep their origin, source segment and existing labels. Ingest skips both kinds of prefix.

```sql
CREATE TABLE sessions (
  id          TEXT PRIMARY KEY,                       -- ULID
  title       TEXT NOT NULL,
  cwd         TEXT NOT NULL,
  status      TEXT NOT NULL DEFAULT 'active'
              CHECK (status IN ('active','archived','trashed')),
  created_at  INTEGER NOT NULL,
  updated_at  INTEGER NOT NULL,
  trashed_at  INTEGER
);

CREATE TABLE segments (
  id               TEXT PRIMARY KEY,                  -- '<agent>:<native_id>'
  session_id       TEXT REFERENCES sessions(id),      -- NULL = unassigned
  position         INTEGER,
  agent            TEXT NOT NULL,
  native_id        TEXT NOT NULL,
  transcript_path  TEXT NOT NULL,
  cwd              TEXT NOT NULL,
  origin           TEXT NOT NULL CHECK (origin IN ('native','transferred')),
  transferred_from TEXT REFERENCES segments(id),
  import_lines     INTEGER NOT NULL DEFAULT 0,        -- leading lines written by frag; ingest skips them
  model            TEXT,
  effort           TEXT,
  started_at       INTEGER,
  last_activity_at INTEGER,
  context_tokens   INTEGER,                           -- last known context size from usage logs
  UNIQUE (agent, native_id)
);

CREATE TABLE items (
  id           INTEGER PRIMARY KEY,
  segment_id   TEXT NOT NULL REFERENCES segments(id) ON DELETE CASCADE,
  ord          INTEGER NOT NULL,                      -- order within the segment
  turn         INTEGER NOT NULL,                      -- segment-local turn number
  kind         TEXT NOT NULL CHECK (kind IN
               ('user','assistant','tool','compact_summary','injected','reasoning')),
  text         TEXT,
  tool_name    TEXT,
  tool_call_id TEXT,
  marker       TEXT,
  tool_input   TEXT,
  tool_output  TEXT,
  tool_error   INTEGER,
  tokens_est   INTEGER NOT NULL,
  ts           INTEGER,
  source_ref   TEXT NOT NULL,
  UNIQUE (segment_id, source_ref)
);

CREATE TABLE summaries (
  id          INTEGER PRIMARY KEY,
  session_id  TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  upto_item   INTEGER NOT NULL REFERENCES items(id),
  method      TEXT NOT NULL CHECK (method IN ('claude_compact','llm','digest')),
  model       TEXT,
  text        TEXT NOT NULL,
  tokens_est  INTEGER NOT NULL,
  created_at  INTEGER NOT NULL
);

CREATE TABLE launches (                               -- legacy: rows of old interactive launches; no longer written
  id          INTEGER PRIMARY KEY,
  session_id  TEXT NOT NULL REFERENCES sessions(id),
  agent       TEXT NOT NULL,
  cwd         TEXT NOT NULL,
  started_at  INTEGER NOT NULL,
  native_id   TEXT
);

CREATE TABLE ingest_state (
  path    TEXT PRIMARY KEY,
  agent   TEXT NOT NULL,
  inode   INTEGER NOT NULL,
  size    INTEGER NOT NULL,
  offset  INTEGER NOT NULL,
  mtime   INTEGER NOT NULL
);

CREATE VIRTUAL TABLE items_fts USING fts5(
  text, marker, tool_output, content='items', content_rowid='id'
);

CREATE TABLE side_questions (                          -- v8
  id          TEXT PRIMARY KEY,   -- '<agent>:<side id>#<n>'; Claude 'claude:<session id>@<ms>'
  segment_id  TEXT NOT NULL,      -- parent segment; no FK (a side can be read before its parent)
  agent       TEXT NOT NULL,
  asked_at    INTEGER,            -- ms
  question    TEXT NOT NULL,
  answer      TEXT,               -- NULL: unanswered, or the agent keeps none (Claude)
  source      TEXT NOT NULL       -- the native file it was read from
);
CREATE INDEX side_questions_segment ON side_questions(segment_id, asked_at);
CREATE VIRTUAL TABLE side_fts USING fts5(
  question, answer, content='side_questions', content_rowid='rowid'
);
```

### Hidden sessions

The default views hide external sessions that are noise. The rules follow the curation of the
OpenCode import (`~/opencode-work/session-import-pilot/revise_imports.py`) and live in
`src/curation.rs`. `sessions.hidden` holds the reason, in this order:

| Reason | Rule |
|---|---|
| `subagent` | the first user message starts with `You are a subagent spawned by another session` (OpenCode subagents on Claude). Claude `subagents/` transcripts and Codex subagent/guardian rollouts are not ingested at all. |
| `one-shot` | Codex `source: exec`, or Claude `entrypoint: sdk-cli` (`claude -p`) with at most one request. IDE plugins also run as `sdk-cli`, with many requests. |
| `no-task` | no request: only settings commands (`/model`, `/effort`, `/login`, `/resume`, `/help`, ...), greetings, or nothing |
| `smoke-test` | every request matches `^(reply\|respond\|answer) with (exactly\|just)` |
| `no-reply` | no tool call except planning tools (`Skill`, `ToolSearch`, `TaskCreate`, `TaskUpdate`, `ExitPlanMode`, `update_plan`) and no reply longer than 60 characters |
| `copy` | the user messages are a strict prefix of another session's, with the same first agent and cwd (forks, resumed copies) |

For other slash commands the arguments are the request. A session is never hidden when frag
created it (`origin = frag`), when an older release launched it (a `launches` row), or after `reopen`
(`sessions.keep = 1`). Ingest recomputes the per-session reasons for each changed transcript
and the copy rule once per run. Hidden sessions stay in the store: `frag ls --all`,
`frag search --all` and the TUI `hidden` view show them; `frag show` takes
them by id. The fallback title (no Claude `ai-title`) is the first user message with a request.

**Schema versions** (`PRAGMA user_version`): 0/1 is the first release; 2 adds `sessions.hidden`,
`sessions.keep` and `segments.source` (Claude `entrypoint`, Codex `source`). The v2 migration
backs the store up with `VACUUM INTO frag.db.v1-<epoch>.bak`, then drops the items of segments
whose transcript still exists, so the next ingest rebuilds them with the fixed classification.
Segments whose transcript is gone keep their items, because the store may hold the only copy.
Cached summaries refer to item ids and are dropped. 3 adds `segments.covers`, what a transfer
gave its segment: the last item (`ord`) it held of each other segment, recorded by native and
seeded transfers. The v3 migration (backup `frag.db.v2-<epoch>-<pid>.bak`) fills it for earlier
transfers with the items the other segments wrote up to the transfer's start. From a v1 store the
items wait for the next ingest, so those transfers keep no coverage record.

## 14. TUI

**Upgrading from v0.8.0 to v0.10.0-beta.1.** New session guides you through crew setup.
Continue starts a crew from indexed history. Older transfers remain readable, but new transfers
and attaching to a background agent are no longer available. Direct commands (`frag claude`,
`frag codex`, `frag agy`) accept native arguments (§15). Fatal TUI errors list these commands.

**Look.** Rounded panes with the title on the border, key hints with the keys highlighted, the
selected row on a colored bar, dialogs over a dimmed screen. The soft OSC 11 RGB background in `theme::chat_user()`
is the only exception to the 16-color ANSI palette. The terminal theme (Omarchy) sets the colors.
The TUI uses blue for keys and focus,
bright yellow for Claude, bright cyan for Codex, yellow for hidden reasons, bright black for
borders. Palette 0, 7 and 15 are never a text color on the default background (light themes may
set them to the background color); palette 8 and 15 only appear together (selection and chat fallback).
`NO_COLOR` leaves bold, italic and reversed text only. Empty quota cells use ░. With color, fill and track use separate theme styles.

**Mouse.** Click, drag and wheel reporting is on by default. SGR mode 1006 uses button-event tracking (1002) without all-motion tracking (1003). In Settings → Config, `m`
changes `[frag] mouse` immediately. Help explains Shift-drag for text selection on
terminals that support it. Crew help also lists pause and resume.

Clipboard writes use a worker with a two-second helper deadline. Text goes through stdin
to `wl-copy` on Wayland, `xclip` or `xsel` on X11, or `pbcopy` on macOS. Without a helper,
frag sends OSC 52 for up to 48 KiB of UTF-8. In tmux it checks `set-clipboard` and uses
passthrough only when enabled. Control sequences are removed before copying. The status
line reports the character count or a short error and never displays the payload.

- Left-drag selects text within the pane where the press began. Release copies the text
  and reports `Copied N characters` or an error. Drag near a vertical edge to scroll.
  Double-click in text copies a word and triple-click copies the whole logical line.
  Click elsewhere or press Esc to clear the highlight. A changed text map cancels stale
  gestures. Disabling mouse input disables selection. Shift-drag stays with the terminal.
- Chat, Plan, role details, patch contents, request descriptions, session details, list
  titles, search snippets, Help, dialog text and input fields expose logical rows from
  rendering. Copy joins soft wraps, preserves real line breaks and omits gutters, borders,
  prompts and patch signs. Display cells map to grapheme boundaries. A burst of movement
  shares a redraw. Repeated positions do not trigger extra draws.
- Dragging never activates a control. A click requires matching press and release positions.
  Keyboard commands including Ctrl+C and Ctrl+X retain their bindings.
- Click a row to select it and double-click to open it. Tabs and visible footer keys
  use the same commands as the keyboard. For a range, only the printed digits are
  clickable. Question and branch prompts show the available shortcut range.
- A dialog captures input. Settings reserves room for the active prompt above the
  footer. The Attach picker accounts for wrapped hints and keeps the selected row visible.
- In the console the wheel scrolls the pane under the pointer. Click Chat and Plan
  headings to fold or expand them. Click a file in Diff, a role, or a request choice
  to select it. Text clicks use grapheme positions from the rendered line, including
  wrapped messages and horizontally scrolled fields.
- A press and release must match the same control and request. A changed card cancels
  a held click. A second click cannot answer a new card. Typed confirmations still
  require text.
- Suspension, editor handoff and TUI exit release the terminal. The OSC probe runs
  before capture and skips queued mouse reports. Ctrl+Z suspends the foreground job under shell job control,
  unless rebound or being captured in Settings. A standalone launch stays responsive.
  While a crew is starting or running in this window, frag asks you to pause it first.
  Returning to the TUI restores the configured mode.

**Text fields.** All text inputs share the terminal's block cursor. Left and Right move by
grapheme; Ctrl+Left/Right and Alt+B/F move by word. Home and End go to the ends of the
logical line. Ctrl+W and Alt+Backspace delete back one word, Ctrl+U deletes to the start,
and Delete removes the next grapheme. Bracketed paste inserts at the cursor. Single-line
fields scroll horizontally; Answer, Command and Message wrap at display-cell boundaries
and scroll to keep the cursor visible. Screen actions take precedence over editing keys.

**Session list** (start screen). Tabs with counts under the current filter: Active / Archived /
Hidden / Trash (`A`/`tab` cycles). Columns: Session (title), Agent (the agents the session lives
in, each once: `CL` for Claude, `CX` for Codex, `AG` for Agy), Folder (up to 48 columns,
shortened from the left), Turns (user prompts), Tokens (estimated size of dialog and tool
markers, shown as `22k` or `<1k`; a crew row counts your messages and the size of its Chat, not
the tokens its agents used, which the console header shows), Last active (`just now`,
`5 min ago`, `3 h ago`, `yesterday`, `4 days ago`, then a date). `s` sorts by the next column
(text A to Z; prompts, size and time the largest or newest first), `S` reverses; the sorted
column carries `▲` / `▼`, after its name or before it in the number columns. Every column keeps
room for the arrow, so no name moves or gets cut. Default: Last active, newest first. The Hidden view adds
"Hidden because" (subagent, one-shot run, no task, no reply, test prompt, shorter copy), and `r`
shows a hidden session for good.

| Key | Action |
|---|---|
| `↑↓` / `jk` | move |
| `enter` | crew row: open its console (the key line says Open); native session: continue as a new crew seeded from its frag history (the old session stays unchanged) |
| `k` | crew row hosted here: stop the crew (confirmation); other rows: move up |
| `w` | switch active workspace (`Personal` / remote workspaces, process-local) |
| `p` | share private session / recover secret-blocked session sync |
| `n` | new crew (the crew dialog; in a team workspace it only says crews live in Personal) |
| `e` | rename session |
| `/` | live full-text search (isolated to active workspace; includes unpulled `[remote]` hits) |
| `f` | filter: all / Claude / Codex / this folder |
| `s` / `S` | sort by the next column / reverse |
| `v` | detail (or read-only remote preview with `f` fork) |
| `a` / `r` | archive / reopen |
| `d` | delete (confirmation) |
| `m` | move a segment into another session |
| `R` | re-index native transcripts (and sync active remote workspace) |
| `?` / `q` | help / quit |

**Crew in the list and console.** Crew rows, the New crew dialog, the console, the quit guard,
notifications and the mock fixture mode are in section 16.5.

**Workspaces (`w`, `p`, `R`).** Workspace selection (`App::workspace`) is strictly process-local
and never written to `config.toml`, so concurrent terminals stay isolated. When remote workspaces
are configured, the top bar shows `[Personal]` `[<ws>]` pills after `◆ frag` (narrow terminals
collapse unselected workspace pills first, keeping the active pill visible). Switching to a remote
workspace `W` merges local sessions where `sessions.workspace = W` (with live lock state) and
unpulled `shared_sessions_cache` snapshots under `SESSION` (with `[secret blocked]` / `[conflict]`
badges), `MODE` (`rw` / `ro` / `priv` / `rw·srv` / `ro·srv`), `LOCK` (`@actor` / `—`), `AGENT`, and
`LAST ACTIVE`. `NewForm` (`n`) inside `W` defaults to `Shared (rw)` on `rw`/`admin` workspaces
(cycling `Shared (rw)` -> `Shared (ro)` -> `Private`) and locks on `Private` (`ro token: private
only`) on `ro` workspaces. Pressing `Enter` on a linked `rw` session runs
`pull_or_fast_forward_session` (fast-forward if clean, read-only detail with `locked by @<actor>
— read-only` if contended, or `Dialog::Divergence` offering `Pull latest remote & archive local` vs
`Keep local as private fork`); `Enter` on an unpulled `rw` remote session opens `Dialog::PullRemote`
(or a read-only preview with `f` private fork when `ro`, locked, or on an `ro` token). Pressing `p`
on a `secret_blocked` session opens Decision 2A recovery (`Enable redact-on-push & retry sync` or
`Downgrade session to private`), and `p` on a `private` session opens `Dialog::ShareSession` with
live Gate 1 pre-flight scanning. `/` search obeys Decision 1A workspace isolation (`Personal` sees
only `Personal`; `W` searches `W` local sessions plus unpulled `shared_sessions_cache` hits marked
`[remote]`). `R` inside `W` re-indexes local transcripts and runs workspace sync (`syncing workspace…`).

**Open sessions.** A logical session can run in one frag window per local profile, across
Personal and team workspaces. The session list marks it `[open]`. Continue refuses a second
open. A workspace snapshot also has a local reservation held from pull and
server lease acquisition until the crew is seeded or the open is cancelled. Closing an idle frag window cannot
release another window's lease. Read-only history remains available.

**Running crews.** `q` or `ctrl+c` with crews running opens a dialog: `k` pauses them all (each
keeps its state and resumes from the list), waits for them and quits; `n` or `esc` cancels; a
second `ctrl+c` while pausing quits within 3 s, a third at once. `k` (key action `stop`,
rebindable) on a crew row hosted in this window stops that crew after a confirm; on any other row
it keeps moving up (or scrolling). The list marks crews in the State column.

**Continue** (`enter`) continues the session as a new crew seeded from its history in frag's
DB (§16.5); the old session and its native files are only read. Older segments stay available
in history and Detail, including transfers created by previous releases.

**Small terminals** (a terminal docked as a strip, e.g. in an IDE): below 16 rows the screen
drops its spacing (no gap under the tabs, panes keep only their top border with the row range
on it, no rule under the column names, no column names in search). Dialogs wrap long text
instead of cutting it; when a dialog is taller than the screen, its blank lines go first, then
its top padding, then lines from the end of its body, and the keys line always stays.
On narrow screens the Detail overview shows one label and value per line.

**Search** (`/`): live full-text search over the newest 200 matches, in user messages and agent
replies only (not tool calls, their outputs, reasoning or injected context). Matches are grouped by
session: the most recently active session first, and inside a session the newest match first. A
group header shows the title, the agents, the folder, the number of matches and the last
activity; a match shows the prompt number, the time, who wrote it (You, Claude,
Codex, `▸ tool`) and the snippet with the match highlighted. `enter` continues the match's session as a crew. `tab` opens Detail at that prompt.

**Detail**: Overview (agents, folder, status, last active, prompts, start, dialog size, tool I/O),
Segments (agent, model, effort, prompts, started as a native session or a transfer from another
segment) and the Conversation: a head per speaker with the prompt number and the time, tool calls
as `▸ Name args`, and a rule where the session continues in another segment. Side questions
(`/btw`, `/side`, §8) sit after the turn they were asked in: a head with a `btw` label (accent,
bold italic), the agent and the time, the question in bold, then the answer, or "answer not saved
by Claude Code" / "no answer recorded" in the rule color. `o` toggles tool outputs, `e` renames
the session. On short terminals the conversation keeps the space.

**Small screens.** The key line drops the least important keys first (`enter` and `q` always
stay); `? Keys` sits at the top right on every width, so the key line does not repeat it. The top
line drops words, then the inactive tabs. The session list drops Tokens, Turns and Agent before
Folder and keeps the sorted column. This leaves room for the title and path.

**New crew** (`n`, Personal only; in a team workspace it only says crews live in Personal): the
crew dialog asks for the folder (default: current dir; `~` expands), changes mode, approvals and
preset (§16.5). The folder must exist; a missing one is refused with "folder does not exist".

**Rename session** (`e` in the list or detail view, or `frag rename`): updates the session title in
frag's store and marks it named (`sessions.named = 1`) so transcript sync does not overwrite it,
leaving native transcript files untouched. `ctrl+u` clears the input field in the TUI dialog.

**Usage & quotas** (`u`, or `frag usage`): standalone modal with `Overview` and per-agent tabs
(`Claude`, `Codex`, `Agy`). Displays live subscription quotas fetched directly from each agent's
frag-isolated home (`env/claude` OAuth API — reading `.credentials.json` or, on macOS, the
`CLAUDE_CONFIG_DIR`-scoped login Keychain entry — `env/codex` `app-server` RPC, `env/agy`
`agy -p /usage`), alongside instant offline stats from `frag.db` (today/7d/all-time tokens,
sessions, prompts, 7-day sparkline/bars, top models).
On a locally expired Claude OAuth token or an HTTP 401, frag gives the configured Claude CLI
a chance to renew its own login, at most once in 15 minutes for the same login. The background
probe sends only stream-JSON `initialize`, with session persistence disabled and a deadline.
It shares a lock with Claude's catalog probe. frag rereads the login and retries the quota
request once if the token is usable. If auth is still expired, it shows `frag login claude`.

**Live data** (`src/live.rs`): one service in the TUI process owns the quotas and the model catalogs
of the enabled agents, in memory only. Nothing is cached in a file (`usage-cache.json` and
Agy's `frag-models.tsv` from earlier versions are removed at start without following symlinks).
The TUI's tick tells it which agents are needed by the open console (the agents of its roles, or
every agent while its picker is open), the New session dialog, a role picker in Settings and the
open Usage tab. Every enabled agent is asked for its quota once at the start. After that it is asked only while
one of these screens needs it, and at most once in 5 minutes for the whole TUI process, one request per
agent at a time. Opening a screen or a picker asks no earlier, and neither does a window reset.
After a failure the wait is 5, then 10, then 15 minutes. `r` ends this back-off, but not the 5 minutes
between two requests. A `Retry-After` of the Claude endpoint's 429 is honored, between 5 and 30
minutes, also after `r`. A failed request keeps the last live windows with their age until their own
reset times (30 minutes for a window without one); then the window is `unavailable` with the
reason. Running roles renew individual windows at once through Codex `account/rateLimits/updated`
and Claude `rate_limit_event` pushes, which leave the poll schedule intact. The age of a value is
always visible: `now`, `40s`, `4m`.

The Crew pane shows the 5h and 7d windows of every agent an enabled role uses, the agent pickers and
the New session role table those of every enabled agent, and the model picker those of its agent. If an
agent reports more general windows, the two fullest are shown. In the Crew pane Agy always has three
slots in order, `5h`, `7d`, `3P 7d`. Missing or expired values say `unavailable`. An untouched weekly
third-party bucket shows 0%. The compact pane wraps between slots as needed. The narrow console shows
them below the task summary. On short screens the overview puts all three inline with Tasks when
they fit. Otherwise it reserves wrapped rows for them, dropping the role summary first and then
the task summary if needed to leave space for tabs, content and input. Below 14 rows, open cards
and pickers keep their height and show quotas only if they fit inline. The focused Roles panel
omits these quotas at that height. Below eight rows the console omits the summary.
In pickers and New session, Agy keeps its fullest own window and up to two active third-party
windows when present. Elsewhere missing
windows are omitted and other model-family windows appear only in Usage.
The bars look like those of the Usage view. A percentage is yellow from 75 and red
from 90. The Crew pane has a line per window when the column has room, else a line per agent:
`CL 5h █░░░  33% 2h10m  7d ███░  66% Wed  4m` (used, reset, age of the oldest value in the
line). A line that does not fit drops the bars, then the reset times, then the less used window
(except for the three fixed Agy slots), never a part of a value.

Model catalogs load when needed and refresh every 60 s while viewed. A failed refresh immediately
makes the catalog unavailable, with the reason and `r` to retry. Picker acceptance checks the
current catalog for the selected model and effort. The probes use Claude's
`initialize` answer, Codex app-server `model/list` (hidden models skipped), and `agy models`
(the default comes from Agy's settings). They run in frag's agent homes and an empty temporary
folder without a model turn. Short agent and curl queries use a deadline and drain both output
pipes while running. Total stdout is capped at 8 MiB, and only the last 64 KiB of stderr is
retained. A stdout overflow stops the query. frag stops the process group it created before
reaping the child. Curl ignores its default configuration and reads bearer headers from stdin. Agy's usage and catalog
commands clear inherited Antigravity profile-directory overrides.

**Custom keybindings** (`[keys]` in `config.toml`, editable in Settings -> `Keys` tab): every main
list action can be rebound interactively (`enter` captures the next key, rejects duplicates, `x`
resets to default) and takes effect immediately across dispatch, footer hints, and the Help modal.

Old `[keys] detach` and `[agents.<agent>] allow_bypass_permissions` entries are ignored without
error; `frag doctor` warns once that they can be removed.

## 15. CLI

```
frag                                   # TUI
frag crew ...                          # crews (§16.5)
frag crew ls [--all] [--json]          # crews, newest first; --all: also archived
frag crew log <id> [--follow]          # event rows as JSON lines; --follow until the crew stops
frag crew run-tasks <id> <n>...        # run proposed tasks by number (the console's /fix 2 3)
frag login [agent]                     # the agent's own login flow in frag's home
frag claude|codex|agy [args...]         # the agent's own command in frag's home (§9.2)
frag setup [--agents A,B] [--copy items] [--yes]  # choose agents, copy from your own agents
frag watch                             # keep the index live, capture memory after idle
frag ls [--agent A] [--cwd DIR] [--workspace WS|all] [--all] [--json]
                                       # --all: also archived and hidden sessions
frag search <query> [--session S] [--all] [--json] # dialog only; --all: also hidden sessions
frag show <session> [--turns 1-20] [--tools]
frag archive <session> | frag reopen <session>
frag rename <session> <title...>       # set session title in frag (sets named=1)
frag rm <session> [--native]           # to trash; --native also moves native files (interactive confirmation)
frag attach <segment> <session>
frag index [--full]                    # rescan native transcripts
frag usage [agent] [--json]            # live subscription quotas + local frag.db stats
frag memory {search|ls|show|publish|topics|topic|capture|consolidate|sweep|reindex|stats}
                                       # shared memory search, team publish, capture, decay & index
frag workspace {ls|join|sync|rm|assets|instructions|skill}
                                       # manage remote team workspaces, instructions & skills
frag session {share|ls|pull|lock|unlock|push}
                                       # share & collaborate on sessions across a team workspace
frag session share <id> --workspace W [--mode ro|rw] [--include-tools] [--diffs] [--redact] [--dry-run]
                                       # crews default to ro and support opt-in recorded task diffs
frag session push <snapshot> --workspace W --session <original-crew> [--redact]
                                       # owner/admin refresh of an existing crew snapshot
frag server init [--dir D] [--external-pg]
                                       # generate docker-compose.yml and 0600 .env for frag-server
frag mcp                               # MCP server (stdio), spawned by crew role processes
frag render                            # regenerate generated/
frag doctor [--protected]              # versions, unknown records, arg sizes, protected-path checksums
```

`frag doctor` also has a `crew:` part. For each enabled agent it compares the installed
`--version` with the version the headless protocol was probed with (§8.4: Claude Code 2.1.345,
Codex 0.177.1, Antigravity 1.5.28) and prints `ok`, `untested-newer` or `too-old` with the
protocol parts that may break. It only reads `--version` and never starts an agent session. It
reports the crew snapshot stores (`<data>/snapshots/*.git`): count, total size and the three
largest.

## 16. Shared layer

- Lives in `~/.config/frag/` (git, private remote): `AGENTS.md` (shared rules), `overlays/`,
  `skills/`, `agents/claude/`, `memory/`.
- **Skill scope**: `[skills.<name>] agents = ["claude", "codex"]`. Example: the `caveman*` skills
  are Codex-only, because Claude already gets them from the caveman plugin.
- **Role skills**. Codex and Agy use the skills linked into their homes. Claude roles get
  shared and plugin skills through temporary plugins (§9.1). The Coordinator skips skills.
- **Claude memory**: Claude's native auto-memory is pointed at `~/.config/frag/memory` per launch
  via `autoMemoryDirectory` (spike S4). **Codex memory**: native memories are off per launch; the
  memory section in `AGENTS.md` tells it to read the `MEMORY.md` index.
- frag never touches `~/.claude/CLAUDE.md` or Claude project memories. If the shared `AGENTS.md`
  should be the only rule source, trimming `CLAUDE.md` is the user's own manual step.

### 16.1 Settings (`,` in the TUI)

Tabs: Instructions (`AGENTS.md`, `overlays/claude.md`, `overlays/codex.md`, `overlays/agy.md`),
Skills, Subagents, Plugins (what each plugin brings; parts the other agent cannot use are marked
unsupported), Memory (indexed curated notes and episodes, `MEMORY.md` first), Workspaces (configured
remote team workspaces with URL, role, `auto_publish`, sync timestamp, cached note/session/skill
counts, synced skill names, instructions preview, and `R` sync), MCP, Roles (crew: default role
specs, role prompt additions and user presets, see 16.5 Crew) and Config (`config.toml`,
`mcp.toml`). `enter` opens the file in `$VISUAL` / `$EDITOR` (default `vi`); afterwards frag
reloads the config and renders again. `1` / `2` / `3` give or take a skill, subagent or shared MCP
server from Claude / Codex / Agy (`[skills.<n>]`, `[subagents.<n>]` in `config.toml`, `[servers.<n>]`
in `mcp.toml`; `agents` missing = every agent, an empty list = none). Scope edits keep the
files' comments.

On the **Roles** tab, opening a missing role prompt creates an additions file with the built-in
prompt quoted inside an HTML comment for reference. Write additions outside complete HTML comments.
Role defaults use the shared agent, model and effort picker (`a`, `m`, `e`). Model and effort
choices come from the live catalog. Typing filters the list, and `r` retries an unavailable catalog.

On the **Memory** tab, `f` cycles the view filter (`curated` -> `all (+episodes)` -> `team` ->
`stale/archived`), `p` toggles `pinned` on a personal note, `P` promotes a local episode into
git-tracked curated memory, `x` archives or restores a personal note, `S` opens the Publish
modal (workspace selector, topics input, live Gate 1 `frag-privacy` secret scan with `x`
`--redact` toggle) when an `rw`/`admin` workspace is configured, and `R` syncs remote team
workspaces into the local `frag.db` cache. Selecting a note renders a read-only preview with its
metadata (`workspace`/`kind`, `scope`, `agent`, `status`, `pinned`/retention, `topics`, `tags`,
outgoing `[[wikilinks]]` and backlinks) and scrubbed body without recording an access in
`memory_access_log`. Remote notes (`team` filter) show `[ws:<workspace>]` (plus `[RULE]` and
`★` badges) and are read-only locally (`path: None`).

- **Subagents** live in `agents/*.md` and `agents/claude/*.md`. Claude and Agy receive copies
  in their homes. Codex instructions list the name, description and file. See §16.5 for role scope.
- **MCP**: the shared servers in `~/.config/frag/mcp.toml` (`command`/`args`/`env` or
  `url`/`transport`/`headers`/`env_headers`, optional `agents`) are added to every launch:
  Claude through `--mcp-config`, Codex through the home config or thread overrides
  (Codex gets no SSE server). `mcp.local.toml` holds values for this machine only (same `[servers.<n>]` tables,
  merged in by name; mode 0600, listed in the shared layer's `.gitignore`). An agent's own server
  of the same name wins, also when it is turned off there, and the row says so. The tab also
  lists each agent's own servers (Claude: user servers and the folder's servers from
  `~/.claude.json` and `<cwd>/.mcp.json`, with the turned-off ones marked; Codex: `mcp_servers`
  in its `config.toml`; plugin servers are not listed). They are read only; `y` twice copies one:
  what it is goes into `mcp.toml` (git), its env and header values into `mcp.local.toml`. A file
  that does not parse shows as a row, and a launch fails with that error instead of silently
  leaving the servers out. The agents' own configs are never written.

### 16.2 Setup (`frag setup`, first start of the TUI)

The wizard asks which agents frag runs (`[frag] agents`) and what to copy from the user's own
agents: instructions (`CLAUDE.md` or Codex's `AGENTS.md`, when the shared `AGENTS.md` is
missing), skills (own, enabled plugins', claude.ai's; links to system skills stay links),
subagents, memory (when the shared memory is empty), MCP servers (for the agents that had
them), settings (Claude's `settings.json` without plugins, its status line and hook scripts
copied to `claude/scripts/`; Codex's `config.toml` without MCP servers, its `hooks.json` with
scripts in `codex/scripts/`; Claude's custom themes linked in `claude/themes/`, so a theme Omarchy
rewrites stays current), plugins (Claude's plugin store copied into frag's Claude home
with its paths pointed at the copy and the same plugins enabled; Codex's plugins) and sessions (copied
copy-on-write into frag's homes; the index points at the copies). Nothing copied means empty
homes. It only copies: the originals stay as they are, and existing shared files are kept.
Interactive setup also asks whether to enable automatic session memory capture and LLM
extraction (`[memory] auto_capture`, `llm_extract`), runs a silent 300 ms loopback probe against
local Ollama (`127.0.0.1:11434`) and LM Studio (`127.0.0.1:1234`) servers to offer optional
`[memory.embeddings]` configuration when an embedding model is found, and performs an initial
`memory::index::sync` when embeddings are enabled.
After setup, use `frag login` to see the configured agents and their login state and to log
in to their frag homes. `frag login claude` starts Claude's login directly.
`frag setup --agents claude,codex --copy all --yes` runs setup without questions.

### 16.3 Memory system

frag shares a structured, searchable memory layer across all agents without relying on native
agent hooks (N1):

- A crew reaching its Coordinator summary can run a one-turn memory pass over its verified
  work (§16.5). Role sessions remain excluded from automatic episode capture.
- **Two-tier storage**:
  - *Curated wiki* (`~/.config/frag/memory/**/*.md`, git-tracked): durable facts, decisions,
    gotchas, procedures, rules, and `MEMORY.md` index; default `pinned: true`.
  - *Local episodes* (`~/.local/share/frag/memory/episodes/`, mode `0700`, outside git):
    auto-captured session episodes; default `pinned: false`. Setting `episodes_in_config = true`
    stores them under `~/.config/frag/memory/auto/episodes` instead.
- **YAML frontmatter & links**: optional leading YAML frontmatter supports `id`, `name`,
  `description`, `kind` (`fact|decision|gotcha|procedure|rule|episode`), `scope`
  (`global|project|project:<slug>`), `projects`, `tags`, `agent` (`any|claude|codex|agy`),
  `pinned`, `status` (`active|archived|superseded`), `supersedes`, `origin_session`, `created`,
  `modified`, and `expires_at`. Existing Markdown notes without frontmatter or with extra YAML
  keys / nested `metadata:` blocks stay backward-compatible and lossless on updates. Both
  `[[wikilinks]]` and Markdown links are extracted into `memory_links`.
- **Derived SQLite index (Schema v6)**: `memory_pages`, `memory_tags`, `memory_projects`,
  `memory_links`, `memory_access_log`, `memory_capture`, and `memory_fts` (`porter unicode61`
  with ASCII/diacritic folding so Slovak/unaccented queries match accented notes and vice versa).
  Always derived from disk and rebuildable via `frag memory reindex`.
  Both `sync` and `sync_local` read each local note and compare its full-file FNV-1a 128-bit
  hash (including frontmatter), byte size and millisecond mtime before skipping parsing.
  The derived `memory_file_hashes` table fills on the first sync of existing notes. Edits
  preserve salience and access history. Embedding reuse still depends on the separate
  semantic `content_hash`.
- **Hybrid scoring & decay**: `memory::index::query` combines FTS5 BM25 with optional cosine
  similarity from a local OpenAI-compatible `/v1/embeddings` client (`src/memory/embed.rs` over
  `std::net::TcpStream`, loopback-only unless `[memory.embeddings] allow_remote = true`, silent
  fallback to FTS5 when disabled or unreachable), project/agent scope weights, 1-hop
  `[[wikilinks]]` expansion, and salience/exponential time decay (`half_life_days = 45` for
  episodes, `2x` for curated notes; `cold_threshold = 0.20`). Archived local episodes older
  than `hard_delete_after_days = 180` are eligible for hard deletion during `frag memory sweep
  --apply`; `pinned`, `rule`, and `procedure` notes are exempt from decay and archiving, and
  curated git-tracked files are never hard-deleted.
- **Privacy scrubber (`src/memory/privacy.rs`)**: redacts provider keys (`sk-ant-`, `sk-`, `gh*`,
  `github_pat_`, `AIza`, `xox*`, `AKIA`), `Bearer`/`Basic` authorization headers, PEM private
  keys, credentialed URLs, env/config secrets, and custom `[memory] redact_patterns` before
  indexing, writing via `memory_write`, or capturing episodes.
- **Hookless automatic capture & maintenance**: deterministic zero-LLM episode capture runs
  from `frag memory capture` and after 5 minutes of session idle in `frag watch`. When
  `memory.llm_extract = "auto"` (configurable to `"manual"` or `"off"`) and a session reaches
  `min_llm_turns` (default 4), frag spawns a detached background `frag memory capture --session
  <id> --llm --quiet` worker guarded by a per-session `flock` and executed via hardened
  `llm::run_prompt`. Extraction and consolidation try `memory.llm_command` first and
  `memory.llm_fallback_command` if it fails. An empty command is skipped. The runner uses
  frag's agent homes, bounded output and a timeout. By default it runs Claude and Codex
  without agent tools, user MCP servers or session persistence.
  `frag memory consolidate` deduplicates or LLM-promotes active episodes into curated notes.
  `frag memory sweep` evaluates decay/expiry in dry-run mode by default
  (`--apply` executes archiving and local episode deletion).

### 16.4 Team Workspaces (`frag-server` & `frag-privacy`)

frag layers optional shared team workspaces on top of the `personal` local store without changing
the non-invasive model:

- **Workspace model & RBAC**: `personal` remains the local Markdown + SQLite layer. Remote team
  workspaces (`[[workspaces.remote]]` in `config.toml`) connect to a self-hosted `frag-server`
  (`crates/frag-server`, Axum + PostgreSQL 19 (`pgvector/pgvector:pg19`) with `pgvector` HNSW +
  `tsvector` FTS hybrid search) under `ro`, `rw`, or `admin` bearer-token roles. Bearer tokens live
  in `workspaces.local.toml` (mode `0600`), sync cursors and workspace regexes in
  `workspaces-state.json` (`0600`), and shared session leases in `session-locks.json` (`0600`).
- **Workspace assets**. Workspace instructions and skills live in
  `workspaces/<ws>/{instructions.md,skills/,assets.json}` (synced via `/v1/workspaces/{ws}/assets`,
  `/instructions`, `/skills/{name}` and editable from the Admin Web UI). Crew and direct launches
  use Personal homes and remove `FRAG_WORKSPACE` from the process environment.
- **Dual-gate privacy firewall & `0600` quarantine (`crates/frag-privacy`)**:
  - *Gate 1 (client pre-flight)*: `scan_note_gate1` / `scan_session_gate1` runs before any HTTP
    request. In `Strict` mode (default), any detected provider key, credentialed URL, PEM block,
    high-entropy token, or custom workspace pattern aborts locally with rule + line only (never
    raw secrets); `--redact` replaces findings with `[REDACTED:<category>]` and strips local paths
    and `origin_session`.
  - *Gate 2 (server)*: `frag-server` independently re-scans every write and rejects unredacted
    secrets with `422 secret_detected` plus an audit/quarantine log entry.
  - *Quarantine (`0600`)*: blocked auto-captured notes or MCP `memory_write` payloads never touch
    `~/.config/frag/memory/`; they are written symlink-safely to `~/.local/share/frag/quarantine/`
    (`0700` dir, `0600` files).
- **Decision 1A history isolation & Decision 2A recovery**: History searches (`/` in TUI,
  `frag ls --workspace`, MCP `history_sessions` / `history_search`) are strictly isolated to the active
  workspace. When session sync hits a Gate 1/Gate 2 secret under `strict` policy,
  the session records `sync_status = "secret_blocked"` (pausing automatic retries until resolved)
  and the user recovers via TUI `p` (`Enable redact-on-push & retry sync` or `Downgrade session to
  private`).
- **Auto-capture & sync**: `frag workspace join <url> --workspace <id> --token <tok>` verifies the
  token, stores policy metadata, and runs initial sync (`frag workspace sync` refreshes
  incremental notes into `memory_pages`, session headers into `shared_sessions_cache`, and
  workspace assets). The name `personal` is reserved for local sessions: join refuses a remote
  with that name (any case), and a pull never imports into it. When `auto_publish` is `live` or `review` on a writable project-matched
  workspace, background extraction runs Gate 1 `Strict` before publishing, silently quarantining
  notes with secrets.
- **RO/RW shared session snapshots**: `frag session share <sid> --workspace <ws>` defaults to
  `ro`. Use `--mode rw` for collaborative transcript handoff. A normal pulled snapshot lives in
  frag's DB, and Enter can continue it as a new crew. Collaborative `rw` sessions enforce exclusive
  TTL lock leases and version checks. Crew snapshots are always `ro`. A crew snapshot owner or
  admin can push the whole updated snapshot with `frag session push <snapshot> --workspace <ws>
  --session <original-crew>`. The push keeps the original topics and tool/diff settings, checks the
  expected version, and takes no lease. Pull again to load a newer version; in the TUI, Enter on
  a pulled crew whose cache holds a newer synced version pulls that version first.
- **Crew snapshot format**: A shared record carries title, summary, topics and Chat turns with user
  and role labels. A crew continued from an older session shares its first goal only as
  `Continue the earlier session "<title>" as a crew.` (no local session ID, no history seed).
  Memory passes share generic Crew status rows (`Memory pass` and, on interruption or error,
  `Memory pass ended early`). Their prompts, role session IDs, replies, tool rows and diagnostic
  details stay in local history, including when tools are requested for the snapshot.
  `--include-tools` adds one row per tool call with the tool name and the first line of a public
  summary (a command, path, pattern, query or URL; never a raw driver record, a tool output or a
  patch), at most 2 KiB per row and 64 KiB in total. Its optional `crew` JSON object contains
  `format: 1`, crew status and changes mode, role/agent/model/effort, numbered tasks with their
  status, tries and saved results (structured Tester and Reviewer verdicts keep their keys as
  `key: "value"` lines), and the current plan text. The snapshot omits native and role
  session IDs, runtime state, cards and approval answers. `--diffs` adds recorded unified task
  patches up to 256 KiB combined and marks truncation (whole lines; a char-boundary cut when no
  line fits). Patch headers are rebuilt from decoded paths: files in the crew folder are relative
  to it, files in another tracked root show as `<rootN>/…`, and files outside every tracked root
  are left out with a count. Gate 1 scans the snapshot before upload
  and masks the source working directory and tracked roots in text. `--dry-run` reports turn,
  redaction and path-strip counts. Gate 2 scans the crew JSON strings on create and update.
  The server limits the object to 768 KiB. After redaction it checks the format-1 shape (status,
  changes, roles, numbered tasks with their types, no diff unless `diffs_included`) and the turn
  labels (`user`, `crew`, a role name, `tool`, `tool:<role>`); a bad shape or an unknown `format`
  gets a 422 (`invalid_crew_snapshot`). The task diffs together may hold 256 KiB of stored
  (redacted) text, else 413. Any U+0000 in a crew or turn string or key is a 422
  (`invalid_text`), the same on both stores. Every turn timestamp (create and update) must be an
  RFC 3339 time (stored as UTC) or an epoch number that converts to a real instant, else 422
  (`invalid_turn`). The firewall keeps key context in JSON: a string under a credential key
  (`password`, `secret`, `token`, `api_key`, ...) is scanned as `key: "value"`, and short quoted
  or unquoted values after a credential key are caught in text too. The workspace name `personal`
  is reserved (workspace creation returns 400). The server returns `is_crew` on list
  summaries (PostgreSQL counts turns in SQL and reads no chat or crew payload for a list), and
  refuses crew locks and collaborative writes. A pull validates the crew object
  first: an unsupported `format` or a malformed object fails with an error naming the format and
  leaves the cached record and an earlier import as they were. The validated record is cached in
  the same transaction as the imported crew rows. Turn labels this frag does not know import as
  plain messages. `workspace_session_read` shows the chat turns with a note when it cannot read
  the crew object, and reports a cache miss for a list-only cache entry it cannot fetch.
- **Embedded Admin Web UI & deployment**: `frag-server` serves an embedded zero-CDN HTML/CSS/JS
  Admin Web UI at `/admin` (accessible dark/light theme) for first-run bootstrap, member & token
  management, workspace `secret_policy` / `auto_publish` / `extra_patterns` configuration,
  workspace `Assets` (instructions & skills), note verification/quarantine review, and audit logs.
  `crates/frag-server/docker-compose.yml` targets `pgvector/pgvector:pg19` and `frag server init`
  generates deployment `docker-compose.yml` + `0600` `.env`.

### 16.5 Crew

Crew is frag's own way to run the agents. The console follows the screens in `docs/design/crew/`. The mock driver and recorded
protocol frames (`tests/fixtures/crew/`, §8.4) cover the engine without real agents. Schema v9
(additive): `sessions.kind/parent_id/role`, tables `crews`, `crew_roles`, `crew_tasks`,
`crew_events`, `crew_inbox`.

**Ownership.**
- frag is the only way to use the agents. Agents only execute. frag owns the session, the
  transcript, memory, skills, MCP tools and instructions; all of it is passed per launch. The
  user's own agent homes are never read for a crew run.
- frag's DB is the source of truth: the engine records every driver event as the transcript. It
  never ingests native role transcripts. Native session files the agents write in frag's homes
  are their own business.
- One live driver and one native session per role while compatible. SQLite records the native ID
  and whether the last turn finished cleanly. The engine clears that flag before sending another
  turn. A new process tries the agent's native resume when the saved agent, model, effort, role access,
  subagent allowance, prompt and write-role approval mode match. A missing saved effort requires a fresh session.
  An interrupted or incompatible
  session, or a rejected resume before work begins, starts a new session seeded with a compact render
  of frag's transcript (task card, decisions, a summary and the last turns). Details stay reachable
  through `history_*`. Each process gets a new MCP binding, including when it resumes a session.
- Role sessions are hidden (`crew-role`). Archive and trash of a crew session take its role
  sessions along. Old sessions stay in the DB; continuing one starts a crew seeded from it.

**Roles and presets.** Coordinator (routes, answers small things, no file tools, no subagents;
required), Planner (read-only, writes the plan with a verify step per task), Executor (writes;
required), Tester (tries each change, may add tests, never changes product code), Reviewer
(read-only). Planner, Tester and Reviewer can be off. Planner off: the Coordinator gives work
straight to the Executor. A role spec is `agent:model:effort`, `off`, or with a fourth part
`agent:model:effort:name,name` (subagents). An empty model selects the agent's default
(`codex::medium`). An empty effort uses the agent's default, including models with no effort
setting. Named models and efforts remain valid in user presets and role defaults.

| Preset | Coordinator | Planner | Executor | Tester | Reviewer |
|---|---|---|---|---|---|
| `default` | claude haiku low | claude opus high | codex default medium | claude sonnet medium | agy default high |
| `cheap` | claude haiku low | off | codex default medium | off | claude sonnet medium |
| `review-only` | claude haiku low | off | codex default low | codex default low | claude opus high |

User presets live in `[crew.presets.<name>]`. A role a user preset leaves out, and every role of
`default`, follows `[crew.roles.<role>]` when set; `cheap` and `review-only` stay fixed. A role
the built-in preset has off stays off (editing its default in Settings keeps it off and shows
`off (saved: ...)`); only a preset or the role's on/off toggle turns it on.

**Role prompts.** Ordinary role turns get the current built-in prompt, optional additions from
`roles/<role>.md` with complete HTML comments stripped everywhere, including Markdown code,
then the shared crew rules. Unclosed comment openers are preserved as text. Exact copies of
current or earlier built-in defaults are ignored after stripping comments and trimming.
Every agent's built-in Reviewer prompt asks for the diff via `crew_diff` and checks it and
the code it touches for injection, XSS, SSRF, secrets in code, missing authorization, unsafe
deserialization, path traversal and weak crypto. Each issue is a normal `crew_review` finding.
Claude's `security-guidance` hooks run only in the Reviewer when enabled (§9.1). The prompt
covers read-only reviews where edit and commit hooks never fire.

Starting a role never creates the file. Instructions and the offered tool list stay stable across
turns in a native session, including the Coordinator's memory pass. The changing crew card goes
in the turn text. The console Roles detail shows `Prompt` with
`built-in` or the path of the additions file, shortened to `roles/<role>.md` (or its end) in a
narrow pane; in a short terminal `pgdn` reaches it. A team crew shows no local prompt source.
The console prompt editor uses the same additions template as Settings.

**Flow.** The first console message is the goal. The Coordinator gets the current card (including
the next runnable task) on each turn and routes by tool calls. It answers directly when it already
has the facts, asks one question when an ambiguous term changes the work, and dispatches to look up
facts it lacks. Before replying in the user's language it checks every part of the request against
the reports and dispatches any missing work. The final reply leads with the result.

`crew_run` for the Executor creates a task from the instruction when `task` is omitted and there is no runnable task
(passing an explicit non-runnable task ID is rejected).
The title comes from the first line and the verification asks for evidence for every part of the
instruction. `crew_run` and each task in `crew_set_tasks` and `crew_submit_plan` accept `level`
(`simple`, `normal`, or `hard`). An omitted task level defaults to `normal`. A dispatch without
a level uses the existing task's level if it has one.

| Level | Route with Routing set to `auto` |
|---|---|
| answer | The Coordinator answers from context, including explanations and status. |
| simple | The Executor uses the Coordinator's agent and model at the lowest offered effort. |
| normal | The Executor uses its configured agent, model and effort. |
| hard | An enabled Planner goes first when the goal has no plan. Execution of a new plan waits for user approval. |

**Plan approval.** When the Planner submits a new or revised plan, the Coordinator summarizes it
in Chat, points to the full Plan tab and ends the turn without calling `crew_run`. The engine
saves `plan_pending_approval` and rejects Executor dispatch until a user message (including an
image or `/resume <text>`) or an explicit selection of proposed tasks arrives. The Coordinator
interprets the reply, starts the Executor only on approval, sends revisions back to the Planner
and respects rejection. Each new submission requires another reply. Planning a retry within an
already approved failed task keeps its approval and dispatches the Executor directly without a
Coordinator turn (unless a user message is queued). While unfinished tasks remain (or a plan awaits
approval), follow-up messages, `/resume <text>` and restarts preserve the original goal and
`goal_event` so roles receive both the verbatim goal and later messages; a new goal starts only
once previous tasks are finished or cancelled.

A background lookup gets the offered efforts from the agent's live catalog. If the catalog is
unavailable or the model cannot be identified, the configured effort is used. Under `Routing::Auto`,
simple work runs at the lowest offered effort on the Coordinator's model, while `hard` tasks and
post-failure rework raise the Executor's effort one step up in the agent's live catalog (never
hardcoding model lists) and record the change in Chat. Routing never changes the Executor's access,
approvals, hooks, tools or subagent allowance. Routing `fixed` uses configured roles and efforts at
every level. The New session dialog defaults to `auto`. The `/routing auto|fixed` command changes
the saved setting starting with the next task. A failed check or an ordinary Executor `crew_ask`
with `harder: true` raises the task one level for the next try and records the escalation. On an
unplanned task, the first failed check goes directly to the Executor at higher effort; the Planner
(`plan_retry`) is invoked only after the second failed check of that task, or immediately on
Executor `harder: true` (new `hard` tasks without a plan still go to the Planner first and require
plan approval). Sensitive questions still go to the user. In assume mode this includes questions without explicit
scope, even with `harder`.

**Complexity-based checks and re-checks.** `[crew] test` and `review` accept `auto` (default),
`always` (per-task check on every task with changes even under `Routing::Auto`), and `off`.
Under `Routing::Auto` with `auto` checks: `simple` skips Tester and Reviewer (Executor
verification suffices); `normal` runs Tester after each task with changes; `hard` (including tasks
that escalated to `hard`) runs Tester per task and defers Reviewer to ONE final goal review after
all tasks finish. Under `Routing::Fixed` or `always`, both enabled checks run after every task
with changes. Explicit user requests (`test: true` / `review: true` on `crew_run` / plan items, or
`crew_run` with `requested: true` for a standalone check) always run unless the role is disabled.
The final goal review triggers only when the goal included a `hard` task, and then covers all
accepted tasks of the current goal (`simple`, `normal`, and `hard`) while excluding tasks from
earlier goals. It lists every task of the goal (showing title and outcome for tasks without file
changes), inspects the combined changes via `crew_diff` (with omitted `task`; any truncation note
explicitly names which Plan task numbers to open individually), checks
correctness and completeness against the user's request alongside security, and turns findings
into ONE combined fix task while keeping earlier tasks individually undoable. A Tester running on
Codex starts each new task in a fresh native session without seeding earlier tasks' transcript
(receiving only the goal, user messages, its task, the Executor report, and changed files), while
keeping the same session across re-checks of the same task. When a check fails,
the engine sends the findings directly to the Executor (up to `max_tries`, skipping a Coordinator
turn unless a user message or `/steer` is queued), and only the role that found the bug re-checks
the fix with its previous findings and the incremental diff since the last check. Both check roles
report all issues at once and record minor nits (`notes` on `crew_review`, or `evidence` on
`crew_test`) without failing the task. After a task is accepted, the next pending task of an
approved plan starts directly on the Executor unless a user message is queued or a plan awaits
approval; the Coordinator runs for plan approval, user messages/`stoj`, questions, try limits and
the final reply. Before `crew_done`, the Executor walks through every task requirement and reports
how each was verified (or any concrete sandbox limitation). The Planner creates as few tasks as
possible, includes deployment/service-restart steps in the task plan and verification, and notes
sandbox verification limitations without creating extra tasks; the Coordinator reports sandbox
limitations for the user to check instead of creating another task. After `max_tries` (3) the
Coordinator asks you. A role that ends a turn without its tool gets one
follow-up turn without duplicating the handoff reminder sentence. Crew tools queue actions that the engine applies when the turn ends; their replies
omit action IDs, except for question IDs used to route answers. When the engine rejects a
Coordinator action, the Coordinator gets the error in its follow-up turn. It fixes the action or,
when no runnable task remains, ends with a summary and no crew tool. An empty follow-up or a
summary with work still runnable normally pauses the crew unless the turn hands off; a plain
`/resume` after a Coordinator double-handoff pause runs a clean recovery turn instead of
repeating the failed prompt. The Coordinator can end with a plain reply when presenting a plan,
answering a message or yielding to a user message that is queued or arrived since its previous
turn, leaving unfinished tasks intact while the crew waits for the user. After the final task
is accepted and the request is complete, the default Coordinator prompt directs it to report the
outcome without tools. Each Executor turn gives the exact `crew_done` fields, `summary` and
`verification`; the task ID is implicit. The crew resumes from SQLite after a crash.

**Role handoffs.** Every role receives verbatim user messages for the goal, user answers and
decisions, and the task's level. A message received during work is available to subsequent turns. Role addresses remain in the original text.
Queued steering and fix notes reach the role through the user event, once per handoff.
All role prompts, events and crew tools (`crew_run`, `crew_task`, `crew_diff`, `crew_status`)
use the Plan's task number (`ord`).
The Planner receives shared memory hits and earlier findings. The Executor receives the task,
verification, plan details and earlier results with changed files. Retries include the full
failure or finding. The Tester receives the task, verification, Executor report and changed files.
The Reviewer also receives the test result and reads the diff through `crew_diff`. The Coordinator
receives the complete role reports and the open tasks, and checks for unanswered parts.
Frag tracks what was sent to each native session so later turns receive new information.
Handoff sections are capped at 12,000 characters, with at most 40,000 characters of turn text
including the card and any seed. A cut points to `crew_status`
with the task number for full details, reports and findings.

**Memory pass.** With `[crew] memory = "auto"`, a Coordinator summary that finishes the crew
after new accepted work starts one extra turn in the live Coordinator session while the crew stays
`done`. It skips the pass when the crew has at most one task, no changed files and no failed checks,
or when a continuation adds only a single `simple` task.
A streamed assistant summary counts even when the terminal event has empty text. The pass
receives role session IDs and a bounded digest of accepted and failed tasks, with Executor
summaries and Tester/Reviewer verdicts. The digest marks fully or partially undone results
as historical. Snapshot undos record restored paths. Separate path undos count together,
and undoing a snapshot undo reverses its effect on those paths. The Coordinator consults
memory first, saves verified reusable lessons locally, gives feedback on disproved notes
and reports what it saved as one dim line in Chat.
The engine checkpoints the accepted-task count before the pass. New accepted work can qualify
a continued crew for another pass. Restart, driver failure, quota, a stall, Pause, Stop, TUI exit,
branch Finish and successful Undo can end the pass with a Chat event while keeping the crew done.
Finish closes the pass before attempting the branch operation. An Undo invalidates the current
digest. A user message ends an active pass and continues the crew, including when submitted
as the pass completes. Pauses, stops and failed crew turns do not trigger a pass.

**Changes modes** (`[crew] changes`, per crew in the New session dialog and `--changes`).
- `snapshots` (default): a private bare repo `<data>/snapshots/<session>.git` with
  `--work-tree=/`. Each tracked root is scanned as a worktree, so a Git repository used as a
  tracked root includes its eligible files. Undo per task or file is a new task that can itself
  be undone. A file the snapshot could not hold (over `snapshot_max_file_mb`, past
  `snapshot_max_files`, or not a regular file) is listed as omitted; undo refuses it and never
  deletes or overwrites it. Undo checks every selected file's live bytes and executable bit
  against the post-task snapshot before restoring any of them, including paths now ignored by
  Git. A recreated file blocks undo and is named in the error. Undo prepares temporary siblings
  before restoring files, using a no-overwrite operation when the snapshot expects absence.
  Undo moves an existing entry aside and verifies the displaced bytes before installing a
  replacement or completing a deletion. On conflict it puts the displaced entry back. If a
  concurrent save occupies the original name, Undo reports where it kept the displaced entry.
  An existing file keeps its permissions apart from the restored executable bit. A deleted file
  comes back as 0600 (0700 when executable). A failed restore removes the staged files and names
  the files already restored. The Claude hook
  acquires an immediate transaction for binding and enqueue, then waits up to five seconds for
  frag to capture an edit baseline. For Codex, frag reverses eligible patches on a private copy
  and checks that forward application reproduces the observed bytes. Deletion undo requires a
  recorded baseline mode. Approved outside-root edits (including new files in directories that do
  not yet exist) capture an edit baseline before the change runs; observed edits without a
  preimage (such as auto-mode writes outside tracked roots that never requested permission) are
  listed as untracked in Diff with a clear explanation and no Undo. Shell edits outside the
  tracked roots require advance coverage.
- `git`: branch `frag/<session>` from a clean base (a clean repository root on a branch with a
  commit), one commit per accepted task with a `Frag-Session` trailer. Undo is a revert commit;
  history is never rewritten; a conflicted revert is aborted. Branch switches and merges use
  `--no-overwrite-ignore`, so an ignored local file stops the action instead of being
  overwritten. A failed start attempts to return to the base branch and delete the new branch
  at its original tip. Git calls during crew start and capture have a 60-second deadline. Quit
  and Ctrl-C cancel those calls, reap their children and release frag's index lock before exit.
  Cancelling a pending start removes its crew record and rolls back an unchanged start branch. The Session branch card
  shows the base, commit count and merge, keep and discard options. Merge fast-forwards to the crew
  commit. On failure it reports the cause and returns
  to the crew branch without leaving a merge in progress. Discard requires typing `discard` and
  deletes the branch only at the confirmed commit when no worktree has it checked out. Task
  capture stages in a private index outside the tracked folder, repository and Git directories.
  The task Diff and branch card name new protected additions excluded from the commit, including
  staged files, without displaying their contents. Protected staged additions stay in the user's
  index and are excluded from live and captured patches. If frag cannot exclude a protected
  staged addition safely, capture stops and names the file. Protected files tracked at the
  baseline are captured as usual. Excluded files stay in the folder if present there.
  Acceptance of a regular task commits the captured tree. After a Tester report, a new capture can go to the
  Reviewer. With the Tester as the final check, acceptance uses the tree captured before testing.
  Late working-tree and staged changes stay uncommitted. Chat names the paths that changed after
  capture, and the next task takes those edits as part of its baseline. If frag cannot safely
  commit the captured tree, the task stays open for review. Adopting a different HEAD after
  capture requires a fresh check. Diff statistics are prepared before publication, and
  unavailable statistics can be left blank.
  Artifact and protected names are relative to the repository or snapshot root. Actual agent,
  SSH and frag directories are protected by absolute path. frag never pushes.
- `off`: edited files only, listed from events; no undo.
- `/changes` chooses the tracking mode for the next task and is refused while a task is running or
  blocked, a review is in progress, a role turn is active or still draining, or the crew is waiting on permission/retry.
  Entering Git requires a clean repository root. Earlier tasks keep their original Diff and undo.
  A crew branch stays available for finishing while another mode is active.
- Undo names the task, selected file or files, source snapshot or commit, and effect. It requires
  typing `undo`. The Diff tab reads captured changes and patches in the background with a
  deadline and cancels outstanding reads when their console, tab or selection changes. Captured
  Git reads keep lazy fetching disabled and report missing objects as unavailable. Patches scroll
  horizontally. While the local Executor runs, the Diff tab refreshes about every two seconds
  using a temporary Git index and object directory outside tracked roots, the Git common
  directory and frag's data tree. Live reads omit protected additions and untracked ignored files.
  Live and captured patch previews use the same size limit. The captured patch takes over when available.

**Approvals and cards.** `[crew] approvals`: `auto` (default; write roles run with the agent's
automatic mode — Antigravity uses `--mode auto` without `--dangerously-skip-permissions` —
and frag still shows an approval card whenever the agent explicitly asks for
permission), `ask` (permission cards and remembered file edits), `bypass` (needs the typed word
`bypass`; write-role permission requests pass through automatically, and Antigravity adds
`--dangerously-skip-permissions`). Read-only roles always use
read-only modes (Claude manual with restricted tools, Codex read-only sandbox, Agy plan); non-edit
permission requests from read-only roles show an approval card to the user, while edit requests and
Coordinator/memory-pass external requests are denied automatically. Antigravity auto-approves the
current role's allowed `frag` MCP tools (crew, history and memory tools enforced by `frag mcp`).
Codex write roles run in the `workspace-write` sandbox with approval
policy `never` (auto) or `untrusted` (ask). In ask mode, edits and commands outside
Codex's safe list can prompt for approval. `/approvals` and `frag crew approvals` change the mode during the
run. Bare `/approvals` opens auto, ask and bypass. Select with arrows or a digit, then press
`enter`. Page through descriptions with PgUp/PgDn. Bypass requires typed confirmation, and
changes apply from each role's next turn. Approval cards start on Deny and let the user switch to
Allow immediately without scrolling through the whole request. The selected action must be visible
before Enter confirms it, including when the card has one body row; confirming hides the card at
once so it does not flash back to Deny while the reply is applied. Codex cards list the files and
their operations, with rename destinations, or every requested permission. Antigravity command
cards put the tool summary, working folder and non-default scope fields before multi-line scripts
(omitting internal timing fields), and long command cards expand up to a third of the console
height with line numbers and scroll progress. Unknown tools show their raw request. Command approvals show additional permissions
and the host and protocol of a network approval, including network requests without a command.
A standalone grant applies for the rest of the turn. If the agent does not say what it wants to
change or supplies a field whose meaning for the scope is unknown, the card offers only Deny.
A supplied single-file patch shows a preview and line counts. Antigravity `edit`, `delete` and
`move` permission requests populate structured edit metadata with change previews (`Always for
this path` for single-file edits; deletes and moves always ask; read-only roles still auto-deny
edits).
A structured edit of an existing or new file can be remembered in memory for the same role and
agent (`Always for this path`). Deletes and renames always ask, and a reported deletion drops the remembered path. Before
each automatic reply, frag checks the resolved path, the parent directory's device and inode, and
whether the file still matches the remembered identity or remains absent. Each approved edit
can refresh that identity once on successful completion, including an atomic save in the same
directory. The new file must be a regular file with one link. File/directory read approvals (`Read`) offer
`Always read folder` (canonical directory, excluding `/` and `$HOME`, checked via canonical target
prefix so symlinks pointing outside still ask) for the current session in memory. Plain shell command approvals (`Command`, excluding unsandboxed `BypassSandbox`, network, and
extra-permission escalations) offer `Always for session` per `(role, agent)` in memory for write
roles only (never for read-only roles `Planner` and `Reviewer`, enforced both in the card offer
and in `Command::AlwaysPermission`; cleared on `/approvals ask` and `Stop`). Chat records each automatic approval. The
agent opens the path separately after either kind of Allow, so frag cannot bind the approval to
the file the agent ultimately opens. Native cancellation or resolution closes the matching card.
If the process has ended, frag cancels the request and Chat says the turn starts again when you
resume. Opening the crew leaves it paused.

**Questions.** `[crew] questions`: `ask` (default; roles may ask) or `assume` (they note
assumptions). A role asks with `crew_ask` and ends its turn; the Coordinator answers from known
context with `crew_answer` or forwards it with `crew_ask_user`. At most `max_questions_per_task`
(3) per task; then the Coordinator decides or asks you. Sensitive questions (scope, deletion,
outside files, public actions) always reach you. The question card names the asking role and shows the Coordinator's reason when supplied. Options scroll into view and the tenth
option uses `0`. A digit submits an option after the full text has been displayed. The Answer
buffer belongs to the request and preserves surrounding whitespace and literal slash-prefixed text. F4 switches between
answer and slash-command input. The message draft returns after the question. Replies carry the
request ID, and the engine rejects stale replies. Chat shows a Coordinator
answer’s recorded reason and memory attribution, and each workflow rule can be selected on its own.
Test summaries from clipped output are labeled partial. Plan shows recorded lookup context,
subagents, and enabled checks when available. Roles count turns from the current driver launch.
The session list counts crews awaiting the user and shows finished tasks for stopped crews.

**No token or time limit.** Nothing pauses a crew for the tokens it used or the time it ran: you
watch the quota. Tries per task, questions per task, stall detection and the agents' own rate
limits remain. Token counts are new input plus output over the whole crew. Cache reads are left
out, because an agent sends its cached prompt again with every model call: Codex `inputTokens`
minus `cachedInputTokens`, Claude `input_tokens` plus `cache_creation_input_tokens`, Antigravity
`inputTokens` minus `cachedReadTokens` when `totalTokens` shows that the input includes them.
Context use (below) includes the cache. Every closed turn logs a `turn_usage` event recording
new input, cache read, output (each stored as JSON `null` when omitted by the agent, never `0`),
role, task/Plan order, attempt (`try`), and dispatch reason; Plan and Roles tabs display usage by
task and role. A Claude `cost` event stores the increase in that
process's cumulative dollar cost for the turn. The header's clock counts from your last message to an
idle or done crew, `/resume`, a restart, an answer or a rate limit that has reset, and stops when
the crew does. The removed keys `budget_tokens` and `budget_minutes` are still accepted in
`config.toml` and in saved crews; they do nothing and frag never writes them.
Crews paused by a legacy token or time budget stay paused until explicit Resume. Their
current pause reason asks the user to resume, and later turns run without the removed budgets.

**Stall detection.** A running crew whose active turn gets no driver event for `[crew]
stall_minutes` (10; 0 turns it off) pauses with the Chat line `Stalled: no agent events for N min,
/resume restarts the role` (payload `cause: stall`); the stalled driver is shut down and `/resume`
respawns the role with a seed, as for other pauses. The clock starts when a turn starts, after
each driver event, after each frag MCP crew tool call of the turn (a new `crew_inbox` row), and
again after a resume or a wait. A turn with an open tool call (`tool_start` without its result,
e.g. a 15-minute `cargo test`) never stalls: waiting for you (question, permission,
try limit) and rate-limit pauses are never stalls.
A memory pass has the same clock and the same exception for open tool calls: when it stalls, frag
shuts its driver down and ends it with the Chat line `Memory pass stalled: no agent events for N
min`; the crew stays done. With `stall_minutes = 0` nothing bounds a hung turn or memory pass: it
runs until the agent ends it or you pause, stop or quit.

**Context use per role.** The Roles tab shows the latest reported prompt input, including
cached tokens, as a rounded percentage of the agent's reported context window. Claude uses
the latest top-level assistant message's input, cache-read and cache-creation counts and the
matching model's `modelUsage.contextWindow` from the result. Codex uses
`thread/tokenUsage/updated` with `last.inputTokens` and `modelContextWindow`. Antigravity uses
the turn's latest `usage_update.used` and the session's `usage_update.size` (separate from
cumulative `session/prompt` `usage.inputTokens` counted for token consumption); when no
`usage_update` arrives in the turn, context stays unknown and does not trigger a fresh session.
The crew checkpoints the latest sample per role in runtime JSON and clears it when the role
starts a fresh native session. Missing prompt counts or a missing or zero window show `—`.

**Changing a role.** `a`, `m` and `e` (Roles tab and the sidebar's selected role), slash
commands, and the rate-limit card open the shared picker above the Message pane. While a local
console is open, frag asks each enabled agent for its models. Another agent brings its own default
model and effort. `/agent`, `/model` and `/effort` take an optional `@role` and filter
text. Enter confirms a row. A picker rejects the selection if the role configuration changed while it was open
or before the engine applies it. An unavailable catalog offers a retry. Agent rows show the live quota windows with their age,
the model when it fits, and a same-vendor hint for the Tester and Reviewer. The hint is shortened
in narrow panes. A rate-limited agent shows its reset time. `o` turns a role on with the crew preset's
spec, or the agent's live default when the preset's model is not offered. Roles, sidebar, Plan and
Chat show the resolved live name of a stored alias, and `<name> not offered` for a role whose
model is gone. Read-only consoles open no picker.

**Fresh role session.** When a role's latest sample reaches `[crew] fresh_context_pct` (70; 0
turns it off) of its window, its next turn starts a fresh native session seeded from frag's
transcript (the same seeded respawn as an agent change). This happens only when a turn starts,
never inside one. The Chat shows `<Role> · fresh session` with `Context at N% of the window: this
turn starts a fresh session seeded from frag's transcript`.

**`review-only` start.** A crew created with the `review-only` preset and a goal starts with a
review of the current changes instead of a Coordinator plan. frag adds task 1 `Review the current
changes` whose details hold the scope: in a git repo `git status --short`, the branch against its
base (`origin/HEAD`, else `main` or `master`: log and diff stat) and `git diff HEAD` (bounded);
elsewhere the request names the files. In git changes mode on a dirty tree (uncommitted or
untracked files) a `review-only` crew started from the CLI falls back to snapshots for that crew:
it never touches the user's uncommitted files or branch. `frag crew start` prints and the Chat
shows `Dirty tree: review-only uses snapshots (your uncommitted files and branch stay as they
are)`. Other presets keep the clean-tree rule. The New session dialog selects snapshots on a
dirty tree for every preset and shows the reason on the Changes row. A New crew with no goal
opens idle. The Tester (when on and `test = auto`) runs the tests,
then the Reviewer (when on and `review = auto`) reports findings; with both off the crew starts
normally. The last report accepts task 1 and gives the Coordinator all findings: its next
`crew_set_tasks` adds them as `proposed` tasks, which never run on their own, and the Chat shows
`Coordinator · proposed` with a numbered list (task numbers are the per-crew `ord` the console
shows) and `Pick the ones to fix: /fix 2 3`. Picking: `Command::RunTasks(numbers)` (DB inbox
command `run_tasks` with `{"tasks":[2,3]}`, sent like any user command through
`enqueue_user`/`enqueue_running_user`) turns those proposed tasks into `pending`, logs `Run tasks
2, 3` as a user line and queues a Coordinator turn that assigns the Executor one task at a time;
it fails for a number that is not a proposed task. The crew must be idle, running or done.
`frag crew run-tasks <id> 2 3` sends the same command from the CLI. In the console `/fix 2 3` sends `RunTasks` when every leading number is a proposed task's number;
text after the numbers rides in the same command (`RunTasks(numbers, note)`, inbox `"note"`, optional
so the old form still reads) and reaches the Coordinator as `Fix request: …` only when every number
validates; a failed pick drops it. Otherwise the
whole text is a message (`/fix 2024 date regression` is `Fix request: 2024 date regression`). The
Proposed tasks belong to the user: `crew_task` cannot change a proposed task at all (no skip, no
pending), only `RunTasks` makes one pending, and the Executor takes only pending or running tasks. Proposing applies to the Coordinator turn that
carries the review report (and its continuations) until the user picks (`RunTasks`) or writes a
message: every `crew_set_tasks` batch of that turn is proposed, and `crew_run` for the Executor or
the Planner (a plan would add pending tasks) is refused in it. A runtime saved before
`Assignment.propose` existed is migrated on restore: with `runtime.propose` set and no review
running, every queued, active or waiting Coordinator assignment whose text carries the review-findings
prompt is marked proposing. A user message queued while the review ran is a normal turn: its tasks are pending
and may run. Only the Tester may edit during a review, so only it gets a baseline and a capture:
its `crew_test` report captures task 1's after ref (git mode: commits like an accepted task, so
user edits made while the Tester runs land in that commit), making the Tester's edits undoable.
A failed capture (for example the folder grew past `snapshot_max_files`) rejects the Tester's
tool call and leaves task 1 testing and the review running; the retry captures again. Without a
Tester (testing off or disabled) task 1 has no before or after ref and no commit. The capture runs
inside the event transaction, as for every task (pre-existing). The
review baseline (a snapshot scan) is captured before the SQLite write lock, so other crews' edit
hooks never wait on it; then the crew row, task 1 (with that baseline, so Tester edits to dirty
files can be undone) and the first check commit in one transaction after the scope is collected.
In git mode a start that fails after the switch to `frag/<id>` (for example a file edited during
preparation) switches back to the original branch and deletes the new branch (`abort_start`) with
`git update-ref -d refs/heads/frag/<id> <start-oid>`: a branch that moved or is checked out in a
worktree is kept. When the switch back or the deletion fails, the start error carries `cleanup
failed: …` with the branch the folder is still on.
Scope git commands drop inherited `GIT_*` variables like the tracker. The Coordinator handoff
keeps findings and failures whole; only free-text evidence is cut (1,500 bytes). Turning an idle
role off ends open tool calls only when it owns the active turn. `adopt_head` resolves HEAD to one
OID, checks ancestry on it and records it.

**Rate limits.** A `RateLimited` event stops only that role: its assignment goes back to the
front of the queue, other roles' queued work keeps running, and the crew pauses only when every
queued assignment belongs to a limited role (`runtime.limits`, `limit_pause`; the role shows
`rate limit`). Codex reports Unix seconds and uses the latest reset across exhausted windows.
Agy can report a relative reset. The crew resumes by itself at the reset
plus 30 s, unless the user paused, stopped, resumed or restarted it since. With no reset time it
stays paused and says so (`reset time unknown`). A reset in the past or inside the margin still
waits at least 60 s from the hit; repeated hits of one role without a finished turn double the
wait (cap 15 min) and after 5 the reset counts as unknown (paused until you resume). While a
task's check (Tester or Reviewer) waits on a limited role, assignments of later tasks are held;
only Coordinator turns run. A role change resumes the crew when any queued assignment can run.
A rate limit that the old process reports after the role's agent or model changed (the live
driver's agent/model no longer match the role) requeues the assignment but sets no limit and no
strike: the next turn runs on the new agent or model.
Switching the limited role's agent or model (`/agent`, `/model`,
Roles tab `a`, `m`) drops its limit and its hit count (a new model starts at hit 1) and resumes. A hosted engine and `frag crew run` wait in their
loop for the timer; the TUI hosts paused rate-limited crews on start, and `frag crew run` waits
for a known future reset instead of resuming at once. The console header shows
`⏸ rate limit 14:05` and the footer names the role, the time and `/agent`. The Chat shows a card
with the affected agent, reset, task and live quota window when known. `1 wait` hides the card
(the crew resumes by itself),
`2 another model` and `3 another agent` open the role's model or agent prompt (a `SetRole`, which
resumes the crew).

**Git HEAD moved outside frag.** In git mode the engine checks HEAD before each turn; when the
branch or its tip moved, it pauses with `head_moved` in the runtime and the Chat shows a card
`Git HEAD moved outside frag`: `1 adopt` (HEAD is on the crew branch: its new tip becomes the
crew's HEAD), `2 switch back` (HEAD is elsewhere: only with a clean tree and the crew branch tip
unchanged, frag switches back), `3 stop`. Switch back and stop need the same digit twice (`press 3
again to stop`); any other key disarms, and so does a refreshed card whose digit now names another
action (2 armed `switch back`, the rewritten card's 2 is `stop`: the next 2 only arms stop), or a
refresh that shows no card or another card (a later HEAD pause starts unarmed: the card's id comes
from its `paused` event, so a resume and a new pause between two refreshes still give a new card). Adopt refuses when the crew's last commit is not an
ancestor of the new tip (`git merge-base --is-ancestor`, after `git reset --hard HEAD~3` or a
rebase): the runtime then also has `head_rewritten` and the card says the branch no longer
contains the crew's last commit and offers only `1 switch back` and `2 stop`. All three
choices send the active pause event ID, and the engine rejects a stale ID before acting. Adopt
and switch back resume the crew. `/resume` keeps failing while HEAD differs. A resume or HEAD choice during the pause first refreshes `head_rewritten`, so a reset
made after the pause (commit, pause, `git reset --hard`) switches the card to the rewritten
variant even when the command fails. `frag crew show` prints `runtime: {head_moved,
head_rewritten}`. Quit with such a crew
only releases its engine (`Release`); the state stays paused.

**Mid-session role changes.** Model and effort apply to the live process at the next turn
(respawn with a seed when the process cannot switch); an agent change respawns the role with a
seed. Optional roles turn off and on from the Roles tab (`a`, `m`, `e`, `o`) and `/model`,
`/effort`, `/agent [@role]`. Turning a role off hands its queued assignments to the Coordinator
(a `handback` event, a Coordinator turn with the full assignment text and a `Decision:` line in
its card). A Tester or Reviewer assignment of a task in `testing` or `reviewing` is a gate: it is
cancelled explicitly, the task goes back to `running` and the Coordinator re-plans it (for
example assigns the Executor); it is never passed unchecked. A role with a
running turn or an open question cannot be turned off. Coordinator and Executor cannot be off.

**Subagents per role.** `[crew.roles.<role>] subagents` and the fourth part of a preset spec
list the shared subagents a role may use: empty = every subagent enabled for its agent, `-` =
none. In the Roles tab `s` opens a picker (`space` toggles, `esc` closes); each toggle is a
`SetRole` change and does not restart the role: the next process gets it. Claude: the crew plugin
directory holds only the allowed `agents/<name>.md` next to the edit hook. Codex and Agy: the
role instructions list only the allowed subagents (name, description, file). The Coordinator gets
none. Claude: frag's Claude home holds every shared subagent, so the role also gets
`--disallowedTools` deny rules (`Task(name)` and `Agent(name)`, both spellings) for every shared
subagent it may not use and for the built-ins (Explore, general-purpose, Plan, statusline-setup,
claude-code-guide); with nothing allowed (the Coordinator, or `-`) the whole `Task` and `Agent`
tools are denied. Enforced, but LIVE-CHECK: the exact rule syntax against a real role. Codex and
Agy role instructions end with a "Subagent scope" note limiting the role to the listed agents.
The Coordinator omits both the catalog and this note from its developer instructions or preamble.
The scope relies on instructions except that a Codex role with nothing allowed starts with
`features.multi_agent` and `multi_agent_v2` off: Codex then has no `spawn_agent` (checked live).
Phase 10 checked the generated Codex CLI 0.177.3 app-server schema and the
[matching config schema](https://github.com/openai/codex/blob/rust-v0.177.3/codex-rs/core/config.schema.json).
`agents.<name>` adds or overrides roles. The
[role resolver](https://github.com/openai/codex/blob/rust-v0.177.3/codex-rs/core/src/agent/role.rs)
still accepts built-ins, and the multi-agent feature settings can hide the native tools as a group.
There is no named allowlist for `spawn_agent` in the checked version.
Agy CLI 1.5.28 top-level and ACP help and the
[settings schema](https://antigravity.google/schemas/v1/settings.json) expose no named spawn
allowlist. The jailed ACP session advertised only `mode`, `model`, and `thought_level`.
With `--agent`, `--include-default-customizations=false`, and a custom main agent whose
frontmatter listed only `read_file`, the Hydrogen low probe read a fixture and reported no
subagent tools. The [frontmatter tool list](https://antigravity.google/docs/cli/subagents/)
limits whole tools and has no field for allowed names within `invoke_subagent`.
A subagent file named `-` is ignored (`-` is the none marker). The Chat nests subagent lines
under their parent tool line. `f` cycles the filter through all, each role, then each subagent seen.

**Drivers.**
- Claude roles use a fresh stream-json session with private prompt and MCP files and keep their
  process across turns. A new process can continue a compatible session with `--resume`.
  A rejected live model or permission-mode change starts another process. The Coordinator exposes crew
  MCP without native tools. Planner and Reviewer can use Read, Glob, Grep and Skill. Both launch in
  manual mode so Claude allows external MCP calls.
- Codex roles keep their app-server thread across turns and reopen a compatible thread with
  `thread/resume`. Resumed token totals count only new usage. Model and effort apply on
  the next turn. Steering and interrupt use the ID from `turn/started`. The driver preserves
  streamed and completed tool output, including file-change patches. A read-only sandbox limits
  Planner, Reviewer and Coordinator.
- Antigravity roles verify the model, effort and mode selectors and keep the ACP session across
  turns. A new process uses `session/load` when the agent supports it and ignores replayed history.
  The first prompt of a fresh session includes the role instructions and seed.
  Interrupt answers pending ACP permissions with `cancelled` before cancelling the turn. The
  driver may grant one-time approval to MCP calls addressed to the role's own frag crew tools;
  the frag MCP server checks the driver identity, role and arguments.
- Live control and steering reads have a 500 ms deadline per request and observe Ctrl-C while
  waiting.

**Console and list.** Crew rows (`kind = crew`) show a State column with a glyph, done/total
tasks and text: `◐ 2/5 Executor` running (active role), `! 2/5 question` or `approval` waiting for
you, `⏸ 2/5 paused` or `⏸ 2/5 rate limit 14:05` (`?` when the agent gave no reset), `✓ 5/5 done`
or `merge?` (a Git-mode crew with an open branch decision), `■ stopped`, `○ idle`. Sorting by
State puts waiting crews first. Role sessions stay hidden and are not counted. At 50 columns Last
active gives way to the title and State.
- New session dialog (`n`, personal workspace): rounded pane over the dimmed session list.
  Title and Folder (with Git status), radio choices for Changes, Approvals, Questions and Routing,
  Track also (extra snapshot roots), a horizontal Preset selector, and a role table with agent,
  resolved model name, effort and live quota. `tab` or `↑↓` moves the focus, `←→` changes the
  focused choice, and `enter` starts. The mouse selects fields, choices and live picker rows. Clicking a tracking mode sets it directly even when Git becomes unavailable. The content scrolls in short terminals and the keys stay
  visible. `ctrl+s` opens the inline Save roles as preset prompt (the previous `config.toml` is
  backed up and its comments kept).
  On a role, `a` lists enabled agents with their quotas, `m` lists the agent's live models,
  `e` lists that model's live efforts, and `o` toggles optional roles. The picker preselects
  the current choice, scrolls and filters by typing. Choosing a model with efforts opens its
  effort list before applying the change. A new agent uses its live default; while loading
  it shows `default`. The catalog loads in the background. An unavailable catalog shows the
  reason and `r` retries. When ready, a stored model missing from the catalog is marked
  `not offered` and blocks starting. When unavailable, the stored choice can be used. An empty
  model is saved on the new crew as the live default's ID if the catalog is ready.
  Typing in Folder or Track also opens path suggestions below the field. Earlier session
  folders come first, then children of the typed path, then fuzzy matches under home.
  Paths support `~` and relative input. Track also completes the comma-separated entry at
  the cursor, with relative paths based on the crew folder. Rows show Git repository and
  branch information. Up and Down choose a row, Tab completes it (or the first suggestion),
  Enter accepts the choice, and Esc closes the list. With no selection, Enter keeps the
  typed path. Background walks are cancelled on edits or close and bounded by time, depth
  and entries. The home walk skips hidden paths, `node_modules`, `target`, links and mounts.
  The shared file search uses Git's tracked and non-ignored untracked files in a repository,
  or a bounded walk outside one, and excludes protected paths.
  The background Folder probe selects Git only for a clean repository root on a branch with
  a commit and a Git name and email. Otherwise it selects snapshots and the Changes row
  explains why. Changes selected by hand and an Off default from Settings take precedence
  until the dialog closes. Home itself skips the Git status scan. Results for earlier folder
  values are discarded. Folder probes and crew creation, including the final Git
  status check and branch switch, run in the background. After confirmation the dialog shows
  `starting…` and accepts no second start. Closing it leaves the confirmed start running and
  the crew appears in the session list when ready. When a Folder or Changes note exceeds the
  dialog's width (60 and 50 columns), it wraps onto additional lines. Errors wrap too. `bypass` needs the word typed. When the folder has
  more snapshot candidates than `snapshot_max_files` (default 20k, after the tracker's excludes),
  the Changes row says `big folder (>20k files): tracks edited files only`; a background thread
  lists the folder, so the dialog does not wait for it. At most one check runs; while the folder is
  typed, a check starts after it is unchanged for 300 ms (or at once when the focus leaves the
  field), and the result of a check for an older folder is ignored. No goal field: the
  crew starts idle. To start a new crew from a team workspace, switch to Personal first.
- `enter` on a crew row opens the console. `enter` on a native session opens the New session
  dialog as "Continue as crew", with a From row showing the source title, agent, prompt count
  and native ID, the source folder filled in, and the focus on the Coordinator row. Nothing is created and no agent starts before `enter` there; `esc` goes back.
  The crew then starts by itself: the first Coordinator prompt holds a note naming the old session and a bounded newest-first
  history seed (16 KiB of lines, noting omitted lines and pointing to `history_show`); a
  `continued` event links the two (not `parent_id`, which cascades deletes). The old session is
  only read. When a role's agent in the chosen preset is disabled, continuation uses the source session's
  last enabled agent or the first enabled agent. The same continuation is available from search
  and Detail.
- Shared workspace sessions: `enter` on a team-workspace session, or on an
  unpulled `[remote]` row (PullRemote dialog), pulls the snapshot as before (privacy gates, the
  `rw` server lease, the snapshot and session reservations), then continues the local session as
  a crew, exactly like a personal one. The lease and reservations are held only for the pull and
  are released when the dialog opens: the crew reads the local copy, is a separate personal
  session and nothing of it is written back to the shared session. A session locked by someone else or open in
  another window is refused before anything is pulled or locked. `n` in a team workspace only
  says that crews live in Personal.
- The console header shows the frag mark, title and a right-aligned filled state pill, followed
  by elapsed work, tokens, approvals and `esc Back`. The pill identifies routing, planning,
  task execution, testing, review, wrap-up, waits, pauses and completion. The title shortens
  first.
- The left column has rounded Roles, Tasks and Crew panes. Roles show the current state, agent
  badge, model, effort, token total and recent activity. Each role is a block with a bar in its agent's
  color; its first line holds the name, a thin dim rule and the state. An off role is one dim line. The
  selected role has a highlighted name. The activity lines go first when the column is short, then the
  pane scrolls to the selected role. Running subagents come from unmatched
  starts in the current turn. Planner activity shows the plan version, task count and clock.
  Tasks show completion, level, tries and line counts from the recorded diff. Chat and Plan
  identify the agent, model and effort that actually ran. Crew shows folder,
  tracking (`nothing is tracked` with changes off), approvals, totals, any continued session and
  the live quota table. Short or narrow
  terminals use two summary rows, compact tabs and, at very low heights, borderless input and cards.
- The body border carries `1 Chat`, `2 Plan`, `3 Diff` and `4 Roles`. A new plan opens its tab
  and Plan shows an empty-state hint until one exists. Chat renders agent messages and expanded
  reports as styled terminal Markdown (headings, bold, italic, inline code, lists, quotes, tables
  and code blocks) and collapses multi-line approval requests to one expandable line (`▸`). Plan
  tasks start expanded with Markdown rendering and support `↑↓`/`j`/`k`, `PgUp`/`PgDn`, `Home`/`End`,
  `[`/`]` task jumps, `enter` to fold/expand one task and `c` to fold/expand all. Question, approval,
  rate limit, picker and confirmation cards sit above the Message pane. The pane shows the
  recipient and grows up to four text rows.
  `alt+enter` inserts a line, `↑` recalls history, and `tab` toggles panel focus or completes
  a selected role or file from the `@` list. At the start of the message a role addresses it.
  File choices insert a folder-relative path. The file list searches tracked and non-ignored
  untracked files with the shared path finder and excludes protected files. Panel keys `1`–`4` change tabs, `p` pauses, `r`/`R` select the role in the
  sidebar, and `a m e o` change it (in Diff, `m` merges when offered). The footer shows keys
  for the active pane, including `/pause` in Message while running. `F1` opens Crew keys anywhere.
  `?` types a literal question mark in text fields and picker filters, and opens Crew keys in
  the panel and on non-text cards. `esc` returns to the list while the crew runs. Unsent input stays with
  the crew. Typing `/` opens the command list with a description and current value for each row.
  Typing filters the list, Up and Down choose a row, and Enter opens its choices or input.
  Commands include `/changes /approvals /questions /routing /preset /agent /model /effort /role
  /subagents /rename /pause /resume /steer /stop /fix /undo`. They use the crew engine's
  command inbox. `/resume` offers Resume crew (restart if stopped) and Resume with message.
  `/resume <text>` sends the message directly. For a paused or stopped crew this abandons the
  interrupted turn and queued retries, clears rate-limit waits and starts a fresh Coordinator turn
  with the user's text. Existing tasks and changes remain. Both resume paths check Git HEAD and
  refuse to continue an interrupted fixture write. Role commands open a role list first, then
  the live agent, model, effort or subagent list, or the on/off choices for optional roles.
  Undo requires typing `undo`.
  `ctrl+v` reads an image using `wl-paste`, `xclip`, `pngpaste` or `osascript` under a shared
  deadline (`esc` cancels an in-flight read; timeouts and >5 MiB responses fail immediately). Pasting
  or picking an image path (including `./` relative paths) also attaches it. The Message pane shows
  `[image 1 · 1101x141]`; Backspace at the start of the field removes the last attachment. A message
  can attach up to ten PNG, JPEG, WebP or GIF files of at most 5 MiB each, and each turn forwards at
  most the ten most recent goal images. Protected files (including through symlinked frag data roots)
  and symbolic links are rejected. Files with multiple hard links are also refused to prevent aliases of protected files.
  The session keeps private copies (0600) until purge. Claude receives image content blocks,
  Codex receives verified `localImage` items, and Agy receives ACP image blocks. When the Coordinator
  delegates, roles receive the goal's images along with the user's message.
  F2 opens scrollable picker details. Refreshing a catalog requires renewed confirmation.
- Chat reuses unchanged lines across redraws and unrelated database refreshes. It projects events into role-turn blocks. Each turn is a rounded card in its agent's color. The
  top border gives the role, model, effort, task number, retry and local clock. Older turns fall back
  to the current role configuration. At narrow widths the header drops model and effort and tools use
  less padding. The user's own messages and answers start with two spaces and a bold green `❯`
  on a full-width background. Wrapped lines align with the text. A shaded blank line pads each
  edge inside the block and an unshaded line separates it from adjacent content. Chat panes four
  rows high or shorter omit the blank lines. This is the only RGB style. On true-color terminals with color enabled,
  frag queries the background once at startup (OSC 11 followed by DA1, up to 100 ms). It keeps the
  default foreground and mixes the background 12% toward white on dark themes or black on light
  themes. Without a usable reply or true color, the text is white on dark gray. `NO_COLOR` uses
  bold alone. If DA1 is missing, the input loop filters late replies for up to two seconds.
  Messages and questions wrap by grapheme and display width. Long engine reports fold after 12 lines.
  Tool rows show a short name and a readable argument. Every finished tool has a result, even if
  another tool finishes first. History lookup reports the number of turns returned. A Codex
  patch shows each file separately with its additions and removals. Subagents show nested
  tools and report their tool count and tokens. Test and review verdicts, handoffs, questions
  and approvals have their own markers. frag events use single dim rules. Setup role changes
  produce no log entries before the first user message, and consecutive changes to the same
  role appear as one line with the latest settings. A memory pass appears as one dim result
  line that opens to show its report.
  Within each role card, two or more consecutive steps fold into a single line showing the
  count, breakdown and latest unfinished tool. Steps include tools, thinking, progress and
  approvals. An approval and its answer count once. A single step appears directly. Antigravity's
  ACP thought chunks form a thinking row. An ordinary Antigravity message immediately before
  a tool call in the same turn becomes a progress note. Codex `commentary` messages are suppressed
  whenever the turn produces a `final_answer`, and Chat keeps only the final reply when an earlier
  message immediately precedes it across hidden handoff tools.
  `enter` on a group shows or hides its steps. Thinking and progress start as one-line previews.
  They open individually with `enter`, as do tools with details and long or multiline approvals.
  In the Chat panel or Message input, `Ctrl+O` expands all steps across roles. Individual steps
  and groups can still be folded. Pressing `Ctrl+O` again clears open details and folds all groups.
  Role narration, the Executor's `crew_done` summary and verification, and test and review
  findings appear in full as Markdown. Repeated closing messages appear once. These outputs
  stay visible between groups and fold with their role header.
  Only role headers and rows with details are selection stops. `enter` folds or unfolds a turn
  at its header, showing a one-line summary when folded. On a detail row it opens or closes
  tool arguments, output and diffs, or other folded details. Prose scrolls without a selection
  stop, including long messages recovered from the role transcript. `↑↓` move to the next stop
  if it is in view or just beyond the edge, or scroll one line; they stop at the first and the last
  row. The selected row is highlighted over its whole width. `pgup` and `pgdn` scroll a page
  even while the Message box has focus. `home` and `end` go to the ends while Chat has focus.
  Chat follows new rows at the end and keeps the view and selection in place while reading
  earlier rows. `f` filters by role or subagent. Plan shows its version, the Planner's turn settings, time and task count.
  Tasks show status or line changes, wrapped details, verification, attempts and recorded verdicts.
  `↑↓` scrolls and `enter` folds or expands selected task details. Text sent while Plan is open is a
  plan change for the Coordinator.
  Diff lists tasks and their files with line counts, plus snapshot or Git branch details.
  The selected patch sits beside the list, or below it in a narrow pane. It marks files outside
  the crew folder and scrolls with PgUp/PgDn. `u` requires typed confirmation for snapshot file
  or task undo and Git task revert. Git merge, keep and discard use `frag crew finish`.
  Roles shows role, agent, model, effort, access, enabled subagent count, context, tokens and sidebar
  state in a table that drops columns as space shrinks. The selected role shows its session, prompt
  source, enabled subagents, last task and state with any pause reason. `pgup` and `pgdn` scroll details
  when space is tight.
  `a m e o p ^s s` change agent, model, effort, on/off, prompt, preset, subagents. Saving a
  preset under an existing name asks for a second `enter`. The role a crew waits on you for shows
  `waiting`.
- Cards above the input: question card and approval card (see above). A crew owned by another
  frag process opens read-only.
- Quit guard: `q` / `ctrl+c` with running crews opens the Quit dialog. `k` pauses every crew hosted here (agents shut down, state saved) and quits; `esc`
  cancels. In the list `k` on a hosted crew row stops it (confirmation).
- Notifications: `[crew] notify` (default false). When true, `notify-send` runs when a crew starts
  waiting for you (`frag crew needs you`), finishes (`finished`), or pauses at a stall
  (`paused: stalled`); other pauses do not notify. A missing
  binary is ignored.
- Crews are hosted on threads of the TUI process under the crew's session lock and take commands
  from the same DB inbox as the CLI.
- Mock fixture mode: with `FRAG_CREW_MOCK_SCRIPT=<file>` the TUI creates crews with the mock
  driver, asks no agent for models and gives the live service mock quotas and models
  (`FRAG_LIVE_MOCK=<file>`: `{"claude": 41, "codex": "reason"}` sets a 5h percentage or a failure,
  read on every fetch). For tests and the tmux check
  (`tests/fixtures/crew/tmux-console.json`); never set it for normal use.

**Settings Roles tab.** "<Role> default" rows edit `[crew.roles.<role>]` (`a` opens
the live agent picker, `m` and `e` open the live model and effort pickers, and
`x` restores the built-in default). "<Role>
prompt" rows open `roles/<role>.md` in `$VISUAL` / `$EDITOR` (a missing file starts from the
additions template with the built-in prompt quoted in an HTML comment). User presets list with
`r` rename and `x` delete (asked twice). Role spec and preset changes go through `config.toml`
editing that keeps comments, checks that the file and `[crew]` still parse and first writes
`config.toml.bak.<epoch>`.

**Team workspaces.** Press `p` on a personal crew to share a read-only snapshot (§16.4).
The dialog previews Gate 1 and offers redaction and diffs. A snapshot that cannot be built shows
as an error in the dialog and blocks sharing (redaction does not unblock it). Role sessions cannot
be shared independently. Enter on a remote crew row pulls its data into frag's SQLite crew tables
and opens the team console; Enter on a pulled crew loads a newer synced version first. The remote
preview and search treat role labels (`executor`) as replies and `tool:<role>` rows as tools.
Chat, Plan, Diff and Roles use the saved snapshot. Roles displays the saved role configuration
without reading prompt additions from the reader's machine. The console disables input,
cards, undo, merge, role edits and preset saves. frag never hosts an engine for a team crew.
`frag crew show` and `frag crew log` can read pulled crews. Role MCP connections remain scoped
to Personal and reject bindings to pulled crews.

**CLI.** `frag crew new` (`--title`, `--cwd`, `--preset`, `--changes`, `--track`, `--approvals`,
`--prompt`) starts the configured role drivers and keeps the foreground engine running. `ls
[--all] [--json]` lists crews, newest activity first: id, title, status, tasks done/total, current
task, approvals, changes mode, last activity; `--all` adds crews whose session is archived (as
`frag ls`). `show <id>` and `log <id>` read saved progress; agents stream text into one log row per
message. `log <id> --follow` (`-f`) polls the DB and prints new event rows until the crew is
stopped or done; Ctrl-C ends the follow and leaves the crew as it is. `run <id>`
continues a stopped or paused crew with compatible native sessions or seeded new sessions (and
waits for a known rate-limit reset). On a done crew with an interrupted memory pass, `run` clears
the stale pass, records the interruption and exits with status `done`. `message <id> <text>`
(start with `@role` to address another role), `answer <id> <request> <text>`
(also allow or deny for a permission request),
`approvals <id> <auto|ask|bypass>`, `pause`, `resume`, `stop` (clears the queue), `undo <id> <task>
[--path] --confirm undo`, `finish <id> merge|keep|discard` (discard needs `--confirm discard`). With a
running engine the commands go through the DB inbox; without one they act directly. Stop and pause
can interrupt post-handoff draining. The hidden `--driver mock --script <file>` option and
`frag crew mock` use a fixture.

**MCP crew tools.** `frag mcp` crew tools need `FRAG_CREW` and `FRAG_ROLE` naming a crew and an
enabled role. Real crews also require `FRAG_CREW_DRIVER` and the role's session ID. In ordinary
turns, every role lists `crew_status`, `history_*`, `memory_query`, `memory_read` and
`memory_topic`, plus its own:
Coordinator `crew_run`, `crew_set_tasks`, `crew_task`, `crew_ask_user`, `crew_answer`; Planner
`crew_submit_plan`, `crew_ask`; Executor `crew_done`, `crew_ask`; Tester `crew_diff`, `crew_test`,
`crew_ask`; Reviewer `crew_diff`, `crew_review`, `crew_ask`. `memory_write` and `memory_feedback`
are available to the Executor and to the Coordinator during its memory pass. The Coordinator's
stable discovery list includes both sets of tools, and each call checks the current turn's grant.
`crew_status` accepts an optional task number and returns the details, full reports and findings,
and user messages and decisions without the ordinary MCP output cap. Later Coordinator history
seeds omit memory-pass turns. The grant requires the matching driver
and a live pass owner. Memory writes and feedback hold the pass closure lock, then recheck
the grant immediately before each Markdown rename or SQLite salience commit. A crash can
still land between that final check and publication because the owner lock and the filesystem
or SQLite commit are separate operations. A note published while the grant was live can be
indexed afterward. A write that supersedes several notes publishes each file separately.
Crew tool calls during the pass are rejected without a follow-up. Team workspace tools are
off and a `workspace` argument other than
`personal` is refused. The pass saves local notes through the personal scrubber and reports
the redaction count in the tool result when it finds secrets. Team firewall quarantine applies
to remote publishes. Calls write rows of the role's own crew only. A driver-bound connection can
list tools between turns; calls require an active turn for its role and the matching driver ID.

**Config.** `[crew]`: `approvals`, `changes`, `test` (`auto`/`off`), `review` (`auto`/`off`),
`memory` (`auto` by default, `off` to skip the pass),
`questions`, `max_questions_per_task` (3), `max_tries` (3),
`notify` (false), `stall_minutes` (10, 0 = off), `fresh_context_pct` (70,
0 = off, at most 100), `snapshot_max_files` (20000), `snapshot_max_file_mb` (5). `[crew.roles.<role>]` (`agent`, `model`, `effort`, `subagents`) and `[crew.presets.<name>]`
(role = spec string). An omitted or empty `model` uses the agent's default, and an omitted
or empty `effort` lets the agent choose. Unknown keys are rejected.

**Live checks (Phase 2b).** Authenticated checks used read-only credential mounts and disposable
frag homes. Claude Haiku 5.5 low completed a snapshots task through Executor, Tester and Reviewer,
with role history and undo. A separate Claude run captured and undid an edit outside the tracked
roots. Sensitive role questions reached a second CLI process and the answers reached the Executor.
Switching ask, bypass, ask gave the Executor fresh sessions and restored a host permission prompt.
Round 2 (36 turns): Claude Git mode accepted a task after Tester and Reviewer, created one commit
with the crew trailer and discarded the branch, restoring the original bytes. An authenticated
stop at a pending Edit left the file unchanged. `frag crew run` started a fresh Executor whose
seed carried a marker from the old transcript; it reused the marker, completed the edit after host
approval, and snapshot undo restored the file. The routing scorer gave Haiku 5.5 low 19/20; the
status-only case still called `crew_status`. Codex GPT-6 Luna low completed the handoff for an
outside-root update and undo restored the exact bytes. Antigravity Gemini 4 Hydrogen low edited and
reread the tracked file and requested `frag/crew_done` with valid arguments; frag denied the ACP
permission in that run, and the scoped approval fix passed protocol tests.

**Live checks (Phase 4).** In the disposable CLI jail, Agy Hydrogen low edited and reread the
tracked file, then used the scoped approval path to submit `crew_done`. frag accepted the task.
Claude Haiku low denied Explore, general-purpose and a shared subagent through `Agent(name)`
rules and ran the allowed namespaced plugin subagent. Switching the waiting Executor from Claude
to Codex started a new process whose seed contained the original transcript marker. Codex
recovered it, but its own MCP approval policy blocked its `crew_done` in auto mode. Codex treats
MCP tools without annotations as destructive and refuses them under approval policy `never`, so
frag's own MCP server entry in a Codex role sets `default_tools_approval_mode = "approve"`. A
Codex write role in `auto` or `bypass` sets it on the shared MCP servers too; in `ask` and in
read-only roles they keep Codex's default. A Codex-only crew in auto mode then finished a task
in 4 turns. Phase 10 confirmed a Codex Executor in `auto` called an unannotated shared MCP tool
and completed its task. In `ask`, Codex sends the driver an `mcpServer/elicitation/request` form
tagged `mcp_tool_call`. frag shows a permission card and answers for that call only. The jailed
check confirmed the tool ran after `frag crew answer` and the crew finished.

Codex returns Unix seconds in `account/rateLimits/read` and `account/rateLimits/updated`. On a
terminal quota error, the driver uses the latest reset across exhausted windows, querying the
app-server when it lacks a usable update. Agy uses a relative reset time when its ACP quota
message includes one. Without a usable reset, the role stays paused. No live check hit quota.

**Open.**
- Codex and Agy follow subagent scope instructions when some subagents are allowed. Claude
  enforces scope through deny rules; Codex with none allowed has no agent tools.
- Live pause and resume at a naturally occurring quota reset.
- Phase 5 is done (tasks 8 to 12): crew processes are headless. `o`, `n`
  without a crew, `frag new`, `frag resume`, the interactive launch path, `write_native`, the PTY
  host, the detach key, `[bg]` rows and `allow_bypass_permissions` are gone. Direct
  `frag claude|codex|agy` pass-through runs outside the crew and TUI (§9.2).

## 17. Initial content (seed)

Sources, read-only: `~/.config/opencode/` (`AGENTS.md`, `memory/`, skills `caveman*` and
`english-output`), `~/.claude/` (`CLAUDE.md`, `agents/`, `projects/*/memory`), `~/.codex/memories/`. The seed is a copy; sources stay untouched.

- **`AGENTS.md`**: language (think in English; reply in Slovak without diacritics when the user
  writes Slovak; code, comments and commits in English; every agent, D3); response style
  (caveman, default level full, every agent, D2); token economy; authorization and safety; work
  folder (`~/Work/<task>/` for scripts, diagnostics, logs and drafts, D1); memory use and
  maintenance; project routing (`~/Work`, flea, streamer-launcher).
  Behavioural notes move here from memory: a question means answer only; show drafts before
  posting; test PR changes locally before pushing; `file.bak.<epoch>` before config edits; back up
  live state before tests; preserve sources until a migration is verified; privileged commands per
  the omarchy skill; recheck live state for status questions; check the lock screen before `wtype`.
- **`overlays/claude.md`**: subagent types and rules, mods folder, plans folder, Claude via mise.
- **`overlays/codex.md`**: Codex specifics (initially only the memory note).
- **`memory/`**: `MEMORY.md` index; `desktop/`, `gaming/`, `home-server/`, `android/`, `cloud/`,
  `projects/{work,flea,streamer-launcher}/`, `tools/claude.md`, and `archive/codex/`
  (`raw_memories.md`, `rollout_summaries/`; never read automatically).
- **`skills/`**: `english-output` (both agents), `caveman*` (Codex only).
- **`agents/claude/`**: `code-reviewer`, `log-triage`, `test-runner`.

## 18. Safety and privacy

- `frag.db` holds full transcripts, secrets included: mode 0600, never in git, never sent anywhere.
- Agent CLIs and configured workspaces can use the network. LLM memory capture and
  consolidation send their prompts through the configured memory commands. The optional
  `[memory.embeddings]` client defaults to loopback unless `allow_remote = true`.
- `src/memory/privacy.rs` and `crates/frag-privacy` scrub/block secrets (API keys, auth headers,
  PEM keys, credentialed URLs, env secrets, high-entropy strings, and `[memory] redact_patterns` /
  workspace `extra_patterns`) before memory notes are indexed or uploaded to a remote workspace
  (dual-gate Gate 1 client + Gate 2 server; Gate 1/2 errors report rule + line only, never raw
  secrets). Remote workspace tokens (`workspaces.local.toml`), sync state, and session lock leases
  are stored with mode `0600`, and remote URLs require `https://` outside loopback unless
  `--allow-insecure-http` is explicitly configured.
- `frag rm` moves the frag session to trash (frag records only by default).
- Native deletion (`frag rm --native`, or the option in the TUI delete dialog) happens only after
  an explicit interactive confirmation that lists every native file (D5). There is no `--yes`
  flag and the MCP server exposes no delete tools, so an agent cannot delete sessions on its own.
  Native files move to `~/.local/share/frag/trash/<id>/` and can be restored until purge. Only
  the files the user confirmed move: if the session's files changed while the prompt was open,
  nothing moves and the user has to confirm the new list.
  When a move crosses filesystems or exclusive rename is unavailable, trash and restore copy
  to a free name and sync the copy before removing the source.
- Restoring preserves any occupied directory entry (e.g. sync brought back an older copy):
  that file and its manifest entry stay in the trash, frag reports it, and the trash directory
  goes only once nothing is left in it.
- A native session id must be a hyphenated UUID (as in the agents' file names). Ingest skips
  other transcripts.
- `frag show` escapes control characters (newline and tab stay), so a
  transcript cannot drive the terminal.
- Codex native deletion leaves the thread's index row in `state_5.sqlite`, because frag never
  edits Codex databases. Codex then reports "no rollout found" for that thread (S8); the
  confirmation dialog says so.
- Trash is purged after `trash.purge_after_days` (default 30). **Purging is irreversible.**
- Every destructive TUI action requires an explicit confirmation.

## 19. Tech stack

`Cargo.lock` records the dependency versions tested for offline builds across the workspace.

Rust (edition 2024), ratatui + crossterm, clap, rusqlite (bundled, with FTS5), notify,
serde / serde_json, toml, uuid (v4 for Claude ids, v7 for Codex ids), ulid (frag ids), rmcp (MCP
over stdio), directories, anyhow / thiserror. One binary, installed with `cargo install --path .`
first and a PKGBUILD later.

```toml
# ~/.config/frag/config.toml
[agents.claude]
default_model = "opus"
default_effort = "high"
chars_per_token = 2.3

# Every agent: model and effort default to its most recently active segment (a pick in
# frag or a native /model change). default_model / default_effort pin them instead.
[agents.codex]
default_effort = "low"
chars_per_token = 3.5

[skills.caveman]
agents = ["codex"]

[trash]
purge_after_days = 30

[memory]
auto_capture = true
llm_extract = "auto"          # auto | manual | off
llm_command = ["claude", "-p", "--model", "haiku"]
llm_fallback_command = ["codex", "exec", "--ephemeral", "--skip-git-repo-check"]
min_turns = 2
min_llm_turns = 4
half_life_days = 45.0
cold_threshold = 0.20
hard_delete_after_days = 180

# Optional local semantic embeddings (Ollama / LM Studio)
# [memory.embeddings]
# endpoint = "http://127.0.0.1:11434/v1/embeddings"
# model = "bge-m3"
```

On upgrade, `[transfer] summary_command` supplies `[memory] llm_command` when the new key is
unset. Likewise, `[transfer] fallback_summary_command` supplies `[memory] llm_fallback_command`.
Each explicit `[memory]` key takes precedence. Empty arrays disable the corresponding command
in either table. Other legacy transfer settings are ignored. `frag doctor` names any old command
keys present and where to move them before removing `[transfer]`.

## 20. Reference material to reuse

- `~/opencode-work/session-import-pilot/bulk_import.py` (class `Converter`), `pilot.py`,
  `upgrade_tools.py`: working parsers for Claude JSONL and Codex rollouts (deduplication of
  streamed rows, tool call/output pairing, images, compaction boundaries, tool-name mapping),
  with tests. Port the logic to Rust and reuse the cases as fixtures.
- Codex's own Claude import from 2026-09-13 (threads with source `vscode`), e.g.
  `~/.codex/sessions/2026/09/13/rollout-2026-09-13T12-48-20-01a09a61-ddfb-71f3-ac7c-3ce0afebe89b.jsonl`:
  a Codex-accepted rollout that carries foreign history as text (`[external_agent_tool_call: …]`).
- `~/.codex/herdr-agent-state.sh`: Codex hook payload fields (reference only; frag uses no hooks).

## 21. Spikes (before M1)

- **S1** Claude native session creation: find the minimal JSONL that `claude --resume`
  accepts when opening shared history.
- **S2** Codex native session creation: verify that `codex resume <uuid>` opens a rollout
  without a `state_5.sqlite` row.
- **S3** Codex per-launch overrides: `-c developer_instructions`, `-c mcp_servers.frag.*` and
  `-c features.memories=false` work, and `config.toml` stays unchanged (checksum).
- **S4** Claude per-launch flags: skills from `--plugin-dir` are visible; `--settings
  '{"autoMemoryDirectory":…}'` redirects auto memory (exact semantics: one directory or a root);
  `settings.json` stays unchanged.
- **S5** Codex skills via the catalog: the agent reliably reads `SKILL.md` when a skill applies.
- **S6** Token estimate calibration against usage logs (10 sessions per agent).
- **S8** Codex native deletion: how Codex behaves when a thread's rollout file is gone (resume
  picker, `codex resume <uuid>`). Decides whether Codex native deletion is enabled.

**Results (2026-11-27)**: S1, S2, S4, S5, S6, S8 passed as described in §8–§9 and §18. S3
passed except that Codex does not pass env vars to MCP servers (fixed by the `--session` argument).
Spike scripts: `~/Work/frag-spike/`.

## 22. Milestones

- **M0** Adapter and launch spikes.
- **M1** Store, ingest, read-only adapters, initial backfill (`frag index`), `frag ls / search / show`.
- **M2** TUI, per-process injection, shared-layer seed (launching new and resumed sessions
  shipped here, replaced by crews in Phase 5).
- **M3** MCP server for session history.
- **M4** `frag watch`, further adapters (parallel sessions: crews, §16.5).

## 23. Decisions

- **D1** Agent scratch files (scripts, diagnostics, logs, drafts) go to `~/Work/<task>/`.
- **D2** Caveman response style is on by default in every agent, Codex included.
- **D3** Slovak replies without diacritics in every agent, Claude included.
- **D4** Claude Opus context window: 1M tokens.
- **D5** Native sessions may be deleted, only with the user's explicit confirmation for each
  deletion.
