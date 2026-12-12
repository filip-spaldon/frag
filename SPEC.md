# frag — Specification

Status: draft v0.1 · 2026-11-27

## 1. Purpose

frag is a single-binary TUI/CLI that is the source of truth for AI coding-agent sessions.
It creates, resumes, searches, archives and deletes Claude Code, Codex and Antigravity sessions.
Every agent runs with one shared set of instructions, skills and memory.

## 2. Goals

- **G1** One place to create, continue, search, archive, reopen and delete sessions of all agents.
- **G2** Resume the last native segment of a session and keep its full indexed history available,
  including tool details and old segments from other agents.
- **G3** One shared layer (instructions, skills, memory) for every agent launched through frag,
  versioned in git.
- **G4** Token-efficient: only what is needed enters the context; the rest is fetched on demand
  with hard caps.
- **G5** Local and private: transcripts never leave the machine and never enter git.
- **G6** Agent-agnostic core: adding an agent means adding an adapter.

## 3. Non-goals (v1)

- Agents other than Claude Code and Codex (the adapter trait keeps the door open: OpenCode,
  Gemini CLI, ...).
- Replacing agent UIs: frag launches the real `claude` / `codex` TUIs.
- Syncing sessions between machines.
- Running several agents in parallel inside frag (later, via herdr or tmux).

## 4. Hard requirement: non-invasive

frag must not change how Claude Code or Codex behave, and must not change their settings.

- **N1** frag never creates, edits or deletes agent configuration or global agent state. Protected
  paths include: `~/.claude/settings.json`, `~/.claude/CLAUDE.md`, `~/.claude/skills/`,
  `~/.claude/agents/`, `~/.claude/projects/*/memory/`, `~/.claude.json` (MCP registrations),
  `~/.codex/config.toml`, `~/.codex/hooks.json`, `~/.codex/AGENTS.md`, `~/.codex/skills/`,
  `~/.agents/skills/`. No hooks are installed.
- **N2** Launching `claude` or `codex` directly works exactly as it does without frag.
- **N3** Everything frag adds is passed per launch (CLI flags, env vars) and dies with the
  process (§9).
- **N4** Agent data is read-only for frag, with one exception: native session files may be
  deleted, only after the user's explicit interactive confirmation (§18). frag never modifies
  or writes an agent transcript, and never writes an agent database (e.g.
  `~/.codex/state_5.sqlite`, `~/.codex/thread_history_1.sqlite`). Opening a shared workspace
  session starts a crew seeded from the session's history in frag's DB (§16.5); no native
  session file is written (Phase 5 task 8).
- **N5** The user's own agent configuration (CLAUDE.md, plugins, hooks, Codex config) keeps
  applying inside frag-launched sessions. frag adds; it never removes or overrides.
- **N6** `frag doctor --protected` checksums the protected paths before and after a launch and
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

`~/.local/share/frag/` is created with mode 0700, `frag.db` with 0600.

`generated/` holds per-launch artifacts, regenerated when sources change (mtime check at each launch):

- `claude/instructions.md`: `AGENTS.md` + `overlays/claude.md` + the frag tools block
- `claude/plugin/`: `.claude-plugin/plugin.json`, `skills/` (symlinks to config skills scoped to Claude), `agents/`
- `claude/mcp.json`: the frag MCP server definition
- `codex/developer_instructions.md`: `AGENTS.md` + `overlays/codex.md` + the frag tools block +
  skills catalog (§16)

The frag tools block (`render::FRAG_TOOLS`, ~90 tokens) is built in and goes to every agent: when
the user refers to earlier work, `history_search` with `all_sessions=true` and `history_show`
come before grepping files or backups; facts start with `memory_query`; a note's
`origin_session` opens with `history_show`; `memory_write` saves verified lessons. The MCP
server's `initialize` instructions say the same in one paragraph.

## 8. Agent adapters

```rust
trait Agent {
    fn id(&self) -> &'static str;                                   // "claude" | "codex"
    fn discover(&self) -> Vec<PathBuf>;                             // native transcript files
    fn parse(&self, path: &Path, from: Offset) -> Result<Parsed>;   // incremental, tolerant
    fn launch_new(&self, o: &LaunchOpts) -> Command;
    fn launch_resume(&self, native_id: &str, o: &LaunchOpts) -> Command;
    fn identify_new(&self, l: &LaunchRecord) -> Option<NativeRef>;  // native session created by a launch
}
```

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
  Ingest reads frag's Claude home `history.jsonl` incrementally (its `ingest_state` offset, also
  after each Claude launch poll) and stores each `/btw` question with answer NULL, id
  `claude:<session id>@<ms>`; frag shows "answer not saved by Claude Code".
- **Thinking blocks** are signed. frag stores the plain thinking text when present.
- **Launch**: `claude --session-id <uuid> --model <m> --effort <e>` plus the injection flags (§9).
  Resume: `claude --resume <uuid>` plus the same flags.
- **identify_new**: trivial, the session id is pre-assigned with `--session-id`.
- **Native write (S1, verified)**: records with only `type`, `uuid`, `parentUuid`, `sessionId`,
  `timestamp`, `cwd` and `message` are accepted by `claude --resume`. User content may be a
  string; assistant content is a list of `text` blocks. Resuming appends to the same file and keeps
  the session id.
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
- **Launch**: `codex -C <cwd> -m <m> -c model_reasoning_effort=<e>` plus the injection overrides
  (§9). Resume: `codex resume <uuid>` plus the same overrides.
- **identify_new**: wait for a new rollout whose `session_meta.cwd` equals the launch cwd and
  whose timestamp is at or after the launch time; the first unclaimed match wins. frag never
  starts two Codex launches in the same cwd within 5 s.
- **Argument size**: `developer_instructions` is passed inline, so it must stay under 100 KiB
  (Linux `MAX_ARG_STRLEN` is 128 KiB). `frag doctor` warns.
- **Native write (S2, verified)**: every record needs a top-level `ordinal` (0, 1, 2, ...) next
  to `timestamp`, `type` and `payload`; `session_meta.payload.history_mode` is `"paginated"`.
  Without ordinals Codex fails with "final paginated rollout record ... is missing an ordinal".
  Layout per turn: `event_msg` `task_started` (`turn_id`), `response_item` messages (`input_text`
  for user, `output_text` for assistant), `event_msg` `task_complete`. The model reads the
  `response_item`s, but the Codex UI (0.172) draws the history only from `event_msg`
  `item_completed` records, so every message also gets one: `item` `{"type":"UserMessage",
  "content":[{"type":"text","text":…,"text_elements":[]}]}` or `{"type":"AgentMessage",
  "content":[{"type":"Text","text":…}],"phase":"final_answer"}`, with `thread_id`, `turn_id`,
  `started_at_ms` and `completed_at_ms` (verified in an isolated `CODEX_HOME`: without them a
  resumed workspace session shows an empty screen). `codex resume <uuid>` finds
  the file by its id without any `state_5.sqlite` row and registers the thread itself, so frag
  still never writes Codex databases. Resuming appends to the same file.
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
  `identify_new` never picks a side chat. A side chat without `forked_from_id` is skipped like a
  subagent.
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
- **Launch**: `agy --model=<id> --effort=<e>`; resume `agy --conversation=<uuid>` (validated as
  a UUID). Every Agy launch (new or resumed) gets its own `--log-file` and pins `--model` when
  any model is known, so another Agy window changing `settings.json` cannot switch this session's
  model live. For fresh launches, frag binds the segment to the id in the child's
  "Created conversation <id>" line, not by cwd and time. On poll and exit, frag reads the last
  `Propagating selected model override to backend: label="..."` line from that launch's log and
  records the session's own model and effort on its segment (other agents also record their launch
  model when a new segment has none yet).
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
- **Models**: frag caches `agy models` from its signed-in profile to resolve saved model ids,
  display labels and exact effort variants at launch.
- **Native write**: a new conversation database with synthetic text steps, published by hard
  link after its segment and ingest state are registered (a concurrent scan never sees an
  unregistered file). Verified with Agy 1.5.21: both sides of the chat are shown and the model
  answers from them.
- **`/btw`** (1.5.27): a separate conversation database `<side id>.db` with the same schema.
  `trajectory_meta.trajectory_type` is 22 (normal: 4); `parent_references` holds one protobuf row
  whose field 6 is the parent conversation id (field 2 the last copied parent step). The steps
  start with a byte copy of the parent's steps, then a boundary step (`step_type` 101 with
  `"side_question_boundary"` in field 114.3), then the question (14) and answer (15); follow-ups
  are further pairs. Only the steps after the boundary are read (id `agy:<side id>#<n>`).
  Agy deletes the database as soon as the overlay is dismissed or the agent exits, so while an
  Agy launch runs (TUI-hosted and CLI), a watcher thread with its own store connection polls the
  conversations folder every 2 s for databases changed since the launch, reads the side ones
  read-only and stores their questions; it makes one last pass when the agent exits, before the
  exit ingest. Outside a frag launch, a side question is caught only by an index run while its
  overlay is open. A side database without a parent reference is skipped.
- **Login**: `frag login` → Agy runs `agy` in frag's home; Agy has no login-status command, so
  the state shows as unknown.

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

## 9. Per-launch injection

### 9.1 frag's agent homes

frag runs every agent in a home of its own, so a frag-launched agent never reads the user's own
setup: `CLAUDE_CONFIG_DIR=~/.local/share/frag/env/claude` and
`CODEX_HOME=~/.local/share/frag/env/codex` (also for LLM memory capture and consolidation). The homes hold the
agents' login (one login per home: `frag login claude`, `frag login codex`), their sessions and
what frag gives them, synced from the shared layer at every launch:

- Claude: `[agents.claude] allow_bypass_permissions = true` adds
  `--allow-dangerously-skip-permissions`: bypass permissions becomes one more stop in the
  shift+tab cycle, never the starting mode.
- Claude: `settings.json` = `claude/settings.json` of the shared layer plus
  `autoMemoryDirectory`; `skills/` = links to the shared skills given to Claude; `agents/` =
  copies of its subagents (Claude ignores linked agent files). Instructions come per launch
  (`--append-system-prompt-file`), MCP servers too (`--mcp-config`: shared and `frag`).
- Codex: `config.toml` = `codex/config.toml` plus `features.memories = false`; `AGENTS.md` =
  shared rules, the Codex overlay and the subagent catalog; `skills/` = links to its skills.
  MCP servers per launch (`-c mcp_servers.…`).

Plugins: frag's Claude has its own plugin store (`plugins/`, installed from the marketplace inside
frag's Claude or copied by `frag setup`). Its skills and agents reach Codex: Codex links each
enabled plugin's skills live from the store, and its agents join Codex's subagent catalog;
Claude gets no shared copy of a skill or agent a plugin already brings. Commands, hooks, LSP and
MCP of a plugin stay Claude's, and Codex's plugins stay Codex's; the Settings' Plugins tab marks
them unsupported for the other agent. A skill an agent installs itself into its frag home (a
folder in `skills/`) moves into the shared layer and is linked back, so every agent gets it.
Codex's `hooks.json` comes from `codex/hooks.json`.

What an agent changes in its copy (a plugin installed in frag's Claude, a folder Codex trusts)
goes back to the shared file key by key before frag writes the copy again; frag's own keys stay
frag's. A skill or agent file the agent installed itself in its frag home keeps its place.
`~/.claude` and `~/.codex` are read only by `frag setup` and the Settings' copy actions.

The table below lists the flags frag still passes per launch.

All injection happens through flags and env vars of the launched process (N3).

| Need | Claude Code | Codex |
|---|---|---|
| Shared instructions | `--append-system-prompt-file generated/claude/instructions.md` | `-c developer_instructions=<rendered text>` |
| Skills | `--plugin-dir generated/claude/plugin` | skills catalog inside `developer_instructions` (§16) |
| Memory | `--settings '{"autoMemoryDirectory":"~/.config/frag/memory"}'` | `-c features.memories=false` + memory section in instructions |
| History MCP | `--mcp-config generated/claude/mcp-<uuid>.json` (`0600` temp file, removed on exit; stale unlocked files swept on launch/render) | `-c mcp_servers.frag.command="frag" -c 'mcp_servers.frag.args=["mcp","--session","<id>"]'` |
| Model / effort | `--model`, `--effort` | `-m`, `-c model_reasoning_effort=` |
| Session id | `--session-id <uuid>` (pre-assigned) | detected after start (§8.2) |
| frag session | env `FRAG_SESSION_ID` | env `FRAG_SESSION_ID` |

Claude launches also pass `--allowedTools` for the five read-only `mcp__frag__history_*` tools, so
the agent does not ask for permission to read history. Variadic flags (`--mcp-config`,
`--allowedTools`, ...) would swallow a positional prompt, so a prompt always comes first.

Codex placement (verified): interactive resume is `codex resume <id> -C <cwd> <options>`; print
mode is `codex exec --skip-git-repo-check -C <cwd> resume <id> <options> "<prompt>"`.

The frag session id reaches the MCP server as an argument (`frag mcp --session <id>`), so history
tools default to the current frag session. Claude passes its environment to MCP servers, but Codex
does not (S3), so the env var alone is not enough. All rows of this table were verified in S3–S5;
the protected paths stayed unchanged.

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
| `workspace_sessions` | `workspace?`, `topic?`, `limit=20` | read-only list of cached/remote shared session headers |
| `workspace_session_read` | `id`, `workspace?`, `turns?`, `max_tokens` | read-only shared session turns from cache or remote hub |

## 12. Ingest and sync

- **Startup rescan**: compare inode, size and mtime with `ingest_state`; parse only new bytes.
- **Live**: an inotify watcher on both roots runs whenever frag runs, including while a launched
  agent holds the terminal (frag waits as its parent process).
- **On agent exit**: a final ingest of that transcript, deterministic zero-LLM memory episode
  capture (local FTS5 sync only so exit never blocks on HTTP embeddings, plus detached background
  LLM extraction when `memory.llm_extract = "auto"` and `turns >= min_llm_turns`; §16.3), then a
  UI refresh.
- **TUI alternate-screen PTY relay (`src/bg.rs`, `src/pty.rs`)**: when an interactive agent is
  launched from the TUI, it runs on its own thread inside a background host (`src/bg.rs`): a PTY
  (`openpty`), a `vt100` virtual screen that a reader thread keeps up to date, and `SIGWINCH`
  forwarding on resize. Reattaching paints the saved virtual screen and restores the agent's
  terminal modes. `src/pty.rs` keeps the alternate-screen sequence filter (`AltScreenFilter`, which
  neutralizes `1049`/`1047`/`47` toggles) and its helpers; `pty::run` is gone.
  Exiting an agent resets terminal modes and draws the frag TUI (`syncing session…`) before
  post-exit ingest/refresh, so the underlying shell screen never flashes and no agent exit/resume
  banners leak into the main terminal when quitting frag. Phase 5 task 9: nothing starts a hosted
  agent any more (the list `o` and `n`, `frag new`, `frag resume` and the interactive launch path
  are gone); the host code stays until task 10 removes it. `frag claude|codex|agy <args>` only
  passes arguments through to the agent's own command in frag's home (`plugin install`,
  `login status`); without arguments it refuses. `frag login` still runs the agent's own login.
- **tmux window title**: during an interactive launch inside tmux (`$TMUX` + `$TMUX_PANE`), frag
  renames that pane's window to `frag: <title>` (sanitized, truncated to 24 chars of title, or
  `frag` while untitled), updates it on the 5 s poll if the title changes, and restores
  `automatic-rename on` (or the previous manual name) when the agent exits. With background
  agents the title follows the attached agent.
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

CREATE TABLE launches (                               -- launches waiting for identify_new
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
created it (`origin = frag`), when frag launched it (a `launches` row), or after `reopen`
(`sessions.keep = 1`). Ingest recomputes the per-session reasons for each changed transcript
and the copy rule once per run. Hidden sessions stay in the store: `frag ls --all`,
`frag search --all` and the TUI `hidden` view show them; `frag show` and `frag resume` take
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

**Look.** Rounded panes with the title on the border, key hints with the keys highlighted, the
selected row on a colored bar, dialogs over a dimmed screen. Colors come only from the 16-color
ANSI palette, so the terminal theme (Omarchy) decides how they look: blue for keys and focus,
bright yellow for Claude, bright cyan for Codex, yellow for hidden reasons, bright black for
borders. Palette 0, 7 and 15 are never a text color on the default background (light themes may
set them to the background color); palette 8 and 15 only appear together (the selection).
`NO_COLOR` leaves bold, italic and reversed text only.

**Session list** (start screen). Tabs with counts under the current filter: Active / Archived /
Hidden / Trash (`A`/`tab` cycles). Columns: Session (title), Agent (the agents the session lives
in, each once: `CL` for Claude, `CX` for Codex, `AG` for Agy), Folder (up to 48 columns,
shortened from the left), Turns (user prompts), Tokens (estimated size of dialog and tool
markers, shown as `22k` or `<1k`), Last active (`just now`,
`5 min ago`, `3 h ago`, `yesterday`, `4 days ago`, then a date). `s` sorts by the next column
(text A to Z; prompts, size and time the largest or newest first), `S` reverses; the sorted
column carries `▲` / `▼`, after its name or before it in the number columns. Every column keeps
room for the arrow, so no name moves or gets cut. Default: Last active, newest first. The Hidden view adds
"Hidden because" (subagent, one-shot run, no task, no reply, test prompt, shorter copy), and `r`
shows a hidden session for good.

| Key | Action |
|---|---|
| `↑↓` / `jk` | move |
| `enter` | crew row: open its console; native session: continue as a new crew seeded from its frag history (the old session stays unchanged); `[bg]` row: reattach |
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

**Crew in the list and console.** Crew rows, the New session dialog, the console, the quit guard,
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
launch. A workspace snapshot also has a local reservation held from pull and
server lease acquisition through agent exit or cancellation. Closing an idle frag window cannot
release another window's lease. Read-only history and the native CLIs remain available.

**Background agents.** A TUI launch runs the agent on its own thread, in a host with its own PTY,
a `vt100` virtual screen and a reader (`src/bg.rs`). The detach key (`ctrl+]` by default, see
Custom keybindings) puts the agent in the background: it keeps running and frag returns to the
list, where the session shows `[bg]`. Several agents can run at once. `[bg !]` means the agent
asked for attention while detached: it rang the bell, sent a desktop notification (OSC 9 except
the 9;4 progress bar, OSC 777 `notify`, OSC 99), or went quiet for 5 s after working. On detach
an agent with focus reporting gets focus-out (`CSI O`), on reattach focus-in (`CSI I`), so agents
that notify only when unfocused (Codex) do so. The header counts background agents and names the
other workspaces they run in (`3 bg (1 here, 2 Personal)`, short `3 bg`); UI text always says
`bg`, never "background". The detach
key is listed in Help, not in the footer. `enter` on a `[bg]` session reattaches: frag paints the saved
virtual screen at once, restores the agent's terminal modes (mouse, bracketed paste, focus
reporting, kitty keyboard flags) and sends `SIGWINCH` to the agent's process group. Resizing the
terminal resizes every running agent's PTY and virtual screen. The tmux window title follows the
attached agent. Delete, archive and pick are blocked on a `[bg]` session. An agent that
ends in the background is collected on the next tick (`<title> (Claude) ended`); its exit sync
(ingest, workspace flush, lease release, auto-capture) runs on its own thread. `q` or `ctrl+c`
with background agents opens a dialog: `k` stops them all (`SIGTERM` to each process group,
`SIGKILL` after 3 s), waits for their exit sync and then quits; `n` or `esc` cancels; a second
`ctrl+c` while stopping quits at once. `k` (key action `stop`, rebindable) on a `[bg]` row or in its
detail screen stops that one agent after a confirm (`y`/`enter`; `n`/`esc` cancels): `SIGTERM`, `SIGKILL`
after 3 s, the row shows `[bg …]`, and a second `k` kills at once; the session syncs and is reported
as ended. On any other row `k` keeps moving up (or scrolling). Interactive launches are gone (Phase 5 task 9), so
no new `[bg]` agent appears.

**Known conflicts.** `ctrl+b` was the first default; it collides with tmux prefix `C-b` and
Claude Code's own `ctrl+b`, so the default is `ctrl+]`. Node agents do not repaint on `SIGWINCH` without a size change; the restored virtual screen covers that.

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

**New session**: agent, folder (default: current dir; `~` expands), optional title (otherwise the
first prompt or Claude's `ai-title`), using the agent's remembered or default model and effort.
The folder is green with `✓` when it exists and red with `✗ does not exist` / `✗ not a folder`
otherwise. Starting with a missing folder asks "Create it?": `y` creates it and starts, `n` goes
back.

**Rename session** (`e` in the list or detail view, or `frag rename`): updates the session title in
frag's store and marks it named (`sessions.named = 1`) so transcript sync does not overwrite it,
leaving native transcript files untouched. `ctrl+u` clears the input field in the TUI dialog.

**Usage & quotas** (`u`, or `frag usage`): standalone modal with `Overview` and per-agent tabs
(`Claude`, `Codex`, `Agy`). Displays live subscription quotas fetched directly from each agent's
frag-isolated home (`env/claude` OAuth API — reading `.credentials.json` or, on macOS, the
`CLAUDE_CONFIG_DIR`-scoped login Keychain entry — `env/codex` `app-server` RPC, `env/agy`
`agy -p /usage`) cached in `~/.local/share/frag/usage-cache.json` (background refresh on open when
older than 2 min, or manually via `r`), alongside instant offline stats from `frag.db` (today/7d/
all-time tokens, sessions, prompts, 7-day sparkline/bars, top models).

**Custom keybindings** (`[keys]` in `config.toml`, editable in Settings -> `Keys` tab): every main
list action can be rebound interactively (`enter` captures the next key, rejects duplicates, `x`
resets to default) and takes effect immediately across dispatch, footer hints, and the Help modal.

The detach key is `[keys] detach` (default `ctrl+]`, Settings -> `Keys`). Only `ctrl+<letter>`,
`ctrl+]` and `ctrl+\` are accepted, and `c`, `h`, `i`, `j`, `m` are reserved. frag recognizes it as the legacy
control byte, as a kitty keyboard sequence (`CSI cp;mods u`) and as an xterm modifyOtherKeys
sequence (`CSI 27;mods;cp ~`); release events are swallowed.

**Launch**: a launch from the TUI runs the agent in a background host (see Open sessions, Background
agents): frag keeps its alternate screen, shows the agent full screen, ingests while it runs, and
returns to the list when the agent exits or is detached. Direct CLI launches inherit the terminal.

## 15. CLI

```
frag                                   # TUI
frag crew ...                          # crews (§16.5); frag no longer starts an interactive agent
frag login [agent]                     # the agent's own login flow in frag's home
frag ls [--agent A] [--cwd DIR] [--workspace WS|all] [--all] [--json]
                                       # --all: also archived and hidden sessions
frag search <query> [--session S] [--all] [--json] # dialog only; --all: also hidden sessions
frag show <session> [--turns 1-20] [--tools]
frag archive <session> | frag reopen <session>
frag rename <session> <title...>       # set session title in frag (sets named=1)
frag rm <session> [--native]           # to trash; --native also moves native files (interactive confirmation)
frag attach <segment> <session>
frag index [--full]                    # rescan native transcripts
frag usage [agent] [--cached] [--json] # live subscription quotas + local frag.db stats
frag memory {search|ls|show|publish|topics|topic|capture|consolidate|sweep|reindex|stats}
                                       # shared memory search, team publish, capture, decay & index
frag workspace {ls|join|sync|rm|assets|instructions|skill}
                                       # manage remote team workspaces, instructions & skills
frag session {share|ls|pull|lock|unlock|push}
                                       # share & collaborate on sessions across a team workspace
frag server init [--dir D] [--external-pg]
                                       # generate docker-compose.yml and 0600 .env for frag-server
frag mcp                               # MCP server (stdio), spawned by launched agents
frag render                            # regenerate generated/
frag doctor [--protected]              # versions, unknown records, arg sizes, protected-path checksums
```

## 16. Shared layer

- Lives in `~/.config/frag/` (git, private remote): `AGENTS.md` (shared rules), `overlays/`,
  `skills/`, `agents/claude/`, `memory/`.
- **Skill scope**: `[skills.<name>] agents = ["claude", "codex"]`. Example: the `caveman*` skills
  are Codex-only, because Claude already gets them from the caveman plugin.
- **Codex skills**: Codex has no per-launch skill directory, so frag appends a catalog to
  `developer_instructions`: one line per skill with name, description and the absolute
  `SKILL.md` path; the agent reads `SKILL.md` when the skill applies (spike S5).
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
specs, role prompts and user presets, see 16.5 Crew) and Config (`config.toml`,
`mcp.toml`). `enter` opens the file in `$VISUAL` / `$EDITOR` (default `vi`); afterwards frag
reloads the config and renders again. `1` / `2` / `3` give or take a skill, subagent or shared MCP
server from Claude / Codex / Agy (`[skills.<n>]`, `[subagents.<n>]` in `config.toml`, `[servers.<n>]`
in `mcp.toml`; `agents` missing = every agent, an empty list = none). Scope edits keep the
files' comments.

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

- **Subagents** are `agents/*.md` and `agents/claude/*.md`. Claude gets them in its plugin;
  Codex has no subagent files, so its instructions list them like skills (name, description,
  file) with a note to run one as a separate `codex exec` or follow it directly.
- **MCP**: the shared servers in `~/.config/frag/mcp.toml` (`command`/`args`/`env` or
  `url`/`transport`/`headers`/`env_headers`, optional `agents`) are added to every launch:
  Claude through `--mcp-config`, Codex through `-c mcp_servers.<n>.…` (Codex gets no SSE
  server). `mcp.local.toml` holds values for this machine only (same `[servers.<n>]` tables,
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
Afterwards each agent needs one login in its frag home: `frag login` lists the agents frag runs
with their login state and starts the chosen agent's own interactive login (`frag login claude`
goes straight there). `frag claude` / `frag codex` start a new frag session in the current folder;
with arguments they run the agent itself in frag's home (`frag claude plugin install x`,
`frag codex login status`). `frag setup --agents claude,codex
--copy all --yes` runs it without questions.

### 16.3 Memory system

frag shares a structured, searchable memory layer across all agents without relying on native
agent hooks (N1):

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
- **Hookless automatic capture & maintenance**: deterministic zero-LLM episode capture runs on
  interactive agent exit and after 5 minutes of session idle in `frag watch`. When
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
- **Hybrid per-launch isolation & workspace assets**: Workspace instructions and skills live in
  `workspaces/<ws>/{instructions.md,skills/,assets.json}` (synced via `/v1/workspaces/{ws}/assets`,
  `/instructions`, `/skills/{name}` and editable from the `Assets` tab in the Admin Web UI). At
  launch inside a remote workspace `W`, frag passes `FRAG_WORKSPACE=W` and `--workspace W` on the
  MCP server command while isolating assets per launch without leaking across concurrent terminals:
  Claude keeps canonical `CLAUDE_CONFIG_DIR` (for macOS Keychain compatibility) and loads workspace
  instructions + `--plugin-dir generated/ws/<ws>/claude-plugin`; Codex and Agy use per-workspace
  `CODEX_HOME` / `HOME` overlays under `env-ws/<ws>/{codex,agy}/` with merged `AGENTS.md` and
  `skills/`.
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
  workspace. When live in-flight session sync hits a Gate 1/Gate 2 secret under `strict` policy,
  the session records `sync_status = "secret_blocked"` (pausing automatic retries until resolved)
  and the user recovers via TUI `p` (`Enable redact-on-push & retry sync` or `Downgrade session to
  private`).
- **Auto-capture & sync**: `frag workspace join <url> --workspace <id> --token <tok>` verifies the
  token, stores policy metadata, and runs initial sync (`frag workspace sync` refreshes
  incremental notes into `memory_pages`, session headers into `shared_sessions_cache`, and
  workspace assets). When `auto_publish` is `live` or `review` on a writable project-matched
  workspace, background extraction runs Gate 1 `Strict` before publishing, silently quarantining
  notes with secrets.
- **RO/RW shared sessions & live in-flight sync**: `frag session share <sid> --workspace <ws>
  [--mode ro|rw]` (default `rw` on `rw`/`admin` workspaces) uploads a sanitized transcript snapshot (`ro` read-only reference or `rw`
  collaborative handoff). `frag session pull` imports a snapshot into a local frag session that lives in frag's DB only (its segment has no native transcript file); `enter` on it continues it as a crew.
  During interactive runs in a remote workspace, `LiveSyncWorker` debounces incremental turn pushes
  (20 s debounce / 60 s max lag), debounces auto-capture (30 s), and renews `rw` lock leases every
  5 min while active (stopping heartbeats after 30 min of idle), flushing and unlocking on exit.
  Collaborative `rw` sessions enforce exclusive server-side TTL lock leases (`frag session
  lock|unlock|push`; `423 Locked` on contention, `409 Conflict` on stale version).
- **Embedded Admin Web UI & deployment**: `frag-server` serves an embedded zero-CDN HTML/CSS/JS
  Admin Web UI at `/admin` (accessible dark/light theme) for first-run bootstrap, member & token
  management, workspace `secret_policy` / `auto_publish` / `extra_patterns` configuration,
  workspace `Assets` (instructions & skills), note verification/quarantine review, and audit logs.
  `crates/frag-server/docker-compose.yml` targets `pgvector/pgvector:pg19` and `frag server init`
  generates deployment `docker-compose.yml` + `0600` `.env`.

### 16.5 Crew

Crew is frag's own way to run the agents. The design is
`docs/superpowers/specs/2026-12-11-crew-orchestrator-design.md`. The mock driver and recorded
protocol frames (`tests/fixtures/crew/`, §8.4) cover the engine without real agents. Schema v9
(additive): `sessions.kind/parent_id/role`, tables `crews`, `crew_roles`, `crew_tasks`,
`crew_events`, `crew_inbox`.

**Ownership (Review 4).**
- frag is the only way to use the agents. Agents only execute. frag owns the session, the
  transcript, memory, skills, MCP tools and instructions; all of it is passed per launch. The
  user's own agent homes are never read for a crew run.
- frag's DB is the source of truth: the engine records every driver event as the transcript. It
  never ingests native role transcripts. Native session files the agents write in frag's homes
  are their own business.
- No native resume. A role keeps one live agent process while the crew runs (one live driver per
  role). A new process (frag restart, agent change, idle stop, crash) starts a fresh native
  session seeded with a compact render of frag's transcript (task card, decisions, a summary and
  the last turns); details stay reachable through `history_*`.
- Role sessions are hidden (`crew-role`). Archive and trash of a crew session take its role
  sessions along. Old sessions stay in the DB; continuing one starts a crew seeded from it.

**Roles and presets.** Coordinator (routes, answers small things, no file tools, no subagents;
required), Planner (read-only, writes the plan with a verify step per task), Executor (writes;
required), Tester (tries each change, may add tests, never changes product code), Reviewer
(read-only). Planner, Tester and Reviewer can be off. Planner off: the Coordinator gives work
straight to the Executor. A role spec is `agent:model:effort`, `off`, or with a fourth part
`agent:model:effort:name,name` (subagents).

| Preset | Coordinator | Planner | Executor | Tester | Reviewer |
|---|---|---|---|---|---|
| `default` | claude haiku low | claude opus high | codex gpt-6.2-sol medium | claude sonnet medium | agy gemini-4-hydrogen high |
| `cheap` | claude haiku low | off | codex gpt-6.1-sol medium | off | claude sonnet medium |
| `review-only` | claude haiku low | off | codex gpt-6.1-sol low | codex gpt-6.1-sol low | claude opus high |

User presets live in `[crew.presets.<name>]`. A role a user preset leaves out, and every role of
`default`, follows `[crew.roles.<role>]` when set; `cheap` and `review-only` stay fixed. A role
the built-in preset has off stays off (editing its default in Settings keeps it off and shows
`off (saved: ...)`); only a preset or the role's on/off toggle turns it on.

**Flow.** The first console message is the goal. The Coordinator gets the current card (including
the next runnable task) on each turn and routes by tool calls: plan, then tasks. After each task
with changes the Tester runs, then the Reviewer. A failed check goes back to the Executor; after
`max_tries` (3) the Coordinator asks you. A role that ends a turn without its tool gets one
follow-up turn. Each Executor turn gives the exact `crew_done` fields, `summary` and
`verification`; the task ID is implicit. The crew resumes from SQLite after a crash.

**Changes modes** (`[crew] changes`, per crew in the New session dialog and `--changes`).
- `snapshots` (default): a private bare repo `<data>/snapshots/<session>.git` with
  `--work-tree=/`. Each tracked root is scanned as a worktree, so a Git repository used as a
  tracked root includes its eligible files. Undo per task or file is a new task that can itself
  be undone. A file the snapshot could not hold (over `snapshot_max_file_mb`, past
  `snapshot_max_files`, or not a regular file) is listed as omitted; undo refuses it and never
  deletes or overwrites it. Undo checks every file first, writes restored files to temporary
  siblings, then renames them. An existing file keeps its permissions; the snapshot restores
  only the executable bit. A deleted file comes back as 0600 (0700 when executable), never wider.
  A failed rename removes the staged files and names the files already restored. The Claude hook
  acquires an immediate transaction for binding and enqueue, then waits up to five seconds for
  frag to capture an edit baseline. For Codex, frag reverses eligible patches on a private copy
  and checks that forward application reproduces the observed bytes. Deletion undo requires a
  recorded baseline mode. Observed edits without a preimage are listed as untracked and cannot be
  undone. Shell edits outside the tracked roots require advance coverage.
- `git`: branch `frag/<session>` from a clean base (a clean repository root on a branch with a
  commit), one commit per accepted task with a `Frag-Session` trailer. Undo is a revert commit;
  history is never rewritten; a conflicted revert is aborted. Branch switches and merges use
  `--no-overwrite-ignore`, so an ignored local file stops the action instead of being
  overwritten. End actions: merge (fast-forward), keep, discard (typed `discard`). Never pushes.
- `off`: edited files only, listed from events; no undo.
- Undo always needs typed confirmation (`undo`). The Diff tab shows tracked tasks and files.

**Approvals and cards.** `[crew] approvals`: `auto` (default; write roles run with the agent's
automatic mode), `ask` (every permission request becomes a card), `bypass` (needs the typed word
`bypass`). Read-only roles always use read-only modes (Claude plan or Read/Glob/Grep, Codex
read-only sandbox, Agy plan). `/approvals` and `frag crew approvals` change the mode during the
run; it applies from each role's next turn. Approval card: Deny/Allow, Deny preselected. Allow
applies only to the card it was chosen on; a new card always starts on Deny. Card keys work only
while the input is empty and a permission card never takes letters or digits. The engine polls
native permission waits: a Claude cancellation or a Codex notification that resolves an
outstanding request closes the matching card.

**Questions.** `[crew] questions`: `ask` (default; roles may ask) or `assume` (they note
assumptions). A role asks with `crew_ask` and ends its turn; the Coordinator answers from known
context with `crew_answer` or forwards it with `crew_ask_user`. At most `max_questions_per_task`
(3) per task; then the Coordinator decides or asks you. Sensitive questions (scope, deletion,
outside files, public actions) always reach you. The question card shows "Executor asks · via
Coordinator" with numbered options or a typed answer; the input prompt reads `Answer`. Replies
carry the request ID, so a stale answer is rejected by the engine.

**Budgets.** `budget_tokens` (600000) and `budget_minutes` (120) per crew pause it when
exceeded.

**Rate limits.** A `RateLimited` event stops only that role: its assignment goes back to the
front of the queue, other roles' queued work keeps running, and the crew pauses only when every
queued assignment belongs to a limited role (`runtime.limits`, `limit_pause`; the role shows
`rate limit`). Agents report the reset as Unix seconds. The crew resumes by itself at the reset
plus 30 s, unless the user paused, stopped, resumed or restarted it since. With no reset time it
stays paused and says so (`reset time unknown`). A reset in the past or inside the margin still
waits at least 60 s from the hit; repeated hits of one role without a finished turn double the
wait (cap 15 min) and after 5 the reset counts as unknown (paused until you resume). While a
task's check (Tester or Reviewer) waits on a limited role, assignments of later tasks are held;
only Coordinator turns run. A role change resumes the crew when any queued assignment can run.
Switching the limited role's agent (`/agent`,
Roles tab `a`) drops its limit and resumes. A hosted engine and `frag crew run` wait in their
loop for the timer; the TUI hosts paused rate-limited crews on start, and `frag crew run` waits
for a known future reset instead of resuming at once. The console header shows
`⏸ rate limit 14:05` and the footer names the role, the time and `/agent`. Quit with such a crew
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
Agy: the home instructions list every subagent, so the role instructions end with a "Subagent
scope" note (only the listed ones, the home list does not apply, the Coordinator uses none). This
is instruction-level, not enforced. A subagent file named `-` is ignored (`-` is the none marker). The Chat nests subagent lines under their parent tool line; `f` cycles the filter
through all, each role, then each subagent seen.

**Drivers.**
- Claude roles use a fresh stream-json session with private prompt and MCP files and keep their
  process across turns. A rejected live model or permission-mode change starts a fresh process
  seeded from frag history. The native session ID is informational. The Coordinator exposes crew
  MCP without native tools. Planner and Reviewer can use Read, Glob and Grep. Both launch in
  manual mode so Claude allows external MCP calls.
- Codex roles open a fresh app-server thread and keep it across turns. Model and effort apply on
  the next turn. Steering and interrupt use the ID from `turn/started`. The driver preserves
  streamed and completed tool output, including file-change patches. A read-only sandbox limits
  Planner, Reviewer and Coordinator.
- Antigravity roles open a fresh ACP session, verify the model, effort and mode selectors, and
  keep the session across turns. The first prompt includes the role instructions and seed.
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
- New session dialog (`n`, personal workspace): Title, Folder (with Git status), Changes, Track
  also (extra snapshot roots), Approvals, Questions, Preset and one row per role (agent, model,
  effort, 5h quota use from the usage cache). `tab` moves, `←→` pick, `^s` saves a preset (the
  previous `config.toml` is backed up and its comments kept), `enter` starts. `git` needs a clean
  repository root on a branch with a commit. `bypass` needs the word typed. No goal field: the
  crew starts idle. Shared workspace `n` keeps the legacy single-agent flow.
- `enter` on a crew row opens the console. `enter` on a native session continues it as a crew:
  the first Coordinator prompt holds a note naming the old session and a bounded newest-first
  history seed (16 KiB of lines, noting omitted lines and pointing to `history_show`); a
  `continued` event links the two (not `parent_id`, which cascades deletes). The old session is
  only read. `o` on the list does nothing (Phase 5 task 9).
- Shared workspace sessions (Phase 5 task 8): `enter` on a team-workspace session, or on an
  unpulled `[remote]` row (PullRemote dialog), pulls the snapshot as before (privacy gates, the
  `rw` server lease, the snapshot and session reservations), then continues the local session as
  a crew, exactly like a personal one. The lease and reservations are held only while the crew
  is seeded and are released right after: the crew is a separate personal session and nothing
  of it is written back to the shared session. A session locked by someone else or open in
  another window is refused before anything is pulled or locked. `n` in a team workspace only
  says that crews live in Personal.
- Header: title, status, task progress, elapsed time, tokens, approvals. Tabs: `1 Chat`,
  `2 Plan` (appears when a plan exists, opens on a new Planner submission), `3 Diff`, `4 Roles`.
  At 120x30 a left column shows Roles, Tasks and Crew; short or narrow screens (under 37 columns
  for sidebar plus content, or short height) show a one-line summary. The input (multi-line,
  history, `@role` completion with `tab`) is always visible; `tab` toggles focus between input
  and panel; panel keys `1`-`4` change tabs, `p` pauses; `esc` leaves the console and the crew
  keeps running in the TUI process. Unsent input is kept per crew. Slash commands: `/pause
  /resume /steer /stop /fix /model /effort /agent /approvals`.
- Chat: incremental projection of the crew events; long messages expand from the role transcript;
  tool rows fold output; `f` filters by role and subagent. Plan: tasks with details and
  verification; text sent while it is open is a plan change for the Coordinator. Diff: tracked
  tasks and files, selected patch, `u` undo with typed confirmation (Git mode undoes committed
  tasks, snapshots undo files), merge/keep/discard through `frag crew finish`; snapshot diffs name
  files relative to the tracked root and a file outside it keeps its absolute path and is marked.
  Roles: per role config, access, subagents, tokens, state, native ID, last assignment and result;
  `a m e o p ^s s` change agent, model, effort, on/off, prompt, preset, subagents. Saving a
  preset under an existing name asks for a second `enter`. The role a crew waits on you for shows
  `waiting`.
- Cards above the input: question card and approval card (see above). A crew owned by another
  frag process opens read-only.
- Quit guard: `q` / `ctrl+c` with background agents or running crews opens the Quit dialog
  listing both. `k` pauses every crew hosted here (agents shut down, state saved) and quits; `esc`
  cancels. In the list `k` on a hosted crew row stops it (confirmation).
- Notifications: `[crew] notify` (default false). When true, `notify-send` runs when a crew starts
  waiting for you or finishes; a missing binary is ignored.
- Crews are hosted on threads of the TUI process under the crew's session lock and take commands
  from the same DB inbox as the CLI.
- Mock fixture mode: with `FRAG_CREW_MOCK_SCRIPT=<file>` the TUI creates crews with the mock
  driver, blocks native launches and skips the Agy model probe. For tests and the tmux check
  (`tests/fixtures/crew/tmux-console.json`); never set it for normal use.

**Settings Roles tab.** "<Role> default" rows edit `[crew.roles.<role>]` (`a` switches the agent
to that agent's defaults, `m` and `e` type model and effort, `x` returns to the built-in). "<Role>
prompt" rows open `roles/<role>.md` in `$VISUAL` / `$EDITOR` (a missing file starts from the
built-in prompt). User presets list with `r` rename and `x` delete (asked twice). Every write goes
through `config.toml` editing that keeps comments, checks that the file and `[crew]` still parse
and first writes `config.toml.bak.<epoch>`.

**Team workspaces.** Crews are local: events, tasks, role transcripts and diffs have no snapshot
format and are not scanned by frag-privacy, so sharing a crew (`p`) says "crews stay local" and
role MCP connections stay on the personal workspace. A crew session that is in a team workspace
anyway (`sessions.workspace` is not `personal`) opens as a read-only console: Chat, Plan, Diff
and Roles show, but there is no input, no card, no undo or merge, no role change and no preset
save, and the engine is never hosted for it. A crew or role row that came from a workspace
snapshot has no crew data; it opens the read-only Detail with a banner.

**CLI.** `frag crew new` (`--title`, `--cwd`, `--preset`, `--changes`, `--track`, `--approvals`,
`--prompt`) starts the configured role drivers and keeps the foreground engine running. `show <id>`
and `log <id>` read saved progress; agents stream text into one log row per message. `run <id>`
continues a stopped or paused crew with fresh native sessions seeded from the role transcript (and
waits for a known rate-limit reset). `message <id> <text>` (start with `@role` to address another
role), `answer <id> <request> <text>` (also allow or deny for a permission request),
`approvals <id> <auto|ask|bypass>`, `pause`, `resume`, `stop` (clears the queue), `undo <id> <task>
[--path] --confirm undo`, `finish <id> merge|keep|discard` (discard needs `--confirm discard`). With a
running engine the commands go through the DB inbox; without one they act directly. Stop and pause
can interrupt post-handoff draining. The hidden `--driver mock --script <file>` option and
`frag crew mock` use a fixture.

**MCP crew tools.** `frag mcp` crew tools need `FRAG_CREW` and `FRAG_ROLE` naming a crew and an
enabled role. Real crews also require `FRAG_CREW_DRIVER` and the role's session ID. Every role
lists `crew_status`, `history_*`, `memory_query`, `memory_read` and `memory_topic`, plus its own:
Coordinator `crew_run`, `crew_set_tasks`, `crew_task`, `crew_ask_user`, `crew_answer`; Planner
`crew_submit_plan`, `crew_ask`; Executor `crew_done`, `crew_ask`; Tester `crew_diff`, `crew_test`,
`crew_ask`; Reviewer `crew_diff`, `crew_review`, `crew_ask`. `memory_write` and `memory_feedback`
are for the Executor only. Team workspace tools are off and a `workspace` argument other than
`personal` is refused. Calls write rows of the role's own crew only. A driver-bound connection can
list tools between turns; calls require an active turn for its role and the matching driver ID.

**Config.** `[crew]`: `approvals`, `changes`, `test` (`auto`/`off`), `review` (`auto`/`off`),
`questions`, `max_questions_per_task` (3), `max_tries` (3), `budget_tokens` (600000),
`budget_minutes` (120), `notify` (false), `snapshot_max_files` (20000), `snapshot_max_file_mb`
(5). `[crew.roles.<role>]` (`agent`, `model`, `effort`, `subagents`) and `[crew.presets.<name>]`
(role = spec string). Unknown keys are rejected.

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

**Open.**
- An authenticated Agy handoff with the scoped approval fix (Phase 4 task 6).
- Context percent per role is unknown.
- A crew snapshot format with a privacy scan, so a team member can read another member's crew.
- Subagent limits are enforced only for Claude (deny rules, LIVE-CHECK); Codex and Agy follow instructions.
- Real-agent reset times: Claude reports `resetsAt`; Codex and Agy give none.
- Phase 5: tasks 8 and 9 are done (`o`, `n` without a crew, `frag new`, `frag resume`, the
  interactive launch path and `write_native` are gone; shared workspace sessions open as a
  crew). Task 10 removes the PTY host.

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
- Restoring skips a file whose original path is taken (e.g. sync brought back an older copy):
  that file and its manifest entry stay in the trash, frag reports it, and the trash directory
  goes only once nothing is left in it.
- A native session id must be a hyphenated UUID (as in the agents' file names): ingest skips
  other transcripts, and the crew drivers refuse to pass anything else to `--resume` / `resume`,
  so a crafted file name cannot become a command-line option.
- `frag show` and `--print` output escape control characters (newline and tab stay), so a
  transcript cannot drive the terminal.
- Codex native deletion leaves the thread's index row in `state_5.sqlite`, because frag never
  edits Codex databases. Codex then reports "no rollout found" for that thread (S8); the
  confirmation dialog says so.
- Trash is purged after `trash.purge_after_days` (default 30). **Purging is irreversible.**
- Every destructive TUI action requires an explicit confirmation.

## 19. Tech stack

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
- **M2** TUI, launching new and resumed sessions, per-launch injection, shared-layer seed.
- **M3** MCP server for session history.
- **M4** `frag watch`, parallel sessions via herdr or tmux, further adapters.

## 23. Decisions

- **D1** Agent scratch files (scripts, diagnostics, logs, drafts) go to `~/Work/<task>/`.
- **D2** Caveman response style is on by default in every agent, Codex included.
- **D3** Slovak replies without diacritics in every agent, Claude included.
- **D4** Claude Opus context window: 1M tokens.
- **D5** Native sessions may be deleted, only with the user's explicit confirmation for each
  deletion.
