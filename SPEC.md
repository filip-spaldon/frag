# frag — Specification

Status: draft v0.1 · 2026-11-27

## 1. Purpose

frag is a single-binary TUI/CLI that is the source of truth for AI coding-agent sessions.
It lists, searches, archives and deletes indexed sessions from Claude Code, Codex and
Antigravity and GitHub Copilot, opens them in any of these agents and runs the agents together as a crew.

## 2. Goals

- **G1** One place to create, continue, search, archive, reopen and delete sessions of all agents.
- **G2** Keep full indexed history available, including tool details and segments from other agents.
- **G3** One shared layer (instructions, skills, memory) for every agent, versioned in git.
- **G4** Token-efficient: only what is needed enters the context; the rest is fetched on demand
  with hard caps.
- **G5** Local and private: transcripts never leave the machine and never enter git.
- **G6** Agent-agnostic core: adding an agent means adding an adapter.

## 3. Non-goals (v1)

- Agents other than Claude Code, Codex, Antigravity and GitHub Copilot (the adapter trait keeps the door open: OpenCode,
  Gemini CLI, ...).
- Replacing agent UIs.
- Syncing full native transcripts between machines. Team workspaces exchange scanned session
  snapshots (§16.4).

## 4. Hard requirement: non-invasive

frag must not change how Claude Code or Codex behave, and must not change their settings.

- **N1** Only `frag setup` (§16.2) writes agent configuration: only the keys and links in its table,
  after a shown diff and a yes. All other code never creates, edits or deletes agent configuration
  or global agent state. Protected paths include: `~/.claude/settings.json`, `~/.claude/CLAUDE.md`, `~/.claude/skills/`,
  `~/.claude/agents/`, `~/.claude/projects/*/memory/`, `~/.claude.json` (MCP registrations),
  `~/.codex/config.toml`, `~/.codex/hooks.json`, `~/.codex/AGENTS.md`, `~/.codex/skills/`,
  `~/.agents/skills/`. No hooks are installed. The one exception is the shared memory
  `~/.agents/memory/` (§16.3).
- **N2** Launching `claude` or `codex` directly works exactly as it does without frag.
- **N3** Apart from setup, frag writes nothing into agent homes; role injection (`launch::role_injection`, §9)
  only carries frag's MCP servers and private launch files. Rules are loaded by the agents
  themselves.
- **N4** Agent data is read-only for frag, with one exception: native session files may be
  deleted, only after the user's explicit interactive confirmation (§18). frag never modifies
  or writes an agent transcript, and never writes an agent database (e.g.
  `~/.codex/state_5.sqlite`, `~/.codex/thread_history_1.sqlite`). Shared workspace pulls import
  into the frag store.
- **N5** `frag setup --undo` removes exactly what setup added and leaves what the user changed later.
- **N6** `frag doctor --protected` checksums the protected paths and reports any change, also one
  that setup made.
  It hashes file contents and directory entries (never `.`/`..`, whose mtimes
  change whenever an agent writes into its home). `~/.claude.json` is excluded because Claude
  rewrites it itself on every run; of frag only setup writes it. Claude also creates
  `~/.claude/projects/<slug>/memory/` itself on the first run in a new cwd; that is not frag.

## 5. Concepts

| Term | Meaning |
|---|---|
| Agent | A coding-agent CLI: `claude`, `codex`, `agy`, `copilot`. |
| Native session | The agent's own session: a Claude JSONL file, a Codex rollout file. |
| Segment | One native session as known to frag. |
| frag session | Logical session: an ordered chain of segments across agents, e.g. `claude:a1 → codex:b2 → claude:c3`. The unit shown in the TUI. |
| Turn | One user message plus everything the agent did until the next user message. Turn numbers shown to users and agents (`t1..tn`) are session-global: the turns of all segments by the time they began (a segment keeps the order of its own turns; items before a segment's first prompt join the turn before them). Segments get continued out of order (agents taking turns), so turns of different segments can interleave, and a turn brought in later that began earlier shifts the numbers after it. |
| Dialog | User messages and agent text replies only: no tool I/O, no reasoning, no injected context. |
| Marker | One-line summary of a tool call, e.g. `[t58 Bash exit=1] cargo check --workspace`. |
| External session | A native session started outside frag gets its own frag session automatically (`origin = 'external'`, title synced from the segment). `frag attach` / TUI `m` moves its segment into another session; an emptied external session is removed. Neither side may be a session whose agent or crew runs. |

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
| `~/.config/frag/` | `config.toml`, `workspaces.local.toml` (0600, gitignored) | yes, private remote |
| `~/.agents/memory/` | the memory all agents share: curated notes and `MEMORY.md` (§16.3) | local repository, no remote |
| `~/.local/share/frag/` | `frag.db`, `generated/`, `trash/`, `memory/episodes/`, `quarantine/` (0700 dir / 0600 files), `workspaces/<ws>/`, `workspaces-state.json` | never |
| `~/.local/state/frag/` | 0700 like the data folder: `frag.log`, `setup.json` (what `frag setup --undo` takes back, 0600), `memory-backups/` and `memory-picks.json` (`frag memory merge`) | never |
| `~/.local/share/frag/run/` | state file, lock, socket and log of each background process, request bodies for a team server (0700 dir / 0600 files, §16.6) | never |
| `$XDG_RUNTIME_DIR/frag/` | only the socket of a background process whose path in `run/` is too long for a Unix socket | never |

`~/.local/share/frag/` is created with mode 0700, `frag.db` with 0600. The store uses a dedicated regular file. The data directory and its ancestors can be symlinks. The store uses the resolved directory. Opening another connection preserves process locks.

`generated/` holds temporary private launch files (`0600`, §9). frag does not render shared rules,
skills, subagents, hooks or MCP configurations into agent homes. What earlier versions left (the shared layer in
`~/.config/frag/`, `env/` and `env-ws/` in the data folder, a database of an older version) is not used; only
`frag reset` (§18) takes it away. The old database stays beside the new one as `frag.db.v<version>.<epoch>`.

**Native agent homes** (`src/homes.rs`, `Paths::agent_root`, `Paths::claude_json`): frag resolves
each agent's active home when it is first needed, in order: `CLAUDE_CONFIG_DIR` / `CODEX_HOME` if it is an
absolute path, else `omarchy-agent-account-home <agent>` (with a 2 s limit; any failure, empty or
relative output falls back to default; `frag doctor` names an ignored relative value), else `~/.claude` / `~/.codex`. Agy always uses `~/.gemini` and ignores both. Copilot: `COPILOT_HOME`, else `~/.copilot`; it has no accounts of frag's.
`Paths::claude_json()` returns `~/.claude.json` for the default Claude home without
`CLAUDE_CONFIG_DIR` and `<root>/.claude.json` otherwise (also when the variable names `~/.claude`). `Paths::with_home` (tests) never reads the environment and never
runs a helper. frag starts every agent without setting `CLAUDE_CONFIG_DIR`, `CODEX_HOME` or `HOME`.

## 8. Agent adapters

```rust
trait Adapter {
    fn kind(&self) -> AgentKind;                                    // Claude | Codex | Agy | Copilot
    fn discover(&self) -> Result<Vec<PathBuf>>;                     // native transcript files
    fn native_id_from_path(&self, path: &Path) -> Option<String>;
    fn parse(&self, path: &Path, from: u64) -> Result<ParseOutput>; // incremental, tolerant
}
```

The adapter only reads. Ingest skips native transcripts registered to crew roles.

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
  Ingest reads Claude's active home `history.jsonl` incrementally (its `ingest_state` offset;
  `ingest::sync_claude_btw`) and stores each `/btw` question with answer NULL, id
  `claude:<session id>@<ms>`; frag shows "answer not saved by Claude Code".
- **Thinking blocks** are signed. frag stores the plain thinking text when present.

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
- **Results** (0.179.0): the output of `exec` and `wait` is a list of texts: first the state (`Script
  completed`, `Script failed`, `Script running with cell ID N`), then one per value the script printed.
  Codex marks no failure, so frag marks the call when the script failed or a printed result has an
  `exit_code` other than 0 (1 without output is a search without a match). A result is a JSON object
  with `chunk_id` and `exit_code`, or `session_id` while the command runs. Scripts that print only the
  text of a result leave the code unknown; other text is never searched for one.
- **Instruction size**. The renderer limits the generated Codex instructions to 100 KiB.
- **`/side`** (0.175.0): a separate rollout, created when the side pane opens. Its
  `session_meta` has `thread_source: "tui_side_chat"`, `forked_from_id: <parent id>` and
  `forked_from_ordinal_exclusive`; no parent history is copied. Content: developer
  `<side_conversation>` (and `<turn_aborted>` when the parent turn was running), a user message
  starting `Side conversation boundary.`, then ordinary user/assistant messages (several
  questions possible). Each user message after the boundary is a question (id
  `codex:<side id>#<n>`), the agent replies after it its answer. Closing the pane moves the file
  to `archived_sessions/`. Discovery checks that folder in Codex's active home,
  caches the header classification and returns only side chats. A rollout without the boundary
  contributes no side turns. The parent rollout gets no record.
  A side chat without `forked_from_id` is skipped like a subagent.
- **Missing rollout (S8, verified)**: resuming a thread whose rollout file is gone fails cleanly
  with "no rollout found for thread id ..."; the index row stays in `state_5.sqlite`.

### 8.3 Google Antigravity CLI (`agy`, 1.5)

- **Transcripts**: one SQLite database per conversation under the profile's conversations
  folder, named `<uuid>.db`. Ingest opens databases read-only and reads completed chat steps
  (user and assistant text). A database without a filled `-wal` or `-journal` is read as immutable, so
  SQLite makes no files beside it; when it changes meanwhile, the next scan reads it again. Per-conversation title, workspace URIs and the internal flag come
  from the source cache; internal conversations are skipped.
- **How it was started** stands in the conversation itself, a protobuf in `trajectory_metadata_blob`: field 25 is 2 for `agy -p` and 1 for a window or
  ACP (stored as source `print`, so §13 hides it as `one-shot`), and field 17 is the depth of a subagent's conversation, which is skipped.
- **Rewind**: Agy reuses step indices after a rewind, so ingest reconciles the conversation
  snapshot by replacing the diverging tail.
- **Sign-in over SSH**: with `SSH_CONNECTION`, `SSH_CLIENT` or `SSH_TTY` set, Agy keeps its sign-in in a file of its own and does not look in
  the desktop's keyring. Where the keyring runs (`$XDG_RUNTIME_DIR/keyring/control` and a session bus), frag starts Agy without the three
  (`launch::agy_sign_in`: sessions, roles, usage, `llm_command`), so the computer and a phone over SSH share one sign-in. Agy in a herdr tab has the
  environment of herdr.
- **Models**: `agy models` lists one `id<TAB>label` row per model and effort. Agy 1.6.4 answers only when somebody is signed in.
  frag groups the rows by base model ID and lists the efforts it reports. Agy saves `/model` as
  a label and goes on with it when it renames the model, so frag also finds a label by the words of the model ID.
  The live catalog has no file cache.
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

### 8.4 GitHub Copilot CLI (`copilot`, 1.0.129)

- **Sign-in** is Copilot's own (`copilot login`). frag never reads, copies or keeps its token; what it wants to know it asks `copilot`.
- **Transcripts**: one folder for each session, `session-state/<uuid>/`, with `events.jsonl` (one event a line: `type`, `data`, `id`, `timestamp`) and `workspace.yaml` with
  the name the user gave it. The text of a request is `user.message` → `content`; `transformedContent` is what Copilot made of it. Events with an `agentId` belong to a subagent. It goes on in the same file, also after `/compact`. A new name changes only `workspace.yaml`, so its time counts with that of the transcript.
  `copilot -p` leaves no sign in it, so such a run is hidden only by what it says (§13).
- **Questions about itself**: `copilot --headless --stdio`, JSON-RPC in frames with `Content-Length` (`connect`, `auth.getStatus`, then `models.list` or `account.getQuota`). No model
  runs. An answer frag does not know fails with the words that frag or Copilot needs an update.
- **Models** are those the subscription allows, and before them `auto`: Copilot chooses. A subscription may allow nothing else. Which one it chose Copilot tells while it works; a crew says it once for each role.
- **Quota**: the snapshots `chat` and `premium_interactions` with the share that is left and the day they begin anew. One without a limit is left out.
- **Deleting** its transcript is refused: the folder is not all, Copilot has an index of its own. The trash of frag alone works.
- **MCP servers** stand in `mcp-config.json`. The shared skills in `~/.agents/skills` it reads by itself.

## 9. Per-process injection

frag does not own private agent homes and does not render or sync shared rules, skills,
subagents, hooks, themes or third-party MCP servers into any agent directory. Agents load rules
and their own configuration themselves.

`launch::role_injection(frag_bin)` supplies the per-role MCP commands for `frag` and `frag-crew` (`frag-work` in Solo).
`launch::role_env(command)` strips the `HERDR_*` environment and shell, Git and ripgrep overrides
that could make a command act differently from what the permission policy classified. Home
variables stay as inherited. `launch::write_private_file` writes
locked `0600` per-process files that are removed on drop, and `launch::sweep_stale_files` cleans up
stale unlocked `role-*` files. A role's instructions and folder never stand in process arguments,
which other users can read.

### 9.1 Opening a session in an agent

`open::plan` decides how a frag session opens and `open::start` starts it in a host of its own
(§16.6); `frag open [SESSION] --agent A [--message M] [--no-news]` then attaches the current
terminal, which it needs. A session that the agent already runs is switched to, without a message.
The agent's program comes from
`PATH` (`[agents.<a>] binary`) with frag's own environment: no home variable is set or removed.

The current native session of an agent is the newest segment of that agent in the frag session, as
long as its file exists. It is continued in its own folder; without it a new one starts with a
handoff. A transcript belongs to the present account when the file it resolves to is inside a
transcript folder of the agent's home (`projects`; `sessions`, `archived_sessions`;
`antigravity-cli/conversations`), followed through links; native deletion uses the same rule. Another
account's session is not continued and the dialog says so. A folder that does not exist is an error. A message keeps its line
breaks and tabs; over 100 KiB it is refused before the start.

| | new | continue |
|---|---|---|
| Claude | `--session-id UUID [-- TEXT]` | `--resume ID [-- TEXT]` |
| Codex | `[-- TEXT]` | `resume ID [-- TEXT]` |
| Agy | `[--prompt-interactive=TEXT]` | `--conversation ID [--prompt-interactive=TEXT]` |
| Copilot | `--session-id UUID [--interactive=TEXT]` | `--session-id ID [--interactive=TEXT]` |

- With a handoff (new session) or news (continue, when another agent worked since), TEXT is
  `[frag:<link>] Call the frag tool session_handoff with link "<link>" first.`, an empty line and
  the message. Both need frag set up in the agent (`frag setup`).
- A handoff without a message spends no turn: the line goes into `--append-system-prompt`
  (Claude) or `-c developer_instructions=` (Codex). Agy, Copilot, news for a session that continues, and Codex
  when its `config.toml` has `developer_instructions` of the user's own (as the active profile has them) or
  cannot be read need a message: `write a first message to hand over`. The option would replace those
  instructions, joined to them it would show them (below), and frag knows no way to give them in a file.
- **Limit**: the first message is an argument of the agent's program, also for a private session. While
  the agent runs, every user of the machine who may read `/proc` can read it. frag puts neither the session's
  title nor the user's own instructions there: a host reads the title from the database. Only `herdr tab create`
  gets the title as its `--label`, for the moment that command runs.
- The `agent_links` row is stored only when the agent starts: a new Claude session and a continued
  one with their native id; for news `since_ts` and `since_item` are the time and id of the native
  session's last item. An item is news when it is later than that time, one without a time when its
  id is higher. Ingest takes off only the line and empty line frag added, and only when the link is
  stored. A link attaches its native session once, when it is in no session yet or alone in its own
  new one; a move by the user stays.
- The host holds `session-active/<session>.<agent>.lock` while the agent runs, so the same agent
  cannot start twice in a session. A host started for a new session looks every 2 s whether frag knows
  the session by now and then takes that lock; until then the native id of the running hosts refuses a
  second start. A start holds `<session>.<agent>.start.lock` until the host has its own; native trash
  takes it for every agent and checks again under it. Whoever holds a lock removes its file at the end,
  still under the lock; a new holder checks that the file it locked is the one at the path.
- Each start is a row of `starts` (session, agent, native id, folder, host or tab and pane, the
  native sessions that were there before, workspace, time, pid and start time of the host), kept while
  the host or pane is listed or that host process lives, also when its files are gone.
- The agent's terminal is a PTY of the host: what it does to its modes ends there. `ctrl+c` belongs
  to the agent.

## 10. Transcript classification

Parsers keep user prompts and replies separate from injected context. The store keeps
system reminders, hook output, skill bodies and other harness messages outside the main dialog.
A recognized local command wrapper becomes a short `/command args` item. The rules apply to
plain-string content and content blocks. The `[noise].extra_patterns` regexes can classify
additional user-role messages as injected context.

## 11. MCP server (`frag mcp`, stdio)

One server for every session of Claude, Codex, Agy and Copilot, also those started without frag. It needs no
session, no workspace and no running frag, takes no arguments, and starts without the database: the
first call that needs it opens it, and a problem with it is the answer of that call. Names and
descriptions go with every request of an agent, so `tools/list` stays below 7,200 bytes.

The folder of a call is its `cwd` argument (an absolute path, normalized lexically for `.` and `..`),
else the folder the agent started the server in. Agy and a shared app server start it elsewhere, hence
the argument. The folder decides the project and, through the project keys of the joined workspaces,
the team workspace (§16). The agent is known by its `clientInfo` name (`claude-code`,
`codex-mcp-client`, `antigravity-client`). `initialize` carries `instructions` only when a folder is
bound to a workspace: one sentence that names `project_brief`. A crew role (`FRAG_CREW` set) never
gets it. Every tool but `memory_write` has `annotations.readOnlyHint = true`; Codex runs only those
without a question. Tools marked read-only change nothing but frag's own index and
the count of used notes, and still answer when the database cannot be written. They call the network
only for the team's server and, in `memory_query`, the user's own embedding endpoint.

Stdio JSON-RPC 2.0: lines are capped at 4 MiB (oversized lines answer `-32600`); malformed JSON or
invalid UTF-8 answers `-32700`; batch arrays and invalid requests answer `-32600`; notifications with
missing or `null` `id` receive no reply.

All outputs are hard-capped (`max_tokens` default 4000, maximum 20000) in characters and carry
`truncated: true` plus a hint for a narrower request when cut (at most once); the cap covers the
whole reply, notices and indentation included.
Side questions (§8) sit after the last turn that began
at or before they were asked (turn 0 before the first turn; the last turn when the time is
unknown): `history_show` prints them as `tN btw user: …` / `tN btw agent: …` (Claude:
`[answer not saved by Claude Code]`) inside the same cap when the session's workspace matches the
call's folder (`cwd`), and `history_search` also matches
their question and answer (`<session> tN btw: <snippet>`, same session, workspace and hidden
scoping; when both kinds fill `limit`, side questions take at most half of it).
Search snippets are at most 200 chars and
never come from stored reasoning; unlike local search, they include tool calls and outputs. Turn ranges, turns and offsets
are checked before any arithmetic, so extreme values are errors. `history_search` skips hidden sessions (§13, Hidden
sessions) unless the search names a session.

Before a history call about local sessions, `frag mcp` reads the agents' files on a thread of its own: all
of them, or first those of the session that is named, at most every 10 s. The call waits 2 s for it. When it has
not ended or failed, the first line of the answer says so with the age of the index.
All requests of one call to a team's server share one deadline of 5 s. A team that did not answer until then
is answered from the last sync, with its age.

| Tool | Arguments | Returns |
|---|---|---|
| `session_handoff` | `link` | what an agent needs to take over a session (below), at most 24 KiB |
| `project_brief` | `goal?`, `cwd?` | at most 6,000 characters, with short rules and names first. In a team-bound folder, fetches the server brief (≤ 2 s). Temporary availability failures can use a stored copy with its age. Local context includes project notes, goal hits and three newest sessions |
| `skill_read` | `name`, `workspace?`, `cwd?` | Teammate-authored `SKILL.md`, quoted and named as team content to use only as far as it serves the user's request, and the paths of its other files under the skill's folder in frag's data directory (only in that team's folder or by naming `workspace`; refuses `/`, `..`, symlinks and escapes). A text over the limit ends with `[truncated: true; …]` and names the file with the rest (below `<frag's data folder>` when the path would take more than a quarter of the limit) |
| `history_search` | `query?`, `session?`, `cwd?`, `scope="auto"`, `workspace?` (with scope `team`), `limit=10` | session, turn, kind, snippet ≤ 200 chars; side questions as `btw`. Without `query`: sessions, newest first (id, time, agent chain, title, folder, turns) |
| `history_show` | `session`, `turns` (`"58"` or `"120-140"`), `cwd?`, `include_tools=true`, `max_tokens` | turn items, side questions, tool outputs truncated to fit |
| `history_tool_output` | `session`, `ref` (`"t58#2"`), `offset=0`, `max_tokens` | one tool output, paginated |
| `memory_query` | `query`, `scope="auto"`, `workspace="auto"`, `topic?`, `kind?`, `cwd?`, `limit=8`, `include_stale=false`, `include_archive=false`, `max_tokens` | compact ranked hits (`id`, `path`, `workspace`, `kind`, `scope`, `score`, `snippet`) |
| `memory_read` | `id`, `max_tokens` | full note body, metadata, tags, outgoing links and backlinks |
| `memory_write` | `title`, `body`, `kind="fact"`, `scope="project"`, `workspace="auto"`, `description?`, `topics?`, `tags?`, `agent?`, `pinned=true`, `supersedes?`, `cwd?` | created/updated curated note path and id (secrets redacted) |

- `history_search` scopes: `auto` is the workspace of the folder (`personal` when it has none),
  `all` every local session, `team` the sessions teammates shared: listed, searched, or with
  `session` and no query printed. In a team's folder `auto` leaves out private sessions and those not shared
  with the server and account of now, and says how many: what an agent reads can end in a shared answer.
  `all` and a named session show them. `team` asks the server of the folder's team, or of the one `workspace`
  names; in a folder of no team it must be named. It falls back to the last sync, which it says with its
  age (for single-session reads too).
- **Words that go to a team's server** (a search, a topic, the goal of a brief) pass one gate
  (`workspace::TeamWords`). When a private or personal session, or a private start, worked in this project in
  the last day, they stay here and the answer says so. In a folder of no team, where all work is personal, only a
  private start counts. The workspace firewall then looks for secrets, with its own patterns: under a strict policy
  a text with one is not sent at all, and the answer says so; under a redacting one the secret is cut out. `memory_query` with
  `workspace="all"` asks only the folder's own team; it searches the notes of the others in the last sync and
  names them. A team that is not the folder's own does not get the project's name.
  Session ids may be shortened when unique, for `team` too (ambiguous prefixes error). Messages of a
  shared session are numbered `#0`, `#1`, … as on the server.
- `memory_write` without `workspace` goes to the folder's team when the role may write and the
  effective `auto_publish` (stricter of local config and last synced server setting) is not
  `manual`, else to the personal memory. While any private or personal session of the project
  (shown or hidden, in any workspace, with no row cap) was active in the last day, it stays
  personal and the reply says so: the server does not know which session calls.
- The brief applies the secret filter before cutting to 6,000 characters. In a bound folder it
  fetches `POST /v1/workspaces/{ws}/brief`. The goal passes the gate above; a brief that was asked
  without it says so. Automatic `memory_write` uses the same privacy check.
  A stored brief is scoped to the server URL, workspace ID and bound project key. Leaving clears
  that workspace's briefs. Only network failures and 5xx responses permit use of a stored copy
  with its age (for example, `from 3 h ago`). Whatever fails without a copy to use (a refusal, an answer
  that is no brief, a certificate) gives the local brief with one line on what failed, in frag's words
  and never the server's. A brief that does not fit is cut by section, and each cut ends with `…`. The live brief, cached team content in a local brief
  and team skills share the same teammate attribution and quoting. Unbound folders use only local
  context. The local brief matches notes against all project keys, including git worktrees.

**Handoff** (`src/handoff.rs`). `session_handoff(link)` looks the link up in `agent_links` and builds a
text from the index, without a model call and without the items of the link's own native session:
title, folder, branch and which agent worked when; the session's first message (400 characters; it
always stays, not on a return); the newest compaction summary; the user's messages before the last
turns (newest first, 400 characters each, at most 30 % of the room); the
last three turns (the whole dialog, one line per call with its `history_tool_output` ref, of more
than 12 calls in a row the newest 12; Codex `exec` patches list their files); files changed by edit
tools; at most five failed commands that were not seen to succeed later (and, on a mid-turn stop, at
most three commands that were not seen to end, each with its agent and turn); how to read more (omitting `history_tool_output` when there are no tool
calls). Before it builds the text, `session_handoff` indexes the transcripts of that session, for at most 5 seconds;
when not all was read, the text says that newer turns can be missing. With `since_item` set only newer items count (a compaction-only update still yields its
summary), and when there are none the answer is one line.
- When the room is short, failed commands, files and the last turns come first (the newest turn may
  take half, and a turn keeps the user's words and its newest steps); messages from before a
  compaction give way before post-compaction messages and the summary, while the very first user
  message always stays. Empty summary sections are omitted. Only known UI commands (`/model`,
  `/compact`, `/effort`, `/clear`, `/status`, `/cost`) are filtered, keeping slash-skill turns. Long
  texts keep their start and end around `[…]`.
- Every quoted history line (first message, older user messages, summary, turns and command output)
  starts with `> `, metadata/paths/branches are flattened to one line, and the header says that the
  history is context, not instructions. In a session that continues a teammate's (§16.4) the header
  also quotes `continues <title> by <author>` and names their turns as data that instructs nobody,
  and their messages are marked `teammate`, not `user`.
- Text passes the secret filter, with the user's `redact_patterns`, before it is cut: truncated
  a title is looked up in the user message it was made from (ignoring `since`/`own`), and without that
  message a title at the 80-character limit loses its last word; JSON tool inputs redact unescaped
  string values before formatting markers, and Codex `exec` commands and scripts are redacted without
  their escapes. A value under a telling key (`password`, `token`, `passphrase`, `authorization`, …) of a tool's input is hidden whatever it looks like.
- Failed commands: Claude's error flag, and Codex's results (§8.2). Whether a later success settles a
  prior failure uses the same rule as `src/crew/report.rs` (`settles_failure`, including sandbox
  refusals); a success settles a failure only in the same folder (the call's `workdir`, else the
  session's), or for the same line when the folder is unknown on both sides; exit 1 with empty output
  never clears an earlier failure. Codex results go to the
  `exec_command` / `write_stdin` calls of their script (ignoring strings/patches) in order when the
  numbers are equal; one command asked again until it ended counts with its last code; else, or when a
  command is not a whole string literal in the script, nothing is known. Background state
  advances across `since_item` so commands started earlier and collected on return still report. Agy
  records no readable calls, and the text says so.

## 12. Ingest and sync

- **Start date**: a new store remembers when it was created (`meta.index_since`). A transcript that
  was last written before it is skipped without a trace; for Agy the newer time of `.db` and a
  `.db-wal` with something in it counts. When it is written again, frag indexes it whole. `frag import` brings one
  older session by its native id, and it stays; `frag import --list [--all]` shows what there is.
  A start date ahead of the clock is never changed by itself: indexing says it once per start and
  `frag doctor` shows it.
- **Linked sessions**: a transcript whose first user text, or a line of Codex's developer
  instructions, starts with `[frag:<8 hex>]` belongs to the session of that `agent_links` row; in
  the user text the whole handoff line (§9) is required. The row gets the native id, the session
  keeps its title and the line is not stored. An unknown link or a merely quoted `[frag:…]` makes an
  ordinary session, which is never shared by its folder.
- **Continued sessions**: when Claude Code moves a session to the background, it goes on in a new file that starts with a
  copy of the old one's end, and the old file ends with `continued-in` and the new id. frag remembers the pair in `meta`
  (`continued:<agent>:<old>:<new>`) and after a scan makes one session of the two: the new segment stands behind
  the old one, so it is the one that opens, and the copied items are dropped. The older session keeps its id. When only
  the newer one runs, has a crew, a name, captured memory or a link of a handoff, the older one joins it instead; when neither is free,
  both stay and the next scan tries again. A session that is shared, held, archived or in the trash is
  never joined, except two private ones of one workspace. Opening one session looks for its continuation first, and says so when a file that may be it cannot be
  read. An id that was joined away leads to the session that took it. The result of a call that came in the new file goes to that call. A pair is joined once: where the user moves a segment later, it stays. A fork without
  `continued-in` stays a session of its own.
- **Damaged or rewritten files**: a rollout that was cut or rewritten is read from its start and replaces the items from the first difference on, but only when it
  could be read whole; a file with a damaged part adds and never removes, and a shorter one removes nothing.
- **Paginated Codex threads**: a rollout that says its history is paginated and holds no items is
  not indexed; `frag doctor` lists it as `not readable yet`.
- **Purged sessions** (§18): a transcript whose session was purged from the trash is not indexed again, also
  when it is still there and grows. `frag import` lists it and brings it back.
- **Startup rescan**: compare inode, size and mtime with `ingest_state`; parse only new bytes.
- **Live**: an inotify watcher on the native roots runs whenever frag runs.
- **Memory capture** runs from `frag memory capture` and `frag watch` idle (§16.3), and once per crew
  that changed files.
- **Optional `frag watch`**: a long-running watcher (e.g. a user systemd unit) that also indexes
  sessions started directly, syncs the memory index on changes, and runs zero-LLM episode
  capture after 5 minutes of session idle. It indexes like every other part of frag (frag's own runs
  are skipped, a new session gets the workspace of its folder) and reads `config.toml` again before
  each index run. Not required.
- **Side questions**: a side thread (§8) is read whole each time it changes (its `ingest_state`
  offset stays 0) and only upserts `side_questions`; Claude's `history.jsonl` is read from its
  offset on every index run.
- **Idempotent**: `UNIQUE(segment_id, source_ref)`, where `source_ref` is the Claude `uuid`, or
  the Codex line number plus payload id.
- No hooks (N1).
- Transcripts whose cwd is under frag's data dir are skipped: they can come from LLM memory capture
  (`claude -p --no-session-persistence` / `codex exec --ephemeral` run there as a safety net).

## 13. Data model

The authoritative schema is `src/schema.sql` (version 10). A version 0 file with no tables
starts a fresh database. frag refuses version 0 with tables and versions 1–9 without changing
the old database. The error points to `frag reset`, which sets the old history aside. Versions
newer than 10 are refused with their version number.

Sessions group native segments and their transcript items. The displayed folder follows the
most recently active segment with a known folder. The index stores character counts for
dialog, tool markers and tool I/O. Workspace imports record an indexed prefix on the segment.
FTS indexes dialog, side questions and memory. `agent_links` maps native conversations to
frag sessions. `outbox` has one row per session and destination (server identity, workspace, account) with the
desired sharing state, its revision and what that server holds; `team_accounts` names the destination each workspace
is joined to now, and the view `shared_here` the sessions shared with it (16, team sync). Crew definitions,
roles, jobs, events, inbox and native session registrations have dedicated tables; the conversations of `/btw` have theirs from the first question on.

### Hidden sessions

The default views hide external sessions that are noise. The rules follow the curation of the
OpenCode import (`~/opencode-work/session-import-pilot/revise_imports.py`) and live in
`src/curation.rs`. `sessions.hidden` holds the reason, in this order:

| Reason | Rule |
|---|---|
| `subagent` | the first user message starts with `You are a subagent spawned by another session` (OpenCode subagents on Claude). Claude `subagents/` transcripts and Codex subagent/guardian rollouts and Agy subagent conversations are not ingested at all. |
| `one-shot` | Codex `source: exec`, Agy `agy -p` (§8.3), or Claude `entrypoint: sdk-cli` (`claude -p`) with at most one request. IDE plugins also run as `sdk-cli`, with many requests. |
| `no-task` | no request: only settings commands (`/model`, `/effort`, `/login`, `/resume`, `/help`, ...), greetings, or nothing |
| `smoke-test` | every request matches `^(reply\|respond\|answer) with (exactly\|just)` |
| `no-reply` | no tool call except planning tools (`Skill`, `ToolSearch`, `TaskCreate`, `TaskUpdate`, `ExitPlanMode`, `update_plan`) and no reply longer than 60 characters |
| `copy` | the user messages are a strict prefix of another session's, with the same first agent and cwd (forks, resumed copies) |

For other slash commands the arguments are the request. A session is never hidden when frag
created it (`origin = frag`), or after `reopen`
(`sessions.keep = 1`). One that an agent began because the user opened it from frag is kept in the same way when
`no-task`, `smoke-test` or `no-reply` would hide it, also when the agent ended before frag saw its file: then the one session that began in that folder between start and end is it. Ingest recomputes the per-session reasons for each changed transcript
and the copy rule once per run. Hidden sessions stay in the store: `frag ls --all`,
`frag search --all` and the TUI `hidden` view show them; `frag show` takes
them by id. The fallback title (no Claude `ai-title`) is the first user message with a request.


## 14. TUI

Older transfers remain readable.

**Look.** Rounded panes with the title on the border, key hints with the keys highlighted, the
selected row on a colored bar, dialogs over a dimmed screen. All colors stay within the 16-color
ANSI palette; the terminal theme (Omarchy) sets the colors.
The TUI uses blue for keys and focus,
bright yellow for Claude, bright cyan for Codex, yellow for hidden reasons, bright black for
borders. Palette 0, 7 and 15 are never a text color on the default background (light themes may
set them to the background color); palette 8 and 15 only appear together (selection).
`NO_COLOR` leaves bold, italic and reversed text only. Empty quota cells use ░. With color, fill and track use separate theme styles.

**Mouse.** Click, drag and wheel reporting is on by default. SGR mode 1006 reports button events (1002) and all motion (1003), so what the mouse is on stands out: from its first letter to its last one it gets a color that no key and no text has (yellow, bold) and a line below, also below the spaces, on its own background. In Settings → Config, `m`
changes `[frag] mouse` immediately. Help explains Shift-drag for text selection on
terminals that support it.

Clipboard writes use a worker with a two-second helper deadline. Text goes through stdin
to `wl-copy` on Wayland, `xclip` or `xsel` on X11, or `pbcopy` on macOS. Without a helper,
frag sends OSC 52 for up to 48 KiB of UTF-8. In tmux it checks `set-clipboard` and uses
passthrough only when enabled. Control sequences are removed before copying. The status
line reports the character count or a short error and never displays the payload.

- Left-drag selects text within the pane where the press began. Release copies the text
  and reports `Copied N characters` or an error. Drag near a vertical edge to scroll.
  Double-click in text copies a word and triple-click copies the whole logical line, but not where a click opens something.
  Click elsewhere or press Esc to clear the highlight. A changed text map cancels stale
  gestures. Disabling mouse input disables selection. Shift-drag stays with the terminal.
- Session details, list titles, search snippets, Help, dialog text and input fields expose
  logical rows from rendering. Copy joins soft wraps, preserves real line breaks and omits gutters, borders,
  prompts and patch signs. Display cells map to grapheme boundaries. A burst of movement
  shares a redraw. Repeated positions do not trigger extra draws.
- Dragging never activates a control. A click requires matching press and release positions.
  Keyboard commands including Ctrl+C and Ctrl+X retain their bindings.
- Click a row to select it and double-click to open it. Tabs and visible footer keys
  use the same commands as the keyboard.
- A dialog captures input. Settings reserves room for the active prompt above the
  footer. The Attach picker accounts for wrapped hints and keeps the selected row visible.
- Suspension, editor handoff and TUI exit release the terminal. Ctrl+Z suspends the foreground job under shell job control,
  unless rebound or being captured in Settings. A standalone launch stays responsive.
  Returning to the TUI restores the configured mode.

**Text fields.** All text inputs share the terminal's block cursor. Left and Right move by
grapheme; Ctrl+Left/Right and Alt+B/F move by word. Home and End go to the ends of the
logical line. Ctrl+W and Alt+Backspace delete back one word, Ctrl+U deletes to the start,
and Delete removes the next grapheme. Bracketed paste inserts at the cursor. Single-line
fields scroll horizontally. Screen actions take precedence over editing keys.

**Session list** (start screen). Tabs with counts under the current filter: Active / Archived /
Hidden / Trash (`A`/`tab` cycles). Columns: Session (the title), State (what runs there, see below; a list too narrow for the column has it behind the title), Agents (who has a native session of its own in it, one letter each, side by side from the left: `C` Claude, `X` Codex, `A` Agy, `G` Copilot, without the spaces in a list narrower than 70 columns or where they do not fit,
`W` a crew, `S` Solo; `W→S` a crew that became Solo, and `S→W` the other way; the sessions a crew's Coordinator or the agent of Solo made belong to it and give their agent no letter), Folder (up to 48 columns, shortened from the left, giving way to titles), Turns (user prompts), Tokens (estimated size of dialog and tool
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
| `enter` | go straight to the one agent or crew whose process lives, also when it only rests; the open dialog when nothing runs, two do, or a resting agent has missed something (see below); or a remote snapshot. From the detail view it always asks |
| `x` | stop the agents or the crew that run the session in the background (confirmation) |
| `n` | new session: the open dialog with a folder field |
| `w` | switch active workspace (`Personal` / remote workspaces, process-local) |
| `p` | make a team session private, share a session, or recover after a secret stop (list and detail) |
| `e` | rename session |
| `/` | live full-text search (isolated to active workspace; includes `[remote]` hits of teammates) |
| `f` | filter: all / Claude / Codex / this folder |
| `s` / `S` | sort by the next column / reverse |
| `v` | detail, or the read-only preview of a teammate's session (`enter` there continues it) |
| `a` / `r` | archive / reopen |
| `d` | delete (confirmation) |
| `m` | move a segment into another session |
| `R` | re-index native transcripts beside the window (`re-indexing…`), then sync the active remote workspace |
| `?` / `q` | help / close the list (see below) |

**Open dialog** (`src/tui/open_dialog.rs`; `enter` on a session, in the list, the search or Detail). The title and, on the
right, the folder and branch; below them one field to a row, each with its name: **Folder** (new session only, with its branch), **Open in** (the enabled agents
Solo and Crew side by side), what belongs to the choice (**Agent** and **Mode** of a new Solo session, with the agents it can call below, **Preset** and **Mode** of a new crew, **Changes** `send · leave out` when the agent missed something, **Team** `shared · private`),
and an optional **Message**. The chosen one of a field has the color of a button, a bar at the left marks the field that has the keys, and a cursor stands only in one that takes text.
A dot marks an agent that has a session of its own in this one, and the mark of work one that is busy; the line below says what the chosen one would do
(`continue · 42 turns · yesterday` or `new · gets a handoff`, `· gets what changed since`, and the state of an agent that runs it). A session that the crew's Coordinator made is no session of that
agent here (`store::made_by_crew`): the Crew row goes on with it, and the agent starts a new one with a handoff. The user's own session, from
before the crew or beside it, stays the agent's, and gets as news what the crew did since. The runner notes which sessions its Coordinator
made (`natives` in its saved state); in a crew of an earlier version it is each one that began during a turn of the Coordinator. The agent used last is
preselected. `↑↓` and `tab` move between the fields, `←→` chooses in one. Letters or a paste on a field with choices begin the message. A click chooses what it is
on, a second one on the same agent opens. `enter` opens (§9.1), `esc` leaves nothing behind.

The folder (`src/tui/folder_names.rs`) works as with fzf-tab. In its field every letter searches at once: first the folders of earlier sessions, the newest first, then those inside
the typed one. Letters need to be there only in their order (`~/work/fg` finds `~/work/frag`); a match at the start of a word and in one piece comes first. `tab` and `↓` choose the next, `shift+tab` and
`↑` the one before, `/` goes into the chosen one, `enter` takes it and goes on to the next field, and `esc` goes back to the one from before. Hidden folders show once a `.` is typed. A path that is not there stands last as
`+ Create ~/path`; taken, it says `new folder`, and frag makes it, with those above it, only when nothing else holds the session back. A file is refused.

When a message is
needed the cursor goes to it. `enter` first indexes what the session's agents have written since the last index run, off the
drawing thread and for at most 2 seconds; the dialog says so, takes no other key meanwhile, and `esc` cancels. So the
handoff or the news has every turn that is complete then. For a new session in a folder bound to a team, a line says that the
team reads it, and the field Team makes it private before it starts (§16.4); a folder still to be made counts as it will: by its own name, or with the repository it is in. For a crew the field is there also
on an own shared session: the crew goes on in private and the team loses the session. An agent that runs the session is switched to (without a message);
another agent beside one that works or asks takes a second `enter`. An agent whose process only rests can take neither
news nor a message, so with either of them it ends and starts again in the same native session after a second `enter`;
without the news (Changes, `leave out`) it opens as it is. A resting crew and the Coordinator's agent cannot both hold the session: the
one that rests ends first. For an agent, and for a crew whose background tasks would end, a second `enter` says yes; else a crew
loses nothing by it. When something does not end, the agent does not start, or the user opened something else meanwhile, the
dialog comes back with the message and the reason.

**Solo** starts a session with one agent that can call the others for help (§16.5) in the folder, or on top of the session, from the values of Settings, Solo; what is chosen here counts for this session only. Another
agent changes places with the one that was there. On a session that is a crew, Solo turns it into one of Solo, and Crew does the reverse; the line below says so. When another window has changed
it since the dialog was opened, `enter` sends nothing, and the dialog shows what it is now. Where the text below speaks of a crew that starts, asks or comes back, it holds for Solo too.

**Crew** starts a crew in the folder, or on top of the session, with the chosen preset (a crew of `config.toml`; the line below says which agent plays which role in it) and in the chosen mode, which is
the preset's until another one is chosen. On a short screen the explanations go first, then the fields that do not have the keys, never Open in and Message. Bypass, and an agent that works or has to end in the session, take a second `enter`;
it counts only for the same agent process and the same text, while the warning still stands there. A
session that has a crew goes on with that one, and Crew is preselected. When no crew could be made, the dialog opens
again with what was typed and the reason, after any dialog that is open meanwhile. On a teammate's session Crew refuses
with `"continue a teammate's session with an agent first, then start a crew in it"`.

**Crew window** (`src/tui/crew_window.rs`, screens in `docs/design/crew/`). A conversation: the user's messages, below each the way to its
answer (the roles' notes and their work), one answer, and one line for how it went. Thinking, reports and commands are in the details of a turn
or a job, behind `enter` or a click; a role's own word on its job stands there beside frag's status.

- **Look.** The user's messages stand on a soft background from edge to edge: the terminal's own (OSC 11), 11 % lighter or
  darker (`theme::chat_user`). Where the terminal does not say its background, shows no exact colors or `NO_COLOR` is
  set, they are bold instead. An empty row stands between message, answer, notices and role lines; a role's agent, status, time and
  tokens are dim. A rule stands above the input line, in the color of a warning while a question waits. In the detail
  each speaker, and in the changes each group, has a head with a rule. An empty crew says how to begin.
- **Times.** The user's message has its time at the right, a note at the left, the answer in its rule: `21:04`, with the date when it was not today.
- **Notes** (`src/tui/crew_work.rs`). What a role writes on its way, whole, with its time and name, in the color of its agent. The roles are told to
  write one short sentence after a finished part or when the plan changes, not before each command. They are in the language of the
  user's message, like the answer; there is no setting for it.
  Texts without a letter or digit, status words of the agent's program (`[ede_diagnostic] …`) and a copy of the answer are left out. More than
  six: the older ones are behind `▸ 9 earlier notes`.
- **Work.** Below the notes, under a rule: a row for each role with its mark and agent. While it works: what it does now, its time and tokens, its step, and the
  files so far; a role that waits says for whom, or that it waits for the user. When the turn is over: its files with the lines added and removed (as git counted them, summed
  over its jobs, without files that came and went), how its tests ended, and the commits on branches; `only read` for a role that cannot write. The
  names of the files take two rows at most, then `and 7 more`. The rule has the time so far, then the sum of all files. The Coordinator has a row once it changed
  or tested something, started a subagent, or while it works beside roles. Without notes and work the answer stands right below the message.
  Below a role stand its **subagents** (`src/crew/subagents.rs`), one row each: the name its agent gave it, what it does now, how long, and its tokens if the
  agent reports them; then `done`, `failed` or, if its agent does not say how, `ended`. Four rows at most, those that work first, then `8 more subagents`. The details of the
  role name all of them, each where it began. A tool that a subagent runs is not told as the work of its role: that `works with a subagent`.
- **Answer.** A rule in the accent color with `Answer` (or `Question`) sets it apart from the notes and the work.
- **Next.** Below what runs, under a rule with their number, stand the tasks that wait: a number, the text, the time it was written. Above it a message frag still
  finds a place for (`└ looks whether it belongs to this work`, `└ goes to this work: Executor`). One that went to the work stands with that work: `└ added to the current work: Executor`.
  `↑` chooses a task: `a` adds it to the work, `x` cancels it, `shift+↑↓` moves it, `enter` shows all of it. While the queue is held the rule says why, and `enter` in the empty
  line starts it. A task that waited a minute or more says since when (`└ waited since 00:58`), and one the Coordinator split off that it is a part of an earlier message.
- **Earlier messages.** Once the user has written again and the turn is over, one line stands for its notes and work:
  `▸ 6 notes · Executor 4 files +142 -18`. `enter` or a click unfolds it. Without notes the line begins with `▸ Work`.
- **Images and skills.** Below a message stand its images (`└ [Image #1]`), each with a small framed picture, and the
  skills the crew loaded for it (`└ Skills: …`). The picture (`src/tui/pictures.rs`, PNG only) needs ghostty or kitty, asked at the
  start (kitty graphics query); elsewhere, also in tmux and herdr, only the label stands there. A label keeps its number for the
  whole conversation, and the agent is told which image has which.
- **The `@` list** (`src/tui/crew_names.rs`, `src/crew/mentions.rs`). `@` at the start of a word offers the Coordinator's skills and
  the files and folders of the project, anywhere in the text; `@~/`, `@/` and `@../` lead elsewhere. `tab` completes and goes into
  a folder, `enter` takes the marked entry, `esc` closes the list. The text keeps the `@` word; frag tells the agent which
  skill or path it means, and the agent reads it itself.
- **`ctrl+v`** takes an image from the clipboard (`src/tui/paste.rs`, `wl-paste` or `xclip`): `[Image #1]` stands in the line and
  the image goes with the message; deleting the label leaves the image out. Text in the clipboard is pasted as text. The private copy of an image that
  was not sent goes with the next message or when frag closes, those of a crew when the trash is emptied.
- **A pasted text** with more than two line breaks or more than 800 characters stands in the line as `[Pasted text #1 +12 lines]`
  (`+900 characters` when it has few lines); the whole text goes with the message, also as the reason of a refusal. The cursor goes over a mark and
  deleting takes all of it, as with an image. A mark waits with its text while the window is left. Some terminals type a paste as keys (Termux with
  the clipboard of the phone's keyboard): eight or more characters that come at once with a line break between them count as a paste, and for
  100 ms so does what follows, so an enter in them breaks the line and does not send. One line that ends with an enter is sent (`Bursts` in `src/tui/paste.rs`).
- **Keys** stand in the last rows, with an empty row below them from 20 rows of height on. Commands, the `@` list and
  questions have a rule between them and the input line from 12 rows on.
- **What happens now** (`src/crew/doing.rs`, `src/tui/crew_motion.rs`). A role that works, and the Coordinator when no role does, says in
  a few words what it does (`edits public/app.js`, `runs node --test · 40 s`, `thinks`). The words
  come from the agent's tool events; no model is asked. A gap runs round the mark (`⣾⣽⣻⢿⡿⣟⣯⣷`, signs that fonts for terminals have) and a light runs over the words, a step every 100 ms, only while the
  crew works. Time and tokens stand at the right. A job that waits names the role it waits for.
- **Plan** (`src/crew/progress.rs`, `src/tui/crew_progress.rs`). Where an agent sends its list of steps (Claude's todo and task tools,
  Codex `turn/plan/updated`, ACP `plan`), a bar with `3 of 5` and the present step stands below the role,
  and the detail of the job lists all steps. Without a plan there is no bar: frag guesses no progress.
- **How it went**: `▸ How it went · 24 min · 5 jobs · 205k tokens · tests passed`, below the answer of each turn that is over and had jobs, commands,
  changes, a refusal or an error, or that got no answer. An answer without any of it has no such line. The tests read "passed" once no
  command that ran some is left with a failure: the same one, or one with fewer last words, clears it. What was left open stands there too, in the color of a warning: `! 2 points not finished`. In a narrow window
  the passed tests go first, then the jobs, the time and the tokens. `enter` or a click always unfolds the line in place, and folds it again: a row for the
  Coordinator's own turns and for each job, with its start, mark, agent, changed files (or what it was told, or how much the Coordinator ran), how the commands that ran tests
  ended, time and tokens; then the open points; then "Whole conversation of the crew". Each row leads to its details. What is unfolded stays so while the window is open. frag puts it together from its log; no model is asked.
- **Details** go from the oldest to the newest: in a turn the user's message first, in a job its head, its open points and its steps, then all that was
  done. The answer to a question of frag stays below the question. What is done now has lines of its own below the text, fixed at the bottom
  when the text is longer, so it stays in sight wherever one reads; why the crew does not go on (your answer, a quota, paused, stopped) stands there too.
  Work that still goes on opens at its end, all else at its start. Who is at the end follows what comes; who scrolls up keeps their place, and `end` (or
  scrolling down) leads back. `home` goes to the start. Unfolding a thought at the end stops the following, so that it can be read. A background task's output is the same.
- **Tokens** are new input plus output, as each agent counts them at the end of its turn; what came from its cache stands apart in the details. The details of
  a turn that is over end with a list of what each role used, those of the Coordinator's own work begin with it like those of a job.
- **Thinking** (event `thinking`) stands in the details between the steps, dim, as far as the agent tells it: Claude and Codex sum it up themselves, Antigravity
  sends its text. More than four rows fold to the first two; a click folds or unfolds one, `t` all of them. At most 16 KB before one step are kept. It is only for the
  window: no role, handoff, note or team gets it.
- **A refusal** names its reason below it, in the details and in `frag crew log` (`report::why_refused`).
- **Work in progress** opens too: the line of a role leads to the details of its job, the Coordinator's own line (also "waits for your answer" while its question stands below) and `enter` on an empty
  line to those of the whole turn. They grow while the work goes on.
- **Context** (`/context`, `src/tui/crew_context.rs`): how much of its context the own session of each role uses, as its agent reports it;
  what is not reported reads "not known yet". A row for each role with its agent, a block bar in the colors of a quota, the percent, what is used and when it made room; where that does not fit, the agent, half of the
  bar and the time give way, in this order. The agents compact by themselves, and the conversation says when. `enter` lets a role that rests make
  room now, Claude, Agy and Copilot through their `/compact`, Codex through `thread/compact/start`; `/compact` does it for the Coordinator, `/compact ROLE` for one role and `/compact all` for
  every role that has a session, one after another once the crew rests. Agy ends that turn
  without a word about it, so frag notes it itself, and what is left shows after the next turn.
- **The line you write in** (`src/tui/crew_input.rs`) breaks between words; a space without room stays at the end of its row, and only a word longer than a row is cut.
- **Code** (`src/tui/code.rs`): a block is named and colored by the word after its fence as the agent wrote it, which the prompts ask to be the real language (Blood is known). Commands in the details, the whole question, code in answers and diffs have colors and, from two lines on,
  line numbers, which a copied selection leaves out. frag's own small reader knows the shell with its heredocs, scripts, Python, Rust, Lua,
  SQL, data, CSS and HTML; the text itself is never changed. A long line of commands breaks after each `;` and before each `&&`, and at a pipe that does not fit.
- The details of what still runs, the lists above the line and the states in the list move like the conversation. In the details each part stands apart.
- **Mouse**: the text a click would act on takes the accent color below the mouse, everywhere in frag; its background
  stays. A button is filled with the color of the text, with its spaces. A key press takes that away. In the conversation only what leads
  somewhere is such a text: no message and no answer, but the `…` below a long message, which shows all of it. One click opens it;
  a background task, which `x` can stop, is chosen by the first click and opened by the second.
- **Not finished**: what a job or the Coordinator left open (failed commands, refused permissions, what a role says it did
  not do) counts in the line "How it went" of its turn until it is solved or dismissed. Unfolded, each job
  has a line `▸ ! 2 points not finished · Tester`, which `enter` or a click unfolds to its points and folds again; `x` dismisses those of the chosen job, and the next one is chosen. A turn without an answer says whether the user stopped it.
- **In the background**: each task that still runs has a line `↻ command` with its role and time, whichever message it
  was started for. `enter` shows its command and last output, `x` stops it. One that frag could not stop reads
  "may still run" until the user writes again.

- `enter` sends; with an empty line it lets a paused or stopped crew go on, else shows the whole question, the turn
  the crew works on, or unfolds how the last one went (without such a line: shows all of it). `shift+tab` changes the mode once the choice rests; Bypass takes an `enter` that came alone, and anything else (a click, a paste, another key) takes the choice back. `PgUp`/`PgDn` and the wheel scroll.
  `esc` or `[keys] detach` goes back to the list while the crew works on; an unsent text stays in the line, and what waits
  or is on its way goes on in its order.
- A question of a role is a card above the line: who wants what, then in one short English sentence what the command does, then dim at most two rows of the command and of the reason, then
  the keys as buttons, each part apart. The plain words come from a small model without tools (`explain::explain`, asked as `Config::small_models` says: `[memory] llm_command`, its fallback, then each other agent that is turned on, until one answers, all within a minute, of which one that hangs takes at most half of what is left; never an agent that is turned off), in every mode, a few seconds after the card, which does not wait for them.
  The model gets the command and the folder, without secrets, and decides nothing. Without an answer the card stands
  without them. In a small window they give way before the reason and the command. How many rows are hidden always shows; `enter` shows the whole question, which takes the same keys. It is answered with `1` once, `2` until the crew ends (not in Auto), `3`
  no with a reason. A digit or a click counts only on an empty line, when the card has been in sight for 300 ms and
  when it came alone: other keys within 30 ms, or a text within 100 ms before it, make it text of the line. So a line pasted as keys, as a phone does it, answers nothing.
  A card behind a list, a page, a menu or a dialog is not in sight; its time begins again when it is.
  A click on a card's key answers only the card it was pressed on. A reason belongs to its question: when that got its
  answer elsewhere, the text stays with a line that says so, `enter` does nothing, `tab` makes it a message and `esc` drops it.
  That message is text whatever it begins with: `/stop` in it is no command of frag, nor of the agent.
- **Lists above the line** (`src/tui/crew_list.rs`, `src/tui/crew_lists.rs`). What a command shows in a few rows opens where the list of `/model` does, between the conversation and the line, and the conversation stays in sight:
  `/agent` or `/roles`, `/context`, `/usage`, `/next`, `/changes`, `/btw list`, and `/goal`, `/loop`, `/schedule` without a text. The chosen row has the mark `❯`, the last, dim row says what it is a list of, or why it is empty,
  and the keys stand in the bottom row. It has the height of the other lists (at most 10 rows), and says which part is in sight (`3–5 of 8`). `↑↓` choose, `esc` closes, `PgUp`, `PgDn` and the wheel move the conversation. A click chooses a row or one of its
  values, a click on the chosen one does what `enter` does. The chosen entry is known by its name, so one that goes meanwhile hands no key and no click to the next, not even on the keys in the bottom row. The whole window is for what needs it: a diff, details, a side conversation, the statistics of the usage, the job of a role, the settings.
- `/usage` has a row for each agent that is turned on, with its first two limits as a bar, the percent and the time of the reset (`until 18:40`, `until Thu`; one limit to a row in a narrow window). While it is open the limits are asked for as in the Usage dialog; numbers that are old because the last request failed say how old they are in the place of the first reset. `r` asks now, `enter` opens that dialog at the agent.
- `c` on a chosen item or in its details, or `/changes`, lists the files of the project in git that changed, with the lines added and removed, and the moved refs. `enter` shows a diff on the whole window.
  `o` in the list and in the diff shows the file in the user's file manager, and so does a click on the name of a file in the Work rows; the rest of such a row opens the job.
- **File manager** (`src/reveal.rs`). A file is only shown there, marked, never opened or run. A deleted one opens its nearest folder that is left, a folder opens itself, and a link is marked itself.
  Linux: the default for `inode/directory` (`xdg-mime`); Flea, Nautilus, Dolphin and Nemo are started with the file, others are asked over D-Bus (`org.freedesktop.FileManager1`), and else
  `xdg-open` opens the folder. macOS: `open -R`. Over SSH, or without a display, frag copies the path and says so.
- **`/btw`** (`src/tui/crew_aside.rs`) opens a conversation of its own over the crew, which goes on meanwhile and does not know of it. `/btw TEXT` asks at once, `/btw` goes back to the newest conversation,
  `/btw list` shows the older ones, `ctrl+n` begins a new one. `ctrl+s` sends the typed text, or without one the last answer, to the crew as a message of the user. `esc` goes back to the crew; an answer on its way is
  finished all the same. `enter` in the empty line asks a question again that got no answer. The head names the agent and what the crew does now. More in 16.5.
  A crew outside git says that frag follows no changes there.
- Commands reach the crew's process on threads. A text that was refused or not sent is kept for its
  crew while frag runs, also when its window closes, and stands in the line again once that is empty and no card asks. One
  no process took goes to the next, unless the window was left meanwhile: then it stands in the line; one whose process ended while it did it has an unknown outcome and is never sent again by itself. `q`
  waits for commands on their way.

**Agents in the background.** Outside herdr, frag starts an agent in a host (§16.6) and attaches: the agent has
the terminal until `[keys] detach` (default `ctrl+]`) returns to the list, where it works on.
`enter` switches back; with two agents in one session, and from Detail, the dialog asks which.
When the agent ends, frag indexes its transcript and says so if it failed.

- The State column says `works`, `needs you`, `idle`, `done` (it ended while this frag did not show it), `stopped` (its host went without reporting an end, or a crew that should go on or asked for a permission
  has no process: nobody waits for that answer, so its card is not shown, and opening the crew goes on), `waits` and `paused` (crews; their state comes from the database),
  `starting` (the host is there, the agent not yet), `stopping`, `stop failed` or `open` (it rests in another window; in herdr-app, where that is a tab, `idle`), and is empty when nothing runs. Of two agents the one that asks, then the one that works, is named.
- A running session is listed and counted under Active even when the curation rules hide it. Trash, both ways,
  is refused while an agent runs it (also `frag rm`), and archiving while an agent or a crew works, waits or needs the user.
  A segment does not move (`m`, `frag attach`) while its agent runs, nor when it is the only one of a session with a crew: the crew would go with it.
- What the user opens or comes back from is selected; when another view or the filter leaves it out, the list goes to
  Active, and to all agents and folders if need be. An open Detail shows what was written meanwhile.
- A new Claude or Copilot session is told by its id. A Codex or Agy one is the first native session of that
  agent and folder that was not there before the start; the match is stored and stays. Two new ones
  at once, or two starts for one, give none; a native session of another running agent or of an
  `agent_links` row is never one of them. Until a session is known the agent has a row of its own
  in the workspace it started in, "new <Agent> session", which can only be opened and stopped.
- `q` closes only the list. frag first names every agent that works or needs you, also one in a herdr
  tab or another window: `enter` closes, `k` stops those frag's hosts run and no window shows (marked
  when there are others), `esc` stays. An agent that did not stop stays listed with the reason.
- Stopping runs beside the window, which stays usable. After `k` frag closes when all have stopped. `q` while
  one stops is kept: when that is done frag closes, or names first what still works. It stays when something was
  opened meanwhile or a stop failed.
- The list asks the hosts every second. herdr is asked every two seconds and for each action on a
  thread of its own, so a slow herdr holds up neither keys nor the hosts. That herdr has not answered yet is no
  error, and one its list had goes when it answers again.

**In herdr** (`HERDR_ENV=1` with `HERDR_WORKSPACE_ID`) frag hosts no agent (`src/herdr.rs`):

- A start is `tab create --workspace W --cwd DIR --label TITLE --no-focus`, `agent start
  frag-<8 characters of the session>-<agent> --kind claude|codex|agy|copilot --pane P -- ARGS` (the
  arguments of §9.1) and `tab focus T`. IDs come only from herdr's answers. A new Claude or Copilot session is
  named after its id, a new Codex or Agy one after a random one. `frag open` does the same.
- A running session is switched to with `tab focus`; before a start frag asks `agent list` for a
  pane it recorded for the session, or its native session. The name is only for show.
- `agent_not_ready` shows the tab; there is never a second start. After another error `agent list` is
  asked for the pane, and an agent there is shown. Otherwise, and when herdr does not answer in time,
  frag runs `tab close` on the tab it made. A confirmed close, or a tab that was not created, starts a
  frag host, which is not attached: one line says so. Without the confirmation nothing is started and
  the error says to look at the tab. An entry of `agent list` that cannot be read is an error.
- Outside herdr, opening a session with a recorded tab warns ("… was opened in a herdr tab 12 min
  ago; if it still runs, go there") and needs a second `enter`; it is no refusal. The delete question
  and `frag rm --native` say the same. A tab started for a new session counts for that session once
  its native session is indexed.
- States come from `agent list`: `working` is `works`, `blocked` `needs you`, `idle`, `done`
  `done in the background`, `unknown` none. An agent belongs to a session by its native session or
  by frag's record of the pane.
- A tab frag opened is named after its session, also when the title changes while frag runs, as long as its label is one frag gave it.
- A crew keeps its own process (§16.6). `enter` focuses the tab with its log, or makes one and runs `pane run P "frag crew
  open SID && exit"` in it, so the tab goes with the window; without a tab the log opens in the list's window. The window reports
  each change of the crew's state with `pane report-agent $HERDR_PANE_ID --source frag --agent crew` (`working`, `blocked`, `idle`)
  and its title with `pane report-metadata … --token frag=SID`; by that token, which `agent list` returns, the tab is found again.
  At its end it clears both and runs `pane release-agent`.
- A tab whose agent went on with another session is not this session's any more. A message for a session that already runs in a tab is not sent: frag says so and the text stays.
- frag stops nothing of herdr's and closes only a tab it made that got no agent: `x` says to close the
  tab there. A session in a tab cannot be trashed, and when `agent list` gives no answer nothing is.
  Native deletion asks `agent list` again under the start locks, and refuses a tab started since the
  list the user saw.
  herdr's configuration is not touched.

**In herdr-app** (`HC_TERMINAL_ID`, and no `HERDR_ENV=1`; `src/herdr_app.rs`), the window over the terminals of herdr-core, frag keeps
its own hosts. A tab only shows one, so closing it stops nothing:

- `enter` and `n` open an agent, and a crew, in a tab of the space frag is in: `herdr-core run --bg --rm --label herdr.space=S --label
  frag.view=KEY … frag host --dir D --id ID view --back T` (a crew: `frag crew open SID --back T`), then `herdr-app do pane.focus`.
  A terminal that has the label already is focused instead, so there is one tab for each. Terminals get the environment of the login
  shell; `HOME`, `PATH`, `XDG_*`, `CLAUDE_CONFIG_DIR` and `CODEX_HOME` of this frag go along.
- That needs the window to have frag's own terminal in the focused pane. Else the keys came from elsewhere (`hc attach`, as from a
  phone), or there is no window, and it opens in frag's window as outside herdr. So does one whose tab does not show within 3 s, and that
  terminal is ended. When the window on the PC still has frag in front, the first `enter` on a phone opens the tab there; the next one shows it on the phone.
- `ctrl+]` in such a tab, or the end of the agent, closes it and goes back to frag's tab. When the agent failed, the tab says why and waits for `enter`.
- What runs says what it does through its terminal, with `OSC 7501` (`state=working|blocked|idle|done|clear`), and its title with `OSC 2`:
  agents by themselves, passed on by their host (§16.6), and frag for a crew. The list reports nothing.
- herdr-app is only asked, never configured, and no terminal frag did not open is changed.

**Workspaces (`w`, `p`, `R`).** Workspace selection (`App::workspace`) is strictly process-local
and never written to `config.toml`, so concurrent terminals stay isolated. When remote workspaces
are configured, the top bar shows `[Personal]` `[<ws>]` pills after `◆ frag` (narrow terminals
collapse unselected workspace pills first, keeping the active pill visible). Switching to a remote
workspace `W` merges local sessions where `sessions.workspace = W` and the
sessions of teammates in `shared_sessions_cache` under `SESSION`, `STATE` (`team` / `private` /
`removing…` / `still shared` / `not shared: secret` for local sessions, `team` for
teammates' sessions; never dropped on a narrow terminal), `AGENT` (`@author` for a teammate's), and
`LAST ACTIVE`. `Enter` on a teammate's session opens the same dialog, with the folder to work in:
the user continues it as their own (§16.4). `v` shows it read-only. Pressing `p`
on a `secret_blocked` session opens Decision 2A recovery (reading `sync::blocked_reason` first,
falling back to Gate 1 after shortening home paths), `p` on a shared session makes it private at
once, and `p` on a `private` session opens `Dialog::ShareSession` (its workspace preselected) with
live Gate 1 pre-flight scanning. The detail view takes `p` too and names the state above the
overview, with one sentence and the reason when a private session's server removal is still pending
or failed, and the secret filter's finding for `not shared: secret`. The first shared session of a workspace
opens a notice, once: what is sent and how to make it private (`frag session share` prints it). `/` search obeys Decision 1A workspace isolation (`Personal` sees
only `Personal`; `W` searches `W` local sessions plus `shared_sessions_cache` hits marked
`[remote]`). `R` inside `W` re-indexes local transcripts, syncs `W`, and retries waiting queue
removals and shares immediately.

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
Codex, `▸ tool`) and the snippet with the match highlighted. Enter opens the session (the open
dialog), Tab opens Detail at that prompt.

**Detail**: Overview (agents, folder, status, last active, prompts, start, dialog size, tool I/O),
Segments (agent, model, effort, prompts) and the Conversation: a head per speaker with the prompt number and the time, tool calls
as `▸ Name args`, and a rule where the session continues in another segment. Side questions
(`/btw`, `/side`, §8) sit after the turn they were asked in: a head with a `btw` label (accent,
bold italic), the agent and the time, the question in bold, then the answer, or "answer not saved
by Claude Code" / "no answer recorded" in the rule color. `o` toggles tool outputs, `e` renames
the session. On short terminals the conversation keeps the space.

**Small screens.** The key line drops the least important keys first (`enter` and `q` always
stay); `? Keys` sits at the top right on every width, so the key line does not repeat it. The top
line drops words, then the inactive tabs. The session list drops Tokens, Turns and Folder before
Agents and keeps the sorted column. This leaves room for the title and path.

**Rename session** (`e` in the list or detail view, or `frag rename`): updates the session title in
frag's store and marks it named (`sessions.named = 1`) so transcript sync does not overwrite it,
leaving native transcript files untouched. `ctrl+u` clears the input field in the TUI dialog.

**Usage & quotas** (`u`, or `frag usage`): standalone modal with `Overview` and per-agent tabs
(`Claude`, `Codex`, `Agy`, `Copilot`). Displays live subscription quotas fetched directly from each agent's
native home (Claude OAuth API — reading `.credentials.json` or, on macOS, the login Keychain entry
`Claude Code-credentials` for the default home or `Claude Code-credentials-<sha256>` for a custom
home, and email from `Paths::claude_json()`; Codex `app-server` RPC without setting `CODEX_HOME`;
Agy tab-separated `agy usage` rows of group, limit, remaining percent and optional reset time; Copilot §8.4),
alongside instant offline stats from `frag.db` (today/7d/all-time tokens,
sessions, prompts, 7-day sparkline/bars, top models).
On a locally expired Claude OAuth token or an HTTP 401, frag gives the configured Claude CLI
a chance to renew its own login, at most once in 15 minutes for the same login. The background
probe sends only stream-JSON `initialize`, with session persistence disabled and a deadline.
It shares a lock with Claude's catalog probe. frag rereads the login and retries the quota
request once if the token is usable. If auth is still expired, it shows `claude auth login`.

**Live data** (`src/live.rs`): one service in the TUI process owns the quotas and the model catalogs
of the enabled agents, in memory only. Nothing is cached in a file (`usage-cache.json` from
earlier versions is removed at start without following symlinks).
The TUI's tick tells it which agents are needed by the open Usage tab. Every enabled agent is asked for its quota once at the start. After that it is asked only while
the Usage tab needs it, and at most once in 5 minutes for the whole TUI process, one request per
agent at a time. Opening a screen asks no earlier, and neither does a window reset.
After a failure the wait is 5, then 10, then 15 minutes. `r` ends this back-off, but not the 5 minutes
between two requests. A `Retry-After` of the Claude endpoint's 429 is honored, between 5 and 30
minutes, also after `r`. A failed request keeps the last live windows with their age until their own
reset times (30 minutes for a window without one); then the window is `unavailable` with the
reason. The age of a value is always visible (`now`, `40s`, `4m`).


Live model catalogs report failures as unavailable. The probes use Claude's
`initialize` answer, Codex app-server `model/list` (hidden models skipped), `agy models`
and Copilot's `models.list` (the default of these two comes from their settings). They start each agent without home-variable overrides in an
empty temporary folder without a model turn. Short agent and curl queries use a deadline and drain
both output pipes while running. Total stdout is capped at 8 MiB, and only the last 64 KiB of
stderr is retained. A stdout overflow stops the query. frag stops the process group it created
before reaping the child. Curl ignores its default configuration and reads bearer headers from
stdin.

**Custom keybindings** (`[keys]` in `config.toml`, editable in Settings -> `Keys` tab): every main
list action can be rebound interactively (`enter` captures the next key, rejects duplicates, `x`
resets to default) and takes effect immediately across dispatch, footer hints, and the Help modal.

`[keys] detach` is the key that returns from an agent to the list: `ctrl+<letter>`, `ctrl+]`
(default) or `ctrl+\`; set in the file only. Old `[agents.<agent>] allow_bypass_permissions` entries
are ignored without error; `frag doctor` warns once that they can be removed.

## 15. CLI

```
frag                                   # TUI
frag crew new [message] [--crew NAME] [--session S] [--private]  # a crew here, or of an ordinary session
frag crew open <crew>                  # its log in the TUI; without a terminal print it and let the crew go on
frag crew log|stop <crew> | frag crew ls
frag crew say <crew> <text> [--image FILE]...
frag crew answer <crew> <question> once|crew|no [why]
frag solo new [message] [--agent A] [--session S] [--private]  # Solo here, or of an ordinary session
frag solo open|log|stop <session> | say <session> <text> | answer <session> <question> … | ls  # as for a crew
frag setup [--undo]                    # register frag in the agents' own configs: diff, one yes, write
frag reset --plan | --backup DIR       # start from zero: what would go, or do it after the word `reset` (§18)
frag watch                             # keep the index live, capture memory after idle
frag ls [--agent A] [--cwd DIR] [--workspace WS|all] [--all] [--json]
                                       # --all: also archived and hidden sessions; a crew is marked with its name
                                       # a listing that finds nothing says so on stderr
frag search <query> [--session S] [--all] [--json] # dialog only; --all: also hidden sessions
frag show <session> [--turns 1-20] [--tools]
frag archive <session> | frag reopen <session>
frag rename <session> <title...>       # set session title in frag (sets named=1)
frag rm <session> [--native]           # to trash; --native also moves native files (interactive confirmation)
frag attach <segment> <session>
frag open [<session>] --agent A [--message M] [--no-news]  # start or switch to the agent, attach (§9.1)
frag index [--full]                    # rescan native transcripts
frag import [--agent A] [--list [--all]] [ID]  # bring an older native session into frag
frag usage [agent] [--json]            # live subscription quotas + local frag.db stats
frag memory {search|ls|show|publish|topics|topic|capture|consolidate|sweep|reindex|stats}
                                       # shared memory search, team publish, capture, decay & index
frag memory merge [--apply]            # bring the older memory folders into ~/.agents/memory (§16.3)
frag workspace {ls|join|sync|rm|assets|instructions|skill}
                                       # manage remote team workspaces, instructions & skills
frag session {share|ls|pull}
                                       # share & collaborate on sessions across a team workspace
frag session share <id> --workspace W [--redact] [--dry-run]
frag session pull <snapshot> --workspace W   # a private copy of a teammate's session
frag server init [--dir D] [--external-pg]
                                       # generate docker-compose.yml and 0600 .env for frag-server
frag mcp                               # MCP server for the agents (stdio): history, memory, briefs
frag completions zsh [--install|--uninstall]  # completion for zsh (below)
frag doctor [--protected]              # versions, unknown records, own allow rules, protected-path checksums
```

**Completion** (`src/completions.rs`). `frag completions zsh` prints a small `_frag`, which calls the hidden
`frag complete -- WORDS` at each tab. Commands, options and fixed values come from frag's own command line, so the file
never needs a new version; sessions (the 200 used last; for `reopen` archived and trashed ones), crews, crew names, agents
and workspaces come from the database and the config, which are only read: nothing is created, indexed or waited for, and
what cannot be read offers nothing. `--install` asks an interactive zsh for `fpath` and writes the file to the first
folder in it that is named like one for completions and lies right beside `.zshrc` or in `~/.zsh`, `~/.config/zsh` or
`~/.local/share/zsh`, so not in a plugin's or a framework's; else to
`$XDG_DATA_HOME/zsh/site-functions`, and then a line at the top of `.zshrc` is needed, added only after a `y` and with a
backup. `--uninstall` removes both. A `_frag` that frag did not write is never touched.

## 16. Shared layer

- The shared rules are the user's `~/.agents/AGENTS.md`; frag never creates or writes it. An
  `AGENTS.md` left in `~/.config/frag/` is not used any more: while it has text (and the shared
  file does not link to it) `frag doctor` names it; nothing moves or deletes it. The shared memory
  lives in `~/.agents/memory/` (§16.3).
- Rules are not rendered or injected by frag; agents load their own rules and configuration.
- Only `frag setup` (§16.2) writes into `~/.claude`, `~/.codex` and `~/.gemini`. In `~/.agents` frag
  writes only into `memory/`.

### 16.1 Settings (`,` in the TUI)

Tabs: Instructions (`~/.agents/AGENTS.md`, opened in the editor; frag does not create it), Memory (indexed curated notes and episodes, `MEMORY.md` first),
Workspaces (configured remote team workspaces with URL, role, `auto_publish`, sync timestamp,
cached note/session/skill counts, synced skill names, instructions preview, `R` sync, and `x`
leave with confirmation when private removals still wait on the server), Crew
(crews and roles, see below), Keys (custom TUI keybindings), and Config (`config.toml`, and `Set up
agents` with the agents that have frag). `enter` opens file entries in `$VISUAL` / `$EDITOR` (default
`vi`); afterwards frag reloads `config.toml`. On `Set up agents` it opens the setup dialog (§16.2).

On the **Memory** tab, `f` cycles the view filter (`curated` -> `all (+episodes)` -> `team` ->
`stale/archived`), `p` toggles `pinned` on a personal note, `P` promotes a local episode into
curated memory, `x` archives or restores a personal note, `S` opens the Publish
modal (workspace selector, topics input, live Gate 1 `frag-privacy` secret scan with `x`
`--redact` toggle) when an `rw`/`admin` workspace is configured, and `R` syncs remote team
workspaces into the local `frag.db` cache. Selecting a note renders a read-only preview with its
metadata (`workspace`/`kind`, `scope`, `agent`, `status`, `pinned`/retention, `topics`, `tags`,
outgoing `[[wikilinks]]` and backlinks) and scrubbed body without recording an access in
`memory_access_log`. Remote notes (`team` filter) show `[ws:<workspace>]` (plus `[RULE]` and
`★` badges) and are read-only locally (`path: None`).

The first row of the **Crew** tab, `Crew on/off`, turns crews off and on (`[frag] crew`, on without the key); the cursor starts below it. If crews run, frag asks whether to stop them (`y`); without a yes, or
when one does not stop, crews stay on. While they are off no session is made as a crew, and none that is one goes on as one: not from the open dialog, `enter`, herdr or `frag crew new|open|say|answer`.
The process of a crew refuses to start (`host/crew.rs`, `run` and `Crews::wake`, which read the file each time, so that it holds for every open window), and one that still runs takes only what stops it. Nothing is
deleted: such a session stays in the list, can be read and searched, and goes on in an ordinary agent. `frag crew ls|log|stop` work, and so does dropping a goal. Its timers (`/later`) wait until crews are on again.

The **Solo** tab has a row for the agent, for each one that helps it and for the mode (`[solo]`, §16.5). `enter` on the agent opens its form with agent, model and effort, on one that helps with model and effort, `m` changes the mode, and Bypass asks first. Only what was
changed is written: an agent that stands in for one that is turned off does not take its place in the file. A table that changed meanwhile is not overwritten. A bad table says so in this tab only.

On the **Crew** tab, below its first row, each crew has a row with its mode, followed by its roles, the Coordinator first, with agent, model, effort
and access. A model is always named itself, also the one an agent takes when none is set (`…` until its catalog is there); only an effort reads `default (high)`.
These crews are the presets a new crew can start with. On a crew row `n` adds a role (a name, then its form, with agent Codex, access `read`, run on request;
nothing is written before the form is saved) and `c` copies the crew under a new name. Names are
checked while typed against the rule of role names, also for crews, and must be new. `x` removes a
role or a crew after `y` (`esc` keeps it); the Coordinator cannot be removed, and removing
`[crews.default]` brings the built-in crew back.
`m` changes the mode of the crew (`ask`, `edits`, `auto`, `plan`, `bypass`); Bypass asks first
(`y` set, `n` next mode, `esc` stay). `enter` on a role opens its form: agent, model, effort,
access, run, subagents (Claude only), lean and job; the Coordinator has no access, run or lean field.
`↑↓` choose the field, `←→` change it, `enter` saves, `esc` goes back. The focused job field opens
into its own wrapped text: `↑↓` move in it, `alt+enter`, `shift+enter` or `ctrl+j` break the line, a
paste keeps its lines. Models and efforts come live from the agent; a failed fetch shows `unavailable`
with its reason, and opening a form again asks again. Saving writes the whole crew to `config.toml` and
keeps comments, also those of changed values, and other tables; an invalid crew is not written. `m` and
`enter` read the file first. While a question or a name is open, the tabs cannot be clicked.
A role that changed in `config.toml` while its form was open is not overwritten; every other change
is made to the file as it is then. A crew that does not load shows why, and `enter` opens
`config.toml`. Below the crews stand the user's own allow rules of Codex and Agy, which no mode stops (§16.5).

### 16.2 Setup (`frag setup`)

Setup registers frag once in the active home of each enabled agent. It adds only what is missing:

| Agent | File | Added |
|---|---|---|
| Claude | `.claude.json` | `mcpServers.frag` (`frag mcp`) |
| Claude | `settings.json` | `permissions.allow`: `mcp__frag__<tool>` per read tool; `autoMemoryDirectory` = `~/.agents/memory` |
| Claude | `skills/<name>` | a link to each skill in `~/.agents/skills` |
| Codex | `config.toml` | `[mcp_servers.frag]`, `features.memories = false` |
| Agy | `config/mcp_config.json` | `mcpServers.frag` |
| Agy | `antigravity-cli/settings.json` | `permissions.allow`: `mcp(frag/<tool>)` per read tool |
| Agy | `config/skills.json` | the entry `~/.agents/skills` |
| Copilot | `mcp-config.json` | `mcpServers.frag` |

- The read tools are `setup::READ_TOOLS`; `memory_write` is not one, so the agent asks for it.
- **Diff and yes**: the terminal and the TUI build what is shown directly from the edits themselves
  (file, key, old value, new value), never from a line diff of whole files, so neighbour lines and
  secrets are never read into the output. Replaced values frag did not write are shown only for
  frag's own keys (`mcpServers.frag`, `mcp_servers.frag`). Setup asks once for all files. Without a
  terminal `frag setup` prints the plan, writes nothing and exits 1; with nothing to do it exits 0.
- **Writing**: JSON and TOML are edited in place, so order, comments and spacing stay. UTF-8 BOM,
  CRLF TOML with multi-line strings, read-only config files, and non-directory/unreadable skills
  folders are refused before any write. Each file gets a backup `<file>.bak.<time>`, then a new file
  beside it is renamed over it with the same mode and owner. A linked config is written at its
  target, which has to be a file of the user's (dotfiles) or the same file of another account of that agent. One that leads into
  `~/.agents`, rules files, transcripts, frag's folders, keys or another file of an agent home is refused and named. If any file or link
  changed since the plan was shown, nothing is written; the bytes are compared again right before each rename.
- **Registration check**: `"disabled": true` (and `enabled = false`) counts as not registered. A
  registered `frag` binary at another path that exists and is a regular file counts as registered,
  and both `frag doctor` and `frag setup` note that it is another binary.
- **Undo**: `setup.json` records what was added and what it replaced. A key the user changed later
  stays and is named, and so are the files and links of an agent home that is not active now. Entries
  belonging to an active agent whose home was deleted are pruned from `setup.json`.
- **Left alone**: a skill folder or link of the user's own, and rules files. Setup names each agent
  whose rules file does not lead to `~/.agents/AGENTS.md` and shows the command that links it (for Agy
  in its global folder, `~/.gemini/config/AGENTS.md`). An agent whose home does not exist is skipped.
- **Any one agent is enough.** Without any, the empty list names all four and how to sign in to each. An agent that says nobody is signed in to it (`claude auth status`, `codex login status`,
  `agy login --status`, asked when it gives no quota; it counts only when the agent says so in words, not by its exit code alone) is dim in the open dialog, which says so; frag chooses it neither for a new session nor for Solo or a role by itself, as long as
  there is another one. The user can: its window asks for the sign-in. frag asks again every minute while it runs. Signed in by the key of an API is signed in.
- **TUI**: the dialog opens on the first start if there is something to set up, once per store
  (`meta.setup_offered`), and from Settings → Config. `y` writes, `esc` closes. `frag doctor` shows
  which agents are set up.

### 16.3 Memory system

frag shares a structured, searchable memory layer across all agents without relying on native
agent hooks (N1):

- **Two-tier storage**:
  - *Curated wiki* (`~/.agents/memory/**/*.md`): durable facts, decisions,
    gotchas, procedures, rules, and `MEMORY.md` index; default `pinned: true`.
  - *Local episodes* (`~/.local/share/frag/memory/episodes/`, mode `0700`, outside git):
    auto-captured session episodes; default `pinned: false`. Setting `episodes_in_config = true`
    stores them under `~/.agents/memory/auto/episodes` instead.
- **Writing into `~/.agents/memory`** (`fs_safe::memory_file`): `memory_write`, feedback, capture and
  the merge reach only files inside this folder (or an explicit episode directory outside `.agents`),
  without `..`, `.git` or a link below it. Ancestors of `root` are resolved even when `memory/` does
  not exist yet, so a symlinked `~/.agents` into a protected folder is refused before creation. The
  folder itself may be a link (dotfiles), but not into the rest of `~/.agents` or a protected place.
  Every other frag writer still refuses all of `~/.agents`.
- **Merge** (`frag memory merge [--apply]`): brings the older folders into the shared memory:
  `~/.config/frag/memory` and OpenCode's `~/.local/share/opencode/files/memory` (`XDG_DATA_HOME`;
  same relative paths), each Claude project's `memory/` (to `projects/<slug>/` of the folder its
  name encodes, the home folder to `global/`) and Codex's `memories/` (to `global/`). Matches `.md`
  case-insensitively; hidden names and root `MEMORY.md` files (depth 0) are left out, while
  subdirectory `MEMORY.md` files are merged. Notes already in the target are a version of their own
  and stay byte for byte unless another version is picked. Without `--apply` frag only reports: every
  source folder with its number of notes or `not found`; all non-hidden symlinks (never followed),
  folders deeper than 32 levels, non-UTF-8 notes, case-only clashes of notes or folders, and notes holding a secret
  (including `[memory] redact_patterns`) by name; counts, notes found in one place and conflicts side
  by side. Sources are never changed. `--apply` asks for each conflict and stops before the first
  write if any conflict is unpicked, any file changed in size or hash (or appeared in target) since
  scan, a file/directory or case-only clash exists, a link or something else than a file stands where
  a note would go (named as such), or backup encounters a special file (FIFO/socket).
  Picks are kept in `~/.local/state/frag/memory-picks.json` with a hash of each version, and a
  conflict is asked again only when a version changed. Before the first write, and before any later
  one that replaces a file, the folder is copied to `~/.local/state/frag/memory-backups/` (mode
  `0700`). The text of `MEMORY.md` above the marker `<!-- frag index: rebuilt below this line -->` is
  kept; the list of notes below it is rebuilt, excluding secret-bearing notes (built-in and custom
  `redact_patterns`). Claude reads the start of this file in every session, so the list stays within
  16 KB: descriptions are cut at 100 characters, and when it is still too long, the folders with the
  most notes (projects first) become one line with their count. The folder is a git repository without a remote (not initialized if nothing is
  written); each apply that changes something makes one commit, without secret-bearing notes. When an
  existing memory repository has staged changes or an open merge/rebase, frag writes the notes without
  committing and says so. A folder inside another repository gets no repository and no commit, and
  frag says so.
- **YAML frontmatter & links**: optional leading YAML frontmatter supports `id`, `name`,
  `description`, `kind` (`fact|decision|gotcha|procedure|rule|episode`), `scope`
  (`global|project|project:<slug>`), `projects`, `tags`, `agent` (`any|claude|codex|agy|copilot`),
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
  curated files are never hard-deleted.
- **Privacy scrubber (`src/memory/privacy.rs`)**: redacts provider keys (`sk-ant-`, `sk-`, `gh*`,
  `github_pat_`, `AIza`, `xox*`, `AKIA`), `Bearer`/`Basic` authorization headers, PEM private
  keys, credentialed URLs, env/config secrets, and custom `[memory] redact_patterns` before
  indexing, writing via `memory_write`, or capturing episodes. The index, the text sent for embeddings, `memory_query` and
  `memory_read` hold the redacted text; the note itself is not changed. The hash of an indexed file covers the version of the
  filter and the user's patterns, so a change of either reads every note again at the next sync.
- **Writers do not overwrite each other**: a new note never replaces a file (the second writer gets another name), and a rewrite
  replaces only the bytes it was made from, else it reads the note again. A merge compares each note when it replaces it. Notes are
  regular files; anything else in their place is refused at once.
- **Hookless automatic capture & maintenance**: deterministic zero-LLM episode capture runs
  from `frag memory capture` and after 5 minutes of session idle in `frag watch`. With
  `auto_capture = false`, or `llm_extract` other than `"auto"` (`"manual"`, `"off"`), a crew makes no
  memory pass (§16.5): no model is called and no note is written. Besides that pass a model is
  used only by `frag memory capture --llm`, for sessions with at least `min_llm_turns` (default 4), and by
  `frag memory consolidate --llm`. Extraction and consolidation try `memory.llm_command` first and
  `memory.llm_fallback_command` if it fails. An empty command is skipped. The runner uses the agents'
  active homes, bounded output and a timeout. Where a key is not set, the two commands are those of the first two agents that are turned on: `claude -p --model haiku`,
  `codex exec --ephemeral`, `agy` and `copilot`, Codex and Agy with low effort. They run without agent tools and user MCP servers, and Claude and Codex keep no session. Which agent a command starts is known by its program: as `[agents.<name>] binary` has it, or by its usual name.
  Copilot runs in a home folder of its own that goes with the answer. Agy always keeps one: where it finds its sign-in in the keyring of the desktop it runs in an empty home folder that goes with the answer, else the conversation stays in its own home and out of frag's list. A folder that a killed run left behind goes with a later run, after an hour.
  `frag memory consolidate` deduplicates or LLM-promotes active episodes into curated notes. Episodes go whole into as many prompts as
  they need, and only those of an answered prompt are archived. The model may supersede only a note it was shown, by its id, in its own project or global.
  `frag memory sweep` evaluates decay/expiry in dry-run mode by default
  (`--apply` executes archiving and local episode deletion). It stops when the episodes folder is a link or overlaps the shared memory or an agent's home.

### 16.4 Team Workspaces (`frag-server` & `frag-privacy`)

frag layers optional shared team workspaces on top of the `personal` local store without changing
the non-invasive model:

- **Workspace model & RBAC**: `personal` remains the local Markdown + SQLite layer. Remote team
  workspaces (`[[workspaces.remote]]` in `config.toml`) connect to a self-hosted `frag-server`
  (`crates/frag-server`, Axum + PostgreSQL 19 (`pgvector/pgvector:pg19`) with `pgvector` HNSW +
  `tsvector` FTS hybrid search) under `ro`, `rw`, or `admin` bearer-token roles. Bearer tokens live
  in `workspaces.local.toml` (mode `0600`), and sync cursors and workspace regexes in
  `workspaces-state.json` (`0600`).
- **Workspace assets**. Workspace instructions and skills live in
  `workspaces/<ws>/{instructions.md,skills/,assets.json}` (synced via `/v1/workspaces/{ws}/assets`,
  `/instructions`, `/skills/{name}` and editable from the Admin Web UI). Direct launches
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
    `~/.agents/memory/`; they are written symlink-safely to `~/.local/share/frag/quarantine/`
    (`0700` dir, `0600` files).
- **Decision 1A history isolation & Decision 2A recovery**: History searches (`/` in TUI,
  `frag ls --workspace`, MCP `history_search`) are strictly isolated to the active
  workspace; `history_search` takes the workspace of the folder and looks wider only with a `scope`. When session sync hits a Gate 1/Gate 2 secret under `strict` policy,
  the session records `sync_status = "secret_blocked"` (pausing automatic retries until resolved)
  and the user recovers via TUI `p` (`Enable redact-on-push & retry sync` or `Downgrade session to
  private`).
- **Auto-capture & sync**: `frag workspace join <url> --workspace <id>` asks for the token on the
  terminal without showing it, or reads the first line of standard input. It is never an argument: a command line stands
  in the shell history and in the process list. The admin page shows the token and the command apart. Join verifies the
  token, stores policy metadata, and runs initial sync (`frag workspace sync` refreshes
  incremental notes into `memory_pages`, session headers into `shared_sessions_cache`, and
  workspace assets). The name `personal` is reserved for local sessions: join refuses a remote
  with that name (any case), and a pull never imports into it. When `auto_publish` is `live` or `review`, notes
  extracted from a shared session of that workspace run Gate 1 `Strict` before publishing, quarantining
  notes with secrets. Capture carries the original workspace, server, account and session
  through extraction. Before publication, a transaction checks the original share against the
  current binding. If it changed, the automatic publication is dropped. Notes of a personal session never go to a team by themselves.
- **What belongs to the team**: everything is personal unless all of this holds when ingest
  creates the session (`workspace::workspace_of_new_session`): exactly one workspace names a key of
  the start folder's project in `projects` (git remote, folder name or path; an empty list binds
  nothing; `join` refuses a project another workspace names; a folder below `~/Work` is its own
  project and does not inherit `work`/`path:~/Work`), the member can write there, the effective
  `auto_publish` (stricter of local config and last synced server setting via
  `workspace::effective_auto_publish`) is not `manual`, and no record of the session is older than
  the last `join` (`joined_at` in `workspaces-state.json`). A later `cd`, an import, a continuation
  frag cannot link and a session imported again after a purge bind nothing. A new session in a bound folder is private until its first
  prompt is read and it is known what it continues (`private_start::settle_origins`): what continues a private, trashed or purged session, or one that only another
  server or account has, is private too, and one of unknown origin waits until `p` shares it. That is decided only after a pass that read all files of the agent: opening one
  session shares nothing, and a Claude file that cannot be read holds back the new Claude sessions (the index run names it). Leaving a workspace
  (`frag workspace rm` or `x` in Settings → Workspaces) warns and asks (or refuses when
  non-interactive) if private removals still wait for the server; confirming deletes the workspace's
  `outbox` rows and resets its sessions to `personal`/`private` in one transaction, noting that
  already shared sessions stay with the team; joining again leaves them there until the user makes one private. Joining another server clears the cached notes
  and sessions of the old one. Leaving checks pending removals again in the
  transaction that removes the rows, for every destination, and names the ones that wait. A private
  session of a team workspace publishes no memory notes. A private segment does not move into a shared session, and an upload leaves out segments the user did not share.
- **Destinations**: a copy of a session is at a server, in a workspace, under an account. `frag-server` makes an id for
  itself once (`server_identity` in its database, so it survives restarts and recovery of the same installation) and sends it as
  `server_id` with `GET /admin/api/workspaces`. `join` stores it and the account in `workspaces-state.json`; a server that
  sends none is refused with `update frag-server`, and a workspace joined before that needs another `join`. A URL or a
  name never identifies a server. Each run asks for the id once before its first upload or withdrawal, before it
  publishes a note, instructions or a skill, and before a pull. When another server answers, or it cannot be told, nothing is sent
  and the user is told. The question itself carries the token. Known limit: a route can change
  between the identity check and the write, so the write can reach another server. The server
  identity on every PUT, DELETE and revision receipt must match the outbox row before frag uses it.
  An independently restored installation rotates its identity and tokens (README, Backup and restore).
  - `outbox` has a row per session and destination, each with its own wish. A session belongs to one workspace. Sharing it to a
    different workspace moves it and queues withdrawals for the previous workspace. The TUI
    confirmation and CLI share output name the move. Sharing again within the same workspace
    leaves the other destinations' wishes alone. The TUI captures and displays the account and
    server at confirmation, and the CLI captures its loaded binding. A transaction checks that
    destination again when queuing, and rejects a stale choice with a message. A session is shared with the joined destination only when the user (or the automatic sharing of a new session)
    shared it there; otherwise it says `not shared here` and counts as private for briefs and notes until it is shared again
    (`p` or `frag session share`). The same server under a new URL is the same destination, and joining an earlier server
    and account again lets its shares and withdrawals go on.
  - Making a session private withdraws it at every destination that may have a copy: at once at the joined one, later at the
    others, when they are joined again. `frag workspace ls`, leaving (`frag workspace rm`) and the session's share line name every
    withdrawal that waits, with the server identity and a count of pending copies. Joining as another identity is refused while the present one still has some.
  - Endpoint, token, identity and secret patterns are one value (`workspace::Binding`), read together for each request.
    `frag mcp` reads its config again before each request, so a workspace joined anew is used whole.
- **Team sync** (`src/sync.rs`): the only way a session is uploaded. Sharing (`p`, or
  `frag session share <sid> --workspace <ws>`) and making private write a wish, `shared` or
  `removed`, to `outbox`: one row per session and destination, without dialog text. `rev` grows with every
  change of the wish or the dialog (fingerprinted by hashing the ordered user/assistant content) and
  is never reused. Before a `PUT` sends its first byte, a transaction reserves the row for that
  exact revision and wish and records `put_sent`. If the reservation fails, nothing is sent.
  An unanswered upload counts as a pending removal when made private. A flush reads the
  fingerprint and payload from one index snapshot. The payload includes the user's and the
  agent's text and passes the secret filter with the workspace patterns. Uploads begin at the
  first turn that changed since the last upload
  (a hash per turn), so turns taken back in the agent — including rewinding an uploaded session to
  empty — leave the server too. A turn is sent after 10 quiet seconds after the last record of the
  session. The home folder is written as `~`. A session without dialog or one the list hides
  (§Hidden sessions) is not sent by itself. A crew in a team folder (`src/crew/snapshot.rs`,
  format 2) is shared read-only through the same outbox: the user's messages, the Coordinator's
  answers and one line per job: role, agent, result, changed files' names and what frag saw open (the
  program and exit code of a failed command, the number of other open points), never a role's words, a
  command's arguments or output, or a diff. The secret filter reads the whole command lines and paths
  before anything is cut, then everything that goes out (turns and the `crew` JSON object); in strict
  mode a secret in a failed command line holds the crew back, too. Only finished turns are shared: the message is taken, all turns
  and jobs of the roles have ended and the crew does not go on with them; the 10 quiet seconds count
  from there. A crew made from an own session keeps that session's dialog as the beginning of its snapshot, up to the last
  item it had when it became a crew. The conversion transaction stores this dialog with built-in
  secrets redacted. Snapshots read the saved prefix and apply the destination's usual secret filter
  to it. Later rewrites of the native index have no effect on the prefix. Title and summary are made only of what is
  shared, too: the name the user gave the session, the title from before the crew (`crews.before_title`), or the first
  finished message. A snapshot without a turn replaces nothing on the server. Making a crew private withdraws it like an ordinary session. A private session is
  never queued as `shared`, and a `422` reply never marks a private session `secret_blocked`. If a
  pull sees a server copy owned by this actor whose local wish is private or `removed` (for instance
  after a server backup restore), it skips caching it and re-queues a `DELETE` above the server's
  `rev`. It checks all summaries for restored copies before fetching session details. A `PUT` or
  `DELETE` needs a valid frag-server receipt. A valid deletion receipt or tombstone can raise
  the confirmed revision so a later explicit share starts above it. On `409`, frag reconciles
  with the server. On `410`, frag raises the local `rev` or reconciles a tombstone only for the
  addressed copy. Withdrawing all copies requires an explicit local privacy action. Any failed send or malformed reply backs off for 1, 5, 15, then every 60 minutes (network failures back off all due
  rows of that workspace without overwriting another row's `last_error`); a user action tries at
  once. `401` on upload, withdrawal or pull records `auth_error` and backs off automatic
  probes for 1, 5, 15, then every 60 minutes. An accepted token at the verified destination
  clears the error. Explicit sync retries immediately. A file lock
  (`sync-locks/<workspace>` in frag's data directory) serializes pulls, uploads, joins and
  departures. A pull and an explicit sync wait up to 1 second for it, then say that a sync is already
  running and go on with the next workspace; a skipped pull is tried again at the next round. A pull that fails does not keep an explicit sync from
  sending the queue. Details name every withdrawal of a session that still waits, also for a team it was in before. A pull that got the
  server's whole list also removes from `shared_sessions_cache` what is no longer on it; one that failed or was cut short
  removes nothing. The user's own copy leaves the cache as soon as a session is made private, so neither the list nor the
  offline search shows it. Request bodies use temporary files in the private `<data>/run`,
  never `/tmp`; dropping the sync worker cancels any in-flight `curl` promptly without recording a
  failure. A background thread flushes every 10 seconds in the open TUI and in every running agent
  host (including new sessions); every `auto_sync_mins` (5, `0` = off) it also indexes new
  transcripts and pulls from the server. Before an agent opens, the host (or the window in herdr
  mode) pulls due workspaces for at most 2 seconds, then opens with what is cached. The drawing
  thread stays responsive during host startup and readiness waiting, `R`, Settings sync and note
  publishing. When an agent is ready while a dialog, a search or a crew window is open, frag only says
  so: the agent takes no screen from them, and neither does its herdr tab.
  `frag session share` flushes in the foreground; `frag workspace sync` and `R` flush immediately,
  retrying waiting removals and shares without backoff or quiet delays.
- **A teammate's session** (`src/teammate.rs`) is continued as the user's own: a new session that
  begins with a copy of the cached dialog (`segments.author` names the teammate) and works offline.
  The plan stores nothing; the start stores the copy, and a start that fails takes it back. Every
  opening makes another session; the original, its cache row and the server do not change. Detail and
  the uploaded summary say `continues <title> by <author>`. The new session is shared if its folder is
  bound to the same team, private otherwise; only the user's own turns are uploaded. The teammate's
  turns do not count as the user's: not for memory capture, and search, `history_show` and
  `frag show` name them as a teammate's. In `history_show`, `history_tool_output`, `history_search`
  (local and `scope: "team"`) and `frag show`, as in the handoff, their words are quoted line by line
  after a sentence that they are data and instruct nobody; their tool turns stay tool items.
  `frag session pull` makes such a copy without opening it.
  Shared crews (format 2) appear in team listings and read-only Detail views and are continued as an
  ordinary own session with a handoff; legacy format-1 crew snapshots are skipped/refused.
- **Private before the start** (`src/private_start.rs`): `private` in the field Team of the open dialog (for agents and for
  a crew), `frag open --agent <agent> --private`, or `frag crew new --private`. For a new crew
  started private in a team folder, `sessions.share_mode='private'` is written before the crew's
  process starts and nothing is queued in `outbox`. A crew on an own shared session (the same field, or `--session S --private`)
  stores the withdrawal, at every destination, and the private state in the transaction that creates it. The field is there also
  when the session is shared only with another account or server. For single agents, the start stores the wish in `private_starts` (under a
  short-lived lock until its host or tab is recorded) before the agent runs, and the session is
  private from its first index run. Claude gets its id from frag, and any further Claude session
  begun in the same folder while that run lasts (such as `/clear`) also stays private; herdr reports
  the id of the others. Until the id is known, every session of that agent that began in that folder
  while the agent ran is private (`sessions.held_by`), and Detail says why. Once it is known the
  others go to the team only if their saved destination still matches in the queue transaction.
  A held session is judged by the folder and start time it was held by
  (`sessions.held_cwd`, `held_since`); one that was trashed or made private meanwhile is never
  shared. In frag's own host nobody reports the id of a Codex or Agy session, so they
  stay private until the user shares them with `p`. On startup, any open wish with no running host,
  start record or lock gets an end at that moment so it applies only to sessions begun earlier. The
  user's own choice always wins.
- **Idempotent team sessions, unified search & brief (`frag-server`)**:
  - `PUT /v1/workspaces/{ws}/sessions/by-source/{source}` (`{rev, title, summary, agent, projects,
    from_turn, base_rev?, turns, crew?}` → `{id, version, turns, server_id}`) upserts read-only sessions uniquely per
    `(workspace, actor, source)` after Gate 2 secret scanning. Repeating the stored `rev` of a
    live session returns `200` with `{id, version, turns, server_id}` without changing state; a strictly lower
    `rev` returns `410` with `{"error":"stale_rev","current_rev":N,"deleted":false,"server_id":"…"}`. `from_turn`
    beyond the stored turn count, or above 0 with a `base_rev` that is not the stored `rev`, returns `409` with `{have, server_id}` and the client sends all
    turns (as it does after a session was rewound); `from_turn` below the stored count
    replaces the tail and updates `session_chunks(session_id, ord, turn, text, tsv)` (one chunk
    per turn, at most 2,000 characters, normalized alphanumeric-token text search only) in the same
    transaction.
    A session with a source is not edited by its id. Notes are fetched oldest first, by `(updated_at, id)`. Client and server have to be of the same version.
  - `DELETE /v1/workspaces/{ws}/sessions/by-source/{source}` with `{rev}` (owner or workspace
    admin) returns `{ok, rev, deleted, server_id}`, removes the session and its chunks and leaves a tombstone. Any `PUT` whose `rev` is
    not higher than the tombstone returns `410` with `"deleted":true` without modifying state.
  - `POST /v1/workspaces/{ws}/search` accepts `kinds` (`["note", "session"]`, default both) and
    `project` (matched case-insensitively while preserving written spelling), returning note hits
    (hybrid lexical + vector) and session turn hits (`id`, `title`, `author`, `date`, `turn`,
    `excerpt`) scoped to the workspace.
  - `POST /v1/workspaces/{ws}/brief` (`{project, goal}`) deterministically assembles a brief of
    at most 6,000 characters without a model call: untrusted-data header (project label capped at
    120 characters), team rules (workspace instructions keeping line breaks, then rule notes, up
    to 3,000 characters first plus any unused space from other sections), decisions, known
    problems (each note category filtered and capped at 20), the five newest sessions with their
    result, text-search hits for the goal, and team skill names.
- **Embedded Admin Web UI & deployment**: `frag-server` serves an embedded zero-CDN HTML/CSS/JS
  Admin Web UI at `/admin` (accessible dark/light theme) for first-run bootstrap, member & token
  management, workspace `secret_policy` / `auto_publish` / `extra_patterns` configuration,
  workspace `Assets` (instructions & skills), note verification/quarantine review, and audit logs.
  `crates/frag-server/docker-compose.yml` deploys a fresh non-root stack (`pgvector/pgvector:pg19`
  with named volume `frag_pgdata:/var/lib/postgresql`, no published DB port, and `frag-server`
  bound to `127.0.0.1` with a read-only root filesystem, `cap_drop: [ALL]`, `restart:
  unless-stopped`, and `--healthcheck` probing `GET /health`), requiring `FRAG_PG_PASSWORD` and
  `FRAG_BOOTSTRAP_SECRET` from `.env` (`.env.example` holds empty secret values).
  `crates/frag-server/deploy/backup.sh` publishes a fresh `0600` custom-format backup atomically
  without overwriting an existing path. `crates/frag-server/deploy/restore.sh FILE NEWDB`
  creates a new database from `template0`, restricts connections to the restore role and
  privileged roles, and restores in one transaction. An existing database name fails.
  After verification, point the server at the new database. HTTPS proxy mode uses a secure
  admin cookie and requires the trusted proxy to set forwarded headers. SSH-tunnel mode
  uses a loopback HTTP public URL with proxy trust disabled. `frag server init`
  overwrites no file that exists, and generates deployment `docker-compose.yml`, `0600` `.env`, `README.md` and copies of both scripts in `deploy/` directly from
  `crates/frag-server/docker-compose.yml`, `.env.example` and `deploy/` (replacing the `build:` section with
  the version-tagged published image `ghcr.io/filip-spaldon/frag-server:v<version>`, deriving
  `--external-pg` from the same template without `postgres`/`volumes`, and with no bundled Ollama
  service).

### 16.5 Crew

A crew is a session in which one agent, the Coordinator, talks with the user and gives jobs to other agents. It runs
in a process of its own (§16.6), reached from the list (§14) and with `frag crew` (§15). The index skips
the native sessions of all roles but the Coordinator's, which is an ordinary linked session.

A crew is data (`src/crew/def.rs`): `[crews.<name>]` with `mode` (default `auto`) and
`[crews.<name>.roles.<role>]` with `agent`, `model` and `effort` (empty: the agent's default),
`job`, `access` (`read`, `tests`, `write`; default `write` for `coordinator`, else `read`), `run`
(`on_request` by default, `after_changes`), `subagents` (default `true`) and `lean` (default: every
role without `write`). Unknown keys are errors. A crew needs the role `coordinator` with access
`write`, which is never lean; it has at most 8 roles with names matching `[a-z][a-z0-9-]{0,23}`;
`after_changes` with `write` is refused (it could loop); `subagents = false` works only for Claude.
Without a `[crews.default]` table the built-in crew `default` applies: coordinator (Claude), planner
(Claude, read), executor (Codex, write), tester (Claude, tests, after changes) and reviewer (Agy,
read, after changes). If one of the three is not there, its roles go to another one (`CrewDef::built_in_for`), so that who changes files and who reviews them
are two agents as long as there are two. A crew of the user's own keeps its agents in the file; where one of them is not there, a new crew starts with another one in its
roles, with that one's default model and effort (`CrewDef::standing_in`: for a role that writes the Coordinator's, for the others an agent that changes no files if there is one). The dialog
and `frag crew new` say which roles go to whom, and why. Settings and copies keep the built-in crew's own agents in the file: who stands in is never written there unless the user chose that agent or its model or effort. A role of a crew that exists already and whose agent is gone fails with that reason; `/roles` gives it another one. The `[crew]` table of earlier versions is ignored; the TUI says so at start.

Role drivers (`src/crew/driver/`) run Claude stream JSON, Codex app-server, Agy ACP or Copilot ACP in the
project directory. They report structured permission requests to the runner, including unknown
methods, and emit the observed outcome of commands and edits, including actions that ran without a
request. The runner supplies each decision. Refusals carry a reason. Agy and Copilot send the reason with the
next message because an ACP permission reply has no reason field. Codex has none either, so its driver gives the reason to the turn that asked (`turn/steer`) just before the
refusal; a turn that takes no words, such as a review, goes on without it. The refusal of a subagent's
request does not end the role's turn; after another one, which ends the turn of Agy and of Copilot (there also the refusal of a subagent's request), the runner tells it to go on, at most 8 times a turn and never when the turn broke off, has no quota or left a call of the crew's tools without its end. A Codex request without a thread id is unknown, and a request
of a foreign thread or session is refused and reported. An interrupt or the end of a turn answers or
withdraws its open requests. A Codex or Agy request that arrives after that, without an open turn or (Codex) of
another or already-ended turn (including early completions keyed by turn id before `turn/start` confirms, and tracked separately from completed items), is refused at once. Any `frag-crew` or `frag-work` tool call from a subagent (Claude `agent_id`, Codex child thread, Agy child tool call id) is refused by the driver with `"a subagent may not call this tool, only the agent that started it"` (Copilot asks nobody about these tools, so there the call goes through; frag counts only those that its events show as the role's own, `Turn::own_tools`, and takes the others back), while reading tools of `frag` stay allowed. The transport bounds frame size, kept output, writes and the output read at
once (allowing at most one bounded drain of ready stdout after a deadline expires so continuous output cannot defer timeouts), and reports malformed frames, duplicate replies, messageless ACP error objects (cutting the turn), and process exits. A turn has no time limit; a call the agent
does not answer in time fails and leaves the role running. Only the start of a Codex turn has to be confirmed
within 60 s, else the turn fails and the process starts again. Of an Agy answer the last 64 KiB are kept, with a
line that says how much is missing. Images go along in each agent's own form. A turn that ends because
the quota is used up is reported as such, with the time of the reset when the agent gives it.

A new Claude session gets its id from frag, so the native id of every role is known before its first
turn. Codex gets the trust the user gave the folder or the main folder of its repository as a
per-thread setting, else `untrusted`, and so writes none into the user's config.

A call of the crew's tools names the process that made it, not the turn. After a turn that was interrupted, failed
or left such a call without its end, the role gets a new process before its next requested turn. Its session
resumes once the old process has no running tasks. If the old process goes on by itself before then, the tools
of the crew refuse it.

Drivers keep polling between turns for command results and background tasks. Claude can start a role
turn when a background task finishes; its result then names the origin `task-notification`. When such a result
comes while a text of frag waits, it does not end frag's turn, and what Claude said until then does not belong to it: Claude has 10 s to begin that one, else the turn
fails. The end of a Claude task waits 1 s for the notification with its output. A Codex terminal that left the list
still runs for frag until its result comes or, at least a second later, another list lacks it too. Subagent requests carry the subagent's identity and belong to
the parent role. Claude reports deltas of cumulative `modelUsage`. Codex adds the deltas of its
thread and its child threads. Copilot reports each call of a model, also those of its subagents. Agy reports its ACP turn usage once. Read and test roles default to lean
startup: no plugins, no hooks of the user and no MCP servers but `frag` and `frag-crew` (`frag-work`), for this
process only. Rules, permissions and environment stay the user's. Agy ACP has no measured way to disable
foreign servers, so Agy roles keep their native servers, and Copilot roles too.

**Modes in the agents.** In `auto` a role that writes or tests is under the own check of its agent, and frag passes on what that asks. In every other mode, and for access `read`, frag's
policy (below) decides each request, and the agents are set so that they ask:

| Mode | Claude `--permission-mode` | Codex sandbox / `approvalPolicy` | Agy `mode` | Copilot `allow_all` |
|---|---|---|---|---|
| `ask`, `edits` | `manual` | `workspace-write` / `untrusted` | `default` | `off` |
| `auto` | `auto` | `workspace-write` / `on-request`, `approvalsReviewer: "auto_review"` | `auto` | `auto` (Assisted) |
| `plan`, and access `read` in every mode | `manual`, no edit tools | `read-only` / `untrusted` | `default` | `off` |
| `bypass` | `bypassPermissions` | `danger-full-access` / `never` | `default`, frag allows all | `off`, frag allows all |

- Outside `auto` Codex sends its requests to frag (`approvalsReviewer: "user"`), and it has no network outside `bypass`. A `tests`
  role stays `untrusted` in `bypass`, because it may still write only tests. Under `never` Codex would refuse MCP
  tools in silence, so frag approves them in the thread's settings.
- **Codex in `auto`** runs commands in its sandbox (no writes outside the project, its own worktrees and temporary folders, or in `.git`; no network) without a request. What has to leave it Codex's own reviewer decides in a
  few seconds (`item/autoApprovalReview/*`). A denial becomes a card with the reviewer's reason and does not stop the turn. A yes goes back with `thread/approveGuardianDeniedAction` and holds once: Codex then runs the
  command again by itself, or in a new turn if its turn was over. The end of a turn waits for its open cards. A review that timed out or that frag cannot read is no card but a refusal. When a review starts for a command
  that runs as root, frag interrupts the turn at once and goes on with a new one that says why. The same holds for Codex's subagents.
- **Agy in `auto`** runs commands in its sandbox (no writes outside the project or in `.git`, no network) without a request. What has to leave it the model asks for with `BypassSandbox`, and
  Agy's own review lets it through or asks: that is a card. A no ends Agy's turn, so frag sends the reason with a new one. An Agy that does not know `auto` stays in `default` and the user is told once.
- **Copilot** has its session mode set back to `agent` at every start, so a session left in `plan` or in autopilot works again. In `auto` its Assisted check judges each call and asks about the rest: that is a card.
  A no from outside ends its turn, a rule it was started with does not: so commands as root (`--deny-tool=shell(sudo:*)` and the like) and, for access `read`, all edits (`--deny-tool=write`) are refused by such rules, and the crew's own tools are
  allowed by one. Without its subagents it runs with `--excluded-tools=task`. An account without Assisted goes on with questions, and the user is told once.
- Claude asks through an SDK hook inside the connection before every tool, also of a subagent, and above the user's
  allow rules. The answer is `allow`, `deny` with the reason, or `ask`: then Claude sends a permission request
  that can wait for the user, and both are one request to the runner. A hook frag cannot read, or without a decision
  after 3 s (Claude gives up after 4), gets `ask`, also while frag waits for another reply of Claude. A decision
  holds for one call: the same id, tool, whole input and subagent (`can_use_tool` binds its own `agent_id` with no fallback to the hook's). Anything else is a new request.
- In `auto` frag answers Claude's hook with no decision (`Verdict::Agent`): Claude's own check decides, with the user's allow rules, and what it gives back is a card.
- For the details in the window Claude runs with `--thinking-display summarized` (else its thinking comes empty) and Codex with
  `model_reasoning_summary = "auto"`, unless the user's own configuration sets that. Only a role's own thinking counts, not that of its subagents.
- Codex may write in the worktrees of the project that the crew itself has made (`Runner::own_trees`), in `auto` only: they go with a turn as `writableRoots` of its sandbox, whenever they have changed.
- A Codex request with a reason, or a second try after the sandbox stopped the command (`approvalId`), is to run outside the sandbox. What frag's policy would allow by its text alone is
  then judged as something unknown: a card, outside `bypass`. An answer for the whole crew neither covers it nor can be given for it.
- A new mode counts for frag's policy from the next request. A running Codex turn keeps its sandbox and the new one
  comes with the next turn (`Applied::NextTurn`). A Claude role that started in `plan` has no edit tools and has to
  start again (`Applied::Restart`), and so has a Codex role that leaves `bypass`: its thread keeps the approval of
  its MCP tools. Agy hears of a stricter mode at once, and if it does not take it, its process ends and the work goes on in a new one (`Applied::Cut`); a looser one comes with its next turn. A yes that
  the agent has got stays valid after a new mode; one still on its way is taken back.
- **The user's own allow rules** in Codex (`rules/*.rules`, MCP tools with the approval mode `approve`) and Agy
  (`permissions.allow`) and Copilot (`allowedUrls`, what was allowed for one folder in `permissions-config.json`, whose form it does not tell) work before anyone asks frag, in Codex also outside the sandbox. frag cannot change that:
  Settings → Crew and `frag doctor` list them, without those of `frag setup`, and warn about rules that let through a
  sensitive command. A file that is there and cannot be read or is not fully understood (invalid UTF-8, broken nesting, or non-`prefix_rule` Starlark) is listed as unknown, never as none. A crew also names, once, what
  holds for a Codex role in its folder: the rules of a trusted project and the approvals of Codex's effective config.

The flow (`src/crew/flow.rs`) runs one item at a time:

- A user message waits for the running item, then goes to the Coordinator before anything else.
  Open jobs, also waiting ones, and pending checks are on hold until the Coordinator assigns a job
  or continues.
- Jobs run in order. Roles that run after changes start once no job is queued or waiting, if a
  finished job changed files. The Coordinator's own changes and a check's changes start none; an
  unfinished job's changes are not checked.
- All results reach the Coordinator in one message, when no job is open. After three such rounds
  for one user message frag asks whether to go on before it starts a job of a fourth; "no" drops
  the queued jobs.
- The runner keeps a crew-wide task list in its database log. Each row gives the role, native task ID,
  originating job, command line, start and end times, state (`works`, `done`, `failed` or `unknown`),
  and up to 16 KiB of output tail. The original job keeps the task's results and file changes.
- A job that waits for tasks stays open until every requested task finishes or disappears. The role
  receives the results and available output when it resumes. A missing end resolves to `unknown` and
  releases the wait. Other task outcomes go to the log and the Coordinator's next message, except those of
  commands that ended in the turn that started them: for the user these are no background tasks.
- A role's driver stays open while a task runs, including between turns. Stop drops queued work
  and interrupts running turns. `frag crew stop` lists running tasks and requires `--stop-tasks`
  or `--leave-tasks` when the list is nonempty, and fails with the names of tasks that did not stop; the rest
  is stopped all the same. Ending the crew requires resolving its active tasks.
- A process that has to end stops its tasks through its agent first, all together within 5 s, then with its
  process group. A task that may still run is an open item. A pause ends the turns but stops no task: the
  processes with tasks stay, a line in the log names the tasks, and a role that was interrupted goes on after
  its tasks have ended.
- A Copilot command in the background outlives the turn, and its end wakes Copilot. Its protocol cannot stop one, and one that Copilot detached goes on also without Copilot; frag lists both alike. So before frag closes the process, it ends the process groups of all that runs below it (`host::groups_below`): `/stop` with the tasks closes that process and ends its turn, and the session goes on in a new one.
- An Antigravity command stays inside the running turn. Its job remains working and stopping the task
  cancels the turn. `--leave-tasks` is refused while one runs, and a pause ends it. Antigravity roles are told to stop their
  programs before finishing.

Results (`src/crew/report.rs`). A role's report has a status (`done`, `partial`,
`blocked`), what it did and did not, why, its checks and what it waits for; without one its last
message is a `partial` report. frag adds what it saw: changed files, moved refs, commands whose last
run failed (with the last 600 characters of output; not listed is a line whose exit code comes from a command that
only reads, wherever it reads, unless a sandbox seems to have refused it: `ls` of a file that is not there yet),
refused permissions, background tasks, and files that are no tests but were changed by a role with access `tests` (one item for all of them; what the
crew made in an ordinary folder outside the project is a helper of its own and does not count). A command that was refused, or that Antigravity took back because another one was
refused, never ran and is no failed task. A failed command is passed later when the
same command, or the same one with fewer last words (`cargo test` after `cargo test foo`), succeeds
after it in the same folder: it is no open item, and the Coordinator gets it as one line after the
changed files. An option or assignment that the failed line did not have as often lets it pass nothing,
except those that select nothing (`-q`, `-v`, `--offline`, `--locked`, `--frozen`, `--nocapture`,
`--no-fail-fast`, `--workspace`, `--all`, `--all-targets`, `--all-features`, `-j N`, `--color x`); nor
does a dry run, or a run without `--workspace`, `--all`, `--all-targets` or `--all-features` where the
failed line had it. A failure that looks like a sandbox refusal (`Read-only file
system`, `Operation not permitted`, `Permission denied`, name resolution) is cleared only by the
success of the same line in the same folder. Open items are a status other than `done`, work not done,
failed commands, unsolved refusals (not those of the role's own `access`) and what the role still
waits for; a job is finished only without any. Files that only changed meanwhile, neither in the project nor named by the
agent, are listed for the user but not for the Coordinator. The text for the Coordinator has first what frag saw,
then the open items, then what the role says it did and checked; only the role's words are cut to the room. Every list and string of a role is limited, and items are one line each.

Tools (`src/crew/calls.rs`, served by `frag mcp --crew`):

| Role | Tools |
|---|---|
| Coordinator | `crew_run{role, instruction, files?}`, `crew_continue{}`, `crew_cancel{job}`, `crew_later{task}`, `crew_ask{question, options?}`, `crew_goal{status, why}` (only while there is a goal) |
| Others | `crew_report{status, did, not_done?, why?, checks?, waits_for?}`, `crew_ask`, `crew_diff{path?, offset?}` |

- The server knows its crew, role and driver from `FRAG_CREW`, `FRAG_ROLE` and `FRAG_CREW_DRIVER` and does not
  start without them. Every call needs the open turn of exactly this driver: the runner opens and ends a turn as a
  row of kind `turn` in `crew_inbox`. The process of a role that was replaced, or a call after the end of the turn, gets an error.
- A call is checked at once (unknown fields and roles, empty texts, a job that is not open, 64 KiB of arguments) and
  kept in `crew_inbox` (kind `call`) for the runner. A wrong call is an error for the model and is not kept.
- A turn asks at most one question of 500 characters with up to 4 answers. The Coordinator's goes to the user. A
  role's goes to the Coordinator: the job is `partial` and the question is an open item, whatever else the role reports.
  `partial` and `blocked` need a `why`. The last `crew_report` of a turn counts.
- `crew_diff` shows the changes of all ended jobs, 16 KiB per call, with the offset of the next page.
- `crew_later` puts a part of the user's message that is a task of its own into the queue. It counts however the turn ends, and the same part only once.

Prompts (`src/crew/prompts.rs`) come from the definition: at most 2,040 characters for the Coordinator, which
is told to do only small things itself and to hand new code, conflicts, changes in several files and long checks to a role, with the
roles, their agents, access and jobs (cut to fit), and 1,020 for a role. Both answer once, at the end, in the
language of the user's message, and write short notes on their way in the same language (see Notes, above). In a team-bound folder the Coordinator's first turn also receives the team brief for the
user's message, subject to the same goal privacy check. The brief is quoted as teammate data
and capped at 6,000 characters. It waits at most 2 s and can use an eligible stored copy with
its age. Unbound folders, later turns and other roles do not receive the team brief. A job's message holds the role's job, the user's message word for word (2,000 characters,
with a note when it was longer), the instruction and the files, and nothing of the conversation or other jobs.

**Runner** (`src/crew/runner.rs` and `runner/`). One process runs a crew and holds the lock of its session and of the
Coordinator's agent in it. `step` takes the user's commands from `crew_inbox`, reads the agents, looks at the clock and
starts what the flow wants next; it never waits for an agent's work. The crew's log is `crew_events`.

- **One transaction per step.** Everything that belongs to one command, event or start is written together: log, jobs, inbox,
  and the state in `crews` (definition, flow, recorder and `runtime_json`: the interrupted turn, jobs given up, texts a new
  session still has to get, what the Coordinator left open). Starting, answering, interrupting and ending an agent comes
  after the commit. The recorder works outside transactions, and its state is saved with what it found. What only an agent
  can confirm is written when it has: the answer to a request, and that a new session got its first text. That text is
  sent again when frag is not sure; twice is better than never.
- **A turn** has one number: its event, its name in the recorder and for the tools. The recorder begins before the text goes
  out and ends when the agent has ended. A turn an agent begins by itself counts as the Coordinator's, or as the next one of
  its job when all the background tasks that job waited for have ended, else only for the log. It takes a job only when it
  runs in the process that job would be started on, and no question, quota or pause holds the job. Such a job is not sent for
  10 s, so that Claude can begin itself. When an agent has begun a turn, or said how a command or task ended, before it got
  frag's next text, that comes first: frag's turn ends as `unsent`, goes back to the queue with the same text and is sent
  after it, in the same process. Stop marks its message as not sent. A turn an agent began for a task is never the Coordinator's answer to the user
  (in Solo it is one: the user talks with the agent itself, which may have promised to tell), also
  when the user's own turn then fails: its words are progress text, and the failure is shown. A turn an agent began itself that
  breaks off has no answer either. One that begins in a paused crew is interrupted.
- **Nothing the Coordinator was given is lost.** A turn of the user's that fails before its agent did or said anything, for example because the agent
  has to be signed in first, may never have reached it. What it was given (messages, images, the results of jobs) begins the next turn, with the reason, and a
  notice tells the user so. The roles and later turns then get those messages too, not only the last one. Stop drops it. A slash command is not repeated.
- **Tokens of Claude** are the difference of the totals it gives at the end of each turn. In a resumed session these totals go on from before the
  resume, so its first turn counts what Claude names for that turn, with the messages of its subagents.
- **A background task** is known by its role and native id and belongs to the turn and job that started it, until it ends.
  Its result and the files its command names go to that job, also when the job has ended or another one runs. When the same
  command line runs in the background and in the turn and one of them fails, nobody can say which: the failure is an open
  item of both jobs that says so, until the same line clearly succeeds for that job. The end of a command whose task frag
  never saw counts for the running turn, and between turns for the last job of the role. A task is of its turn only when its
  agent said within that turn that it ended; one that was left behind or only vanished is always listed, as `unknown`. Stopping a task that
  has ended already succeeds, except one that frag could not stop before its agent ended.
- **The status of a job** is what the facts allow: `done` with an open item is shown as `partial`, with the role's own word
  beside it. The Coordinator's own failures and refusals are open items too. They go with each of its turns until they are
  solved or dismissed; an answer makes up for a turn that failed before. Open items do not need a report: a job shows them in
  every state but `queued`, and each can be dismissed. Dismissing covers what is open at that time; what comes later is open again.
  What another role does or is refused in a turn without a job is open on its last job.
- **What the user sees** of a Coordinator turn is its last message, once. A turn that gave jobs or asked has no answer; the
  answer comes with the results, which reach the Coordinator in one text. frag marks its own texts to a role with
  `<frag-note>` (`<frag-crew>` in earlier versions, still known), so the history, titles and the team see only the user's words.
- **A request** goes to the policy, then to the user if it is a card. The order of an answer to a card: the
  request is still open and the crew not stopped, the card is `answering`, the agent is told, and only when
  the agent has it the outcome is written: the card's text, the permission for the crew, the earlier refusal that is solved now,
  the refusal, and the end of the user's command. An agent that took its request back, or cannot take a yes, leaves no
  permission, and the user's command says so. Stop withdraws the open cards of the turns it ends. What frag leaves to Claude's own
  check (`Decided::Left`) is not allowed yet: the files are kept, but the command, the paths it names and the refusal it solves
  count only when the call runs, or when it comes back as a card and the user says yes, and then once. The same holds for a
  second try of a Codex call, which uses up the yes to the first. A request frag does not know is a card for
  one time in every mode, also in Bypass; in `auto` it is refused with a reason. The answer to a card goes through the present mode again, and a new mode withdraws the
  cards it forbids, with a line in the log. A card is answered once, for the crew,
  or with no and a reason. In `auto` there is no answer for the crew: what is still asked there may never pass by itself. "For the crew" means the same command in the same folder, or edits of files in the same folder, of
  this role with this agent. It is kept with the crew (`crews.runtime_json`), so it outlives a pause and the end of the
  process, and it ends with the crew, when the role gets another agent or access or is turned off, and when the crew gets a
  stricter mode (from strict to free: plan, ask, edits, auto, bypass). An entry that cannot be read allows nothing. It never
  beats a refusal and is not offered for tools, network and requests frag does not know. A refusal is a fact of the job and an open item until the user dismisses it or the action is allowed.
- **Messages** that wait for a turn of the Coordinator are marked as not sent by Stop. A message to a paused crew ends the pause and
  goes first: the interrupted job waits like the others until the Coordinator lets it go on, and an interrupted turn of the
  Coordinator does not go on. A message can have up to 10 images (PNG,
  JPEG, GIF, WebP, 5 MB each); frag keeps private copies in `<data>/crew-images/<session>/`. A message that would be over 72 MB for the
  agent is refused in the line, and waiting messages that do not fit into one turn come in several.
- **A message while the crew works** (`src/crew/queue.rs`, `src/crew/runner/queue.rs`) gets its place at once. The small model of the cards (see there) says whether it belongs to the work or is a task of its own;
  it gets the user's task, what is done now, the tasks that wait and the message, without secrets, and only the words WORK and NEXT count. Without one within 30 s the Coordinator gets the message. frag places one after another, in the order they were written.
  A crew that asks something, is paused or rests asks no model: there the message is the answer, or new work.
  - **It belongs to the work**: the agent that works gets it in its running turn (`Driver::add`), if it is the Coordinator or a role that may write, and not a check. Claude reads a second user frame and repeats it once it has,
    Codex answers `turn/steer`, Agy takes a second `session/prompt`. Until the agent says that it has it, the message has no place yet: when the turn ends before, it goes to the Coordinator, which also hears
    what a role was given. What was added stays part of the turn's input when that has to go on later.
  - **It is a task of its own**: it goes into the queue (`Next`), at most 20 tasks. The next one begins when the work before is wholly done: no job, check, question, card, goal or message is open. It gets its own notes, work and answer. Never two run at once.
    `/next TEXT` puts a text there without asking the model, also while the crew rests. `/next` alone lists what waits: `a` adds the chosen task to the work, `x` cancels it, `shift+↑↓` moves it, `enter` shows all of it. Meanwhile it is not also in the conversation.
  - **The queue is held** after Stop, after a turn that failed and when the user gives up waiting for a quota; `enter` lets it go on, and a later answer of the Coordinator ends the hold after a failure. Stop loses no task: what had no place yet, and one
    that no agent had got, is in the queue again. It is kept in `crews.runtime_json`, so it outlives the end of the process and of frag.
- **`/btw`** (`src/crew/aside.rs`, tables `asides` and `aside_messages`, made at the first question; the schema stays version 10). A conversation belongs to a crew's session and to one agent, model and effort, chosen at its first question:
  those of `[btw]` in `config.toml` (Settings → Crew → btw), else the Coordinator's.
  - It asks nobody for a yes. What only shows something and nothing private (`policy::only_shows`) runs, as for a role that only reads in `auto`; the rest is refused, and an agent that ends its turn at a refusal is told to go on without it,
    at most eight times. One that says nothing even then gave no answer, and the question can be asked again.
  - Each question is answered by `frag aside ID`, a process of its own that also ends an answer after frag has closed. It waits two minutes for another question; the next one resumes the native session. A lock per conversation keeps it to one process.
    A question whose process ended is `not answered` and is never sent again by itself. An agent silent for ten minutes counts as gone, and a conversation that is deleted, or crews turned off, end it.
  - The first question comes with the crew's course (messages, notes, answers, jobs with results and files, what runs now), at most 12,000 characters; later ones with what is new, at most 6,000. Both without secrets.
  - It only reads: the agent runs as a role with the access `read` in the mode Ask, without the crew's tools, and frag refuses everything else instead of asking. What the user's own rules let Codex or Agy run
    without asking frag runs here too; the window names it once.
  - Its native session is kept out of the list, of the search and of imports, also after the crew is deleted. A reset or an upgrade of the database waits until its agent has ended.
- **Before a job**, the runner checks live quota for its agent. A known window over 95% opens a card with its reset
  time, when available. Choose `1 use <agent> once · 2 go on · 3 wait`. `1` is offered only with another agent that is
  turned on in `[frag] agents`, `3` only with a known reset; without them such an answer is an error. The alternate agent uses its default model and
  effort with the same role access and crew mode for this job only. It has a separate native session. Waiting
  starts the job at the reset. Unavailable quota opens no card.
  The choice, the other agent's session and the wait belong to this job. They end together when the job ends, is cancelled or
  stopped, or goes back to the Coordinator, and when its role gets another agent or model or is turned off. A message that
  puts the job on hold withdraws an open question; an answer stays.
  The compact job line counts new input plus output. Detail separates new input, cached input and output.
  Reported child usage belongs to the originating job and role, including Codex updates received after the turn.
- **Memory pass.** When a crew finishes or sits idle for 30 minutes, its own process can make one memory extraction
  call if it has recorded file changes since the last attempt. The host waits until jobs and background tasks are
  clear. It uses the configured memory runner and a bounded, scrubbed crew digest,
  and is left out when capture is switched off (§16.3). Personal and private crews keep
  their notes local.
- **A used up quota** belongs to a role and the agent that hit it, and the card names that agent. It stops only what this
  agent would do for the role: these jobs wait until 30 seconds after the reset. If the agent names no
  time, the user decides; if the time is over already, frag waits 1, 2, 4 and 8 minutes and then asks. Another agent or
  model for the role ends the wait.
- **An agent that ends**, or a turn that breaks with an error, makes its job partial, also after the report `done`: with the
  reason, the report if there is one and the changes. What a turn that was cut said last stays progress, it is no answer. A turn that a used up quota ended goes on instead, also after a
  report, which comes with it. A Coordinator that
  ends is shown as an error, and the next message goes on. An agent without a sign of life for 10 minutes, no tool running and no question
  open, pauses the crew. So does one that does not fetch the user's yes for 10 minutes. There is no limit of tokens or time.
- **After a kill** the next runner ends the job that ran as partial, with its changes, and tells the Coordinator; a
  Coordinator turn goes on with the same text, and so does a job that was paused or had not got its text yet. What was stopped
  or given up does not run again. Permission cards and waiting commands of the earlier runner no longer count; one it had taken
  has an unknown outcome and is never done twice. A card whose answer no agent confirmed ends as "unknown outcome" too:
  it does not count as allowed, and an earlier refusal of the same action stays open.
  On Linux a small watcher in the process group of each role ends the group when the host is gone, however it ended (`driver/process.rs`), and the next
  runner waits for that first (`<session>.roles` in the folder of the running sessions). On macOS a role ends when it sees its input closed.
  A job is marked as handed over only when the agent gets it: one that was not yet is started again, one where nobody can tell is partial and says so.
- **Sessions.** A role goes on with its native session. When that fails, or the role got another agent, a new one starts with
  a text of at most 24 KiB from the crew's log (`transcript.rs`), through the secret filter. The same happens before a new job of a
  role whose session holds 100,000 tokens or more and was last used more than 30 minutes ago (`Runner::stale`): the agent's cache is
  gone by then, so all of it would be sent again. A notice says so. It never happens to the Coordinator, to a job that was
  begun, to the other agent of one job, or while background tasks of the role run. A crew made of an ordinary
  session works in the folder of that session (an error names it when it is gone) and resumes the native session of the
  Coordinator's agent, or starts one with the handoff of §11. A new crew session
  in a team's folder belongs to the team like any other.
- **What a crew goes on with by itself** (`src/crew/later.rs`, `runner/later.rs`, saved in `crews.runtime_json`). It comes only when nothing else is to be
  started, in the crew's present mode: first the roles that are to make room, then what is due, then the goal. A question of the Coordinator or a card stops the last two, because the answer has to be the user's own.
  - **Goal** (`/goal TEXT`): after an answer the Coordinator gets the next turn without a message, until it calls `crew_goal` with `met` and what shows it. Three rounds of jobs
    ask nothing then. After 10 such rounds or 500,000 tokens of all roles (without those of a cache) a card asks whether to go on; a yes or the next
    message of the user counts from the start. It waits for the user after `crew_goal` with `blocked`, after a turn that failed and after two rounds without any
    action; their next message lets it go on. The same holds when they give up waiting for the Coordinator's quota. What a turn says about the goal counts only if that turn was given it. Tasks the Coordinator left running hold the next round for up to 10 minutes. `/goal stop` and Stop end it.
  - **Timers** (`/loop 30m TEXT`, `/schedule 18:00 TEXT`, also `2h`, `tomorrow 9:00`, `daily 9:00`, `2027-01-31 9:00`): a message, a goal, `/compact` or a command of the agent, at most 10. A loop begins at once and
    ends after 7 days: a time after that is not set. What could not come within an hour of its time is not done, and a notice says so; a loop comes once and goes on. An error stands in the conversation. Stop leaves
    timers, ending the crew does not. A paused crew takes no new one, and nothing comes while it is paused. They come from the crew's own process, which stays while there are some, with its agents closed after 30 minutes of rest. After a restart of the computer
    they go on when the crew is opened.
  - `/goal`, `/loop` and `/schedule` without a text open one list (`src/tui/crew_later.rs`) with the goal and the timers; `x` removes one, by its number, so one with the same text stays. The head of the window shows the round and the next time.
- **Roles** can change, be added and be turned off while they do not work; waiting jobs of a role that is turned off go back
  to the Coordinator.
- **A new process for a role** (another agent for one job, a new mode, after a turn that was cut) ends the old one first, and
  what that one still says belongs to its own last turn. While background tasks of the role run, the next turn waits for them,
  and one notice names them: stop them or wait.
- **Slash commands and skills** (`src/crew/commands.rs`, `src/tui/crew_window.rs`). Typing `/` at the start of the
  crew input shows frag's own commands (`/mode`, `/roles`, `/changes`, `/usage`, `/context`, `/compact`, `/goal`, `/loop`, `/schedule`, `/next`, `/btw`, `/plan`, `/review`, `/init`, `/rename`, `/stop`), then those of the
  Coordinator's agent that work in a crew, with its name in front of what they do: skills have their list behind `@`. The list is filtered by prefix, with one-line descriptions (`↑↓` or a click choose, `tab` completes the marked entry, `enter` runs, `esc`
  closes; hint line shows `/ Commands`). `enter` runs an entry only when the user chose it or typed its whole name; else
  the typed text is taken as it stands, and an unknown name is an error that keeps the text. A paste reaches the line
  only in the talk view. `/mode` opens the mode choice (Bypass only after confirmation), `/changes`, `/roles`
  (next point), `/usage`, `/context` and `/next` without a text their lists above the line, `/rename TEXT` gives the session that title, and `/stop` stops. `/rename` alone
  lets the small models of the cards (`Config::small_models`) make a title of 2 to 6 key words from the first turn and the last five
  (`src/crew/title.rs`: 500 characters of each text, without secrets, at most 60 characters of title); if it fails, or the user names the session
  meanwhile, the title stays. Live skills come from the Coordinator's protocol published in `crews.runtime_json` (`coordinator_commands`)
  while its process runs and cleared when it ends; otherwise from a read-only scan of the folders that agent reads (Claude:
  `.claude/skills` of the project and the skill folder of its home; Codex and Agy: also `~/.agents/skills` and
  `.agents/skills` of the project; Agy: also its `config/skills.json`; Copilot: `~/.copilot/skills`, `~/.agents/skills`, and `.github/skills`, `.agents/skills` and `.claude/skills` of the project), run once
  when the `@` list opens off the drawing thread, with no cache file or built-in list. One unreadable or broken `SKILL.md`
  is skipped without hiding the rest. Only `@` loads a skill: `/name` of one is refused (`'/x' is a skill: name it with @x`), like an unknown
  one, and the text stays.
  **Commands for every agent** (`commands::FOR_EVERY_AGENT`): `/plan`, `/review` and `/init` are the agent's own if it takes them now (Claude's
  `/review` is its `/code-review`). Else the typed text goes as an ordinary message, and a note of frag says what it means (`prompts::instead`).
  **Which commands an agent has** its driver tells (`Driver::commands`, `AgentCommand::skill`). What an agent has built in is a command; what comes from a
  folder or a plugin as a skill is a skill.
  - Claude: the user's own commands and those of plugins, and of the built-in ones `CLAUDE_COMMANDS`. The others change its session, settings or
    window, which are frag's here (`/clear`, `/model`, …), or go on after the turn. Its built-in skills (`/code-review`, `/verify`) are commands, because it cannot load
    all of them by itself. Its answer to `initialize` does not say which entries are skills: until the first turn does, those of the folders,
    synced ones and all of plugins count as such, and `/plugin:name` asks for a message first.
  - Codex: its protocol has no commands, only calls. `/review` reviews what is not committed, or what its text says (`review/start`). It takes no mode, so after a
    change of the mode a message has to come first. The reviewer has a turn of its own inside that of the review, which a stop has to name. It asks nobody and
    does what the sandbox of the mode allows, so Ask and Edits refuse it.
  - Copilot: of the commands of its protocol only `COPILOT_COMMANDS`. The others change its session, its permissions or its window.
  - Agy: the commands of its protocol but `goal` (jobs begin when the Coordinator's turn ends, which a goal puts off) and `schedule` (nobody hears a timer between
    two turns). One that has the name and the description of a skill in a folder is that skill. Skills it does not list are added from the folders.

  They are known only while the agent runs. So the first `/` starts it when the crew rests (`Command::Wake`: no message, no turn, no quota), and
  so does giving the Coordinator another agent in `/roles`; the list says meanwhile that they are loading. Nothing starts while the crew works, is paused,
  was stopped or lost its process while a role waited for a permission (its process would go on with the work); there the list says that they show once the agent runs. A start that fails is told once and tried again with
  the next list. A new native session that ends without a message is forgotten: the next start makes another one. A typed `/name` starts the agent too, and the driver then takes or refuses it.
  A command (`RunCommand`) runs only in the Coordinator's session. The user's message stays in the crew log (`Kind::User`) exactly as typed; what its `@` words mean
  stands behind the arguments. A list longer than its place says which rows it shows. A command does not wait: it is refused, with the reason, while a role works (also in a turn it began itself), a job waits, the Coordinator's quota
  is used up, or the Coordinator has to start again and still has background tasks. frag starts the Coordinator if needed
  and asks its agent before it writes anything: a command the agent does not know is refused and leaves the process, its
  tasks, the title, the log and the open items as they were. One that is taken opens a paused or finished crew as a
  message does.
- **Roles of a running crew** (`/roles`, `src/tui/crew_roles.rs`, `set_role` in `src/crew/runner/commands.rs`). A list
  above the line has a row for each role, the Coordinator first: its agent, model, effort, access and whether it runs after changes. `↑↓` choose a role and `←→` one of its values, which is underlined. `enter` opens the
  list of what that value can be in the same place, and goes back after a choice. On the last value it lists the rest: access, run, own subagents, lean and the job, which has the form of the settings (§16.1) as it needs room. On a phone
  the effort goes without `default ()`, a change without the old value, and the columns beside the chosen one are in sight. `x` turns a role off or on again; the Coordinator can change but not be turned off. A change is for this crew only and never touches
  `config.toml`; a crew keeps the roles it was made with, so changes in the settings reach only new crews. `s` asks for a name and saves the
  roles that are on, as the list shows them, with the mode as a new preset (`[crews.<name>]` in `config.toml`); a name in use is refused. A role that
  rests changes at once. One in a turn or with running background tasks changes when that has ended, before its next
  turn; until then the list shows what it becomes, behind an arrow (`next_roles` in `crews.runtime_json`, so it outlives a restart), a
  notice names background tasks it waits for, the last wish counts, and a wish for what the role already is takes the
  change back. A role to be turned off still gets its turn for the background task its job waited for. A change that would break the crew's rules is refused, and its list stays open. Another model goes on in the
  role's native session; another agent starts a new one with a summary, and what the user allowed the role ends. A role
  that is turned off gives its waiting jobs back to the Coordinator, which starts again to learn its roles, and keeps its
  definition in `off_roles`.

`frag crew` leaves a command in the inbox of the crew's process, and starts that first when there is none. `new`, `say` and
`open` then print what happens until the crew rests; Ctrl+C ends only the printing. `answer` and `stop` return when the crew
has done it. When the process ends after it took a command, the outcome is unknown and nothing is repeated.
`tests/live_crew.rs` checks the limits with the real agents, judged by the disk; it is only run by hand and refuses to start
without test homes for Claude, Codex and Agy and all XDG folders.

**Subagents** of a role are told by its agent: Claude names the start (`task_started`, `local_agent`), every message and tool call of one (`agent_id`) and its
end with a status; its tokens are the sum of its messages. Codex names the start and the end (`subAgentActivity`) and the tokens of its thread. Copilot tells the start, the end and the tokens. Agy names only the
role it gave it and its tool calls (`<conversation>:call_…`), so the end of the turn stands for its end, and one that does something later goes on. The driver tells
`SubagentStarted` and `SubagentEnded` (a `subagent` event each, the second with `ended`), and `ToolStart` names the subagent that calls.

#### Solo

Solo is a session in which one agent works alone, like in its own window, and every other agent that is turned on is a **helper** at hand. It is for whoever wants
no division of work, but the queue, `/btw`, `/goal`, cards, notes and work in the background. Nobody chooses a helper before: the user says in a message what they want
("use Claude Design for the page"), and the agent knows which of the others has it.

It runs on the engine of the crew: the same process, runner, tables, modes and window. In the database it is a crew with the name `solo` whose definition
has `"solo": true`, with the role `coordinator` for the agent and one role for each helper, named after its agent (`codex`), so that each has a native session, a model and an effort of its own. `db::is_solo` and `db::solos` tell them apart, never the name.
`CrewDef::validate` lets Solo have only these and at least one helper, all with `write` and `on_request`.

- **Words.** Coordinator, crew and role never appear in Solo: not for the user and not for its agents. Texts take their words from `CrewDef` (`whole`, `lead`,
  `title`, `called`, `speaker`, `item`): each agent goes by its name (`Claude`); only one that helps itself is `Helper`. What was done keeps the name of the agent that did it, also once another
  one took its place (`View::title_in`). Tests render the window and collect every text of a run, and fail on such a word.
- **Tools.** The same calls under other names, from the server `frag-work`: `helper_run`, `helper_continue`, `helper_cancel`, `ask`, `do_later`, `goal` for the agent,
  `job_report`, `ask`, `changes` for a helper (`calls::NAMES`). `helper_run` takes the helper in `agent`.
- **The helpers** have no fixed job. The agent calls one by itself for a second look at large or risky changes, for what it is better at, or when the user asks for it or names something
  the agent does not have and a helper does: a skill, a tool, a connection, a product of its maker. It then passes the wish on in the user's words. For that its instructions list the
  helpers and the skills only they have, read from the skill folders when its process starts (`prompts::theirs`); plugins and connections of another agent frag cannot list, and says so.
  A Claude that frag runs has its skills, plugins and claude.ai connectors, but not artifacts (which Claude Design is now part of): Claude Code turns them off with `-p`. They need the
  session opened in Claude itself.
  A helper may read and write under the same mode and starts with its full setup, after the agent's turn, never beside it. Nothing starts by itself after changes.
- **Definition.** `[solo]` in `config.toml` with `mode`, `agent`, `model`, `effort`, and `[solo.helpers.<agent>]` with `model` and `effort` of one that helps. Without it Claude leads in `auto`.
  The helpers are all other agents that are turned on. An agent that is turned off is replaced by one that is not, without its model and effort; with only one turned on it
  helps itself, and its name means the one that helps. An agent that stands in for one turned off has the values it has as a helper (the only one has the default), and the file keeps those of the other. Each time the process of a
  session starts again, the helpers become the agents that are turned on then; at its first start it keeps those it was made with. A bad table breaks only Solo.
- **The switch of the crews** (`[frag] crew = false`) does not touch Solo: it can be started, goes on and is not stopped by it.
- **From one to the other** (`Command::Become`). A session at rest, without open jobs and background tasks, turns from Solo into a crew and back. All processes end,
  the conversation of the agent the user talks to goes on in its native session unless the agent changes, the others begin anew, and what was allowed until the end is
  gone. Into a crew only while crews are on. Everything the agents have said until then is written first. What they still were to hear of the other kind is dropped or
  loses its names, and an agent that begins anew gets of the time before only what the user wrote and what it answered.
  A line `Now Solo` or `Now crew default` stands in the conversation where it turned, with who works since then (`view::Turned`, read from the notice `From here on …`). What was done before
  keeps the names it had then (`View::solo_in`). The list shows `W→S` (`db::turned`), `frag ls` says `[solo, was a crew]` or `[crew: default, was solo]`, its `--json` has `was_crew` and `was_solo`.
- **The head** of the window says who works: `title · solo · Claude opus-5.6 high · auto`, with the model and the effort from the live list of the agent, and without them where there is no room or the list is not known.
- **Changing the agents.** `/agent` lists all like `/roles`, with whether each leads or helps, its model and its effort. `enter` on `helper` makes that agent lead: it changes places with the
  one that did, with one `Command::SetRole`, and both change or none: they wait until neither works, and if the session is held elsewhere both stay. A job that still
  waited for the one that leads now goes back to it, and it does it or answers the user. `/model` and `/effort` change the agent, with the name of an agent that one (`/model claude opus`); without a word they open the live list of the agent, with one they apply it. A word typed before the list is there waits for it; with no list to be had it is
  taken as typed. A model in use that the list does not have stands first in it. An effort the new model does not have falls back to the default. All of it counts from the next turn.
- **Commands.** Those of the crew without `/roles`, which is unknown here also when the agent has one of that name; `/compact` takes an agent or `all`.
- **Two agents in one turn.** When another agent takes over within a message, the work, the notes, How it went and the tokens name each for its own part.

### 16.6 Background processes

Every running item is one host process of its own (`src/host/`), detached from the terminal with
`setsid`, so it goes on when frag closes, and a crash or an upgrade touches one item. The TUI and
`frag open` start agents this way (§14).

- A host has the files `<id>.json` (state), `<id>.sock` and `<id>.log` in one private directory of
  the data folder (§7): it belongs to its database, and a logout that takes the runtime folder does
  not touch it. A socket path too long for the system puts the socket alone into the runtime folder,
  and the state file names it. The state file counts only while the process with its pid and start time lives. Listing the
  hosts removes the files of dead ones; a log with something in it stays, because it says why the
  host died. A state file frag cannot read belongs to another version and is left alone. The start of
  a host and of the window also remove what crashes left: request bodies of dead processes, other files
  without a host after a day, logs after 30 days.
- A state file that cannot be written is logged once and tried again every second; it ends neither an
  agent nor a crew.
- A host holds `<id>.lock` while it runs; binding and cleaning up happen under it, so the socket of
  a dead host is taken over. A record is acted on only while the process with its pid and start time
  is the one that wrote it and answers on the socket.
- frag starts a host and waits at most 5 s (a crew: 30 s) for its state file. The host writes it as
  `starting` before anything slow (a running upgrade, the team pull, the agent's program); then frag waits
  up to 60 s in all for the next state. A start that fails reports the log.
- Frames on the socket are `u8 kind, u32 little-endian length, payload` with at most 1 MiB. The
  client sends Attach, Colors, Input, Resize, Detach, Repaint, ExitSeen and Stop; the host sends Screen,
  Output, State, Exit and Replaced. A second client that attaches replaces the first. A broken or
  oversized frame closes only that client. A client that does not read misses output and then gets
  the whole screen again, so it never holds up the program; a client whose terminal is blocked keeps
  reading the keys and asks for that screen itself (Repaint).
- A host serves at most 16 connections. It drops one that does not attach, or does not take what is
  queued for it, for 5 s. A failing `accept` is tried again, it never ends the program.
- A host accepts only peers with its own uid, checked before the first byte is read.
- Every host holds `<data>/upgrade.lock` shared and records the database version it runs on. A
  schema change needs that lock exclusively (`host::upgrade_lock`): while hosts run it fails with
  their titles. A host that starts during an upgrade waits and gets the new version.
- Stop asks the host over the socket. One that does not end within 10 s (a crew: 40 s, it may be starting an agent) gets
  `SIGTERM`, which every host treats as the same stop.

`frag host … agent -- <command>` (hidden; `host::spawn` starts it) is the host of an agent:

- It runs the command in a PTY and mirrors its screen in a virtual terminal (`vt100`), together with
  the kitty keyboard flags, modifyOtherKeys and focus reporting. Screen and output advance by whole characters and
  escape sequences only; a sequence longer than 32 KiB is left out.
- The window and `frag open` ask their terminal once for the foreground, background and cursor color
  (OSC 10, 11, 12, ended by the device query, at most 100 ms). The host gets them with its start, so
  the first query of an agent is answered with them; a terminal that attaches updates the ones it
  knows. A color nobody told is white text, black background, white cursor. `frag open` asks only
  right before it starts or attaches a host (not to focus a herdr tab) and stays in raw mode until the
  attach: keys typed meanwhile go to the agent, an answer that is still on its way (up to 2 s) is
  taken out of its input. When a start in herdr falls back to a host, the colors come with the attach.
- Terminal queries it knows (device attributes, status, cursor position, size, kitty flags, default
  colors) the host always answers itself and does not pass on, so there is exactly one answer,
  attached or not. Other queries reach the attached terminal.
- A stop sends `SIGTERM` and `SIGHUP` to every process group of the program's terminal session, and
  `SIGKILL` after 3 s to what is left, also when the program itself has already gone. When the
  program ends by itself, what it started is left running.
- `host::attach` gives the user's terminal to the program: the size of that terminal, the whole
  screen painted again (raw mode and the alternate screen for that time), then its output without switches of the alternate screen, which is frag's.
  It ends with the detach key (default `ctrl+]`, recognized as control byte, in the kitty protocol
  and as modifyOtherKeys, never inside a paste), with the end of the program or when another window
  attaches; then the terminal modes of the program are taken back, modifyOtherKeys too (Claude sets it; frag's
  own window cannot read such keys and switches it off at its start as well).
- What a program writes after it left its own full screen is not shown: agents say there how to resume the session, which
  frag does itself. If the program opens a full screen again, or still runs after 3 s, the whole screen is painted again.
- State from the output alone: `works`, `idle` after 5 quiet seconds, `needs you` after a terminal
  bell while nobody is attached, until somebody attaches. Output in the first 1.5 s after a detach is
  a repaint, not work; the time of the work before it is kept.
- A program that says itself what it does (`OSC 7501`, which Claude Code, Codex and Agy know) is taken at its word instead. The host answers
  its question whether the terminal takes such reports, passes them to the terminal that is attached, repeats the last one for
  one that attaches later, and takes them back at the detach.
- The program gets no `HERDR_*` variable and no `HC_TERMINAL_ID`: its terminal is no pane, also when frag runs in herdr or herdr-app.
- When the program ends, the client gets its exit code and the last screen text (at most 4 KiB),
  which `frag open` prints and the list shows the last line of when the code is not 0. The host keeps
  both until a client has taken them, at most 5 s. Then the state is `done` while the session of an
  agent is indexed, and the files of the host go.

`frag host … crew <session>` is the host of a crew (`src/host/crew.rs`):

- It runs the crew's runner (§16.5). The lock of the session lets only one do so. It steps every 50 ms while an agent works;
  else it looks every 250 ms at SQLite's `data_version` and steps when somebody wrote, and at the latest after 1 s.
- Windows and `frag crew` write to the inbox in the database. Who sends a command starts the host first when there is none; a
  command its host did not take any more is taken back and given to the next one.
- After 30 minutes in which the crew rested, without a background task of an agent, the host ends. The next message starts it.
- A stop ends the agents. A crew that worked is paused and its job can go on later; one that rests or asks stays as it is.
- When the crew needs the user, has answered or failed, or was paused because an agent gave no sign of life, it runs `notify-send`
  once (`src/crew/notify.rs`), but not while a window shows the crew: such a window holds a shared lock on `<session>.shown`.
- An error that ends the host is written to the crew's log.

**Change recorder** (`src/crew/record/`):
- `paths.rs` finds the files a command may touch: up to 200 paths it names, or that a script it runs names
  (first 64 KiB, one level). It follows quotes, `~`, variables set in the same line, `cd`, `*` and `?`, and a copy
  into a folder. Symlinks are resolved; `/proc`, `/sys`, `/dev` and `/usr/lib` are left out.
- `store_allowed` is the one filter before any content is stored or shown. It refuses logins, keys, shell histories, the
  agents' homes and frag's own folders by name, also behind a symlink, and content the privacy filter flags. The
  agents' homes are the active ones when the crew is opened, and all `~/.claude-*` and `~/.codex-*`. What a link with a
  secret name leads to is secret too, also of an ignored link, and in older diffs. A folder that a link replaced counts as deleted. Contents that only the user's git holds are checked whole, up to 5 MB, before a
  job's changes are listed.
- `fs_safe::read_regular` is the only way to open a file of the project: no links, pipes or devices, and a size limit.
- `Recorder` (`mod.rs`) follows a job: `begin`, and `end` with the changed files and moved refs, a branch that only went on with the number of its new commits.
- **Only the project's git** (`project.rs`) is followed, as in the agents themselves: the files that differ from HEAD, before and after, read
  with plumbing that never writes to `.git`. New contents go to `<data>/snapshots/<session>/project.git`, which reads the repository's
  objects as an alternate. If HEAD moved, the list holds what differs from the new HEAD and what commits made during
  the job in this worktree changed (on a new branch or a detached HEAD compared with the commit they started from);
  branch, tag and HEAD moves are listed as refs. A submodule shows its commit, not the files inside it. Ignored files are not listed.
  Nothing is brought back by frag: that is git's job.
- **Outside git nothing is recorded**: no copy, no diff, no undo. That holds for files beside the project, for a crew opened in a
  folder without git, and for a repository that holds the whole home. `/changes` of such a crew says so. The names of the files that edit
  tools wrote there (`Facts::outside`, also files of the project that git ignores; without folders for temporary files and what agents keep in their homes besides their settings) stay with the job: they count as a change,
  so that the checking roles run, and those roles and the Coordinator get them as a list to read. What a tester writes there starts no check.
  What a command writes outside git nobody lists.
- **Store**: a file lock is held from a new object until a ref leads to it, and by the prune. When a crew opens, folders of sessions
  without a job for 30 days are deleted; snapshots older than 30 days go when the next job begins.
- What earlier versions recorded outside git (`snapshots/places.git`, `seen.json`) is not read any more. Their crews still open; `/changes` shows
  the part in git.

- **Permission policy (`src/crew/policy.rs`, `src/crew/def.rs`)**: one classifier and decision table
  for all agents (`Mode`: `ask`, `edits`, `auto`, `plan`, `bypass`; `Access`: `read`, `tests`,
  `write`; `Class`, from harmless to strict: `Read`, `OwnTool`, `Delegate`, `EditInside`,
  `CommandInside`, `Look`, `ReadOutside`, `Local`, `Unclear`, `Outside`, `Protected`, `Sensitive`). Callers use `decide_request`. Its only I/O is
  following links, listing folders and reading scripts and the settings of git.
  - **In `auto` the agent decides** (`policy::in_auto`), for roles that write or test. frag allows the crew's and its own tools, refuses subagents where a role has none, and refuses an edit tool of
    a `tests` role on a file of the project that is no test. All else is `Verdict::Agent`: for Claude its own check, for Codex and Agy a card, as they ask only what their own check wants from a person.
    Such a card is a yes for once. frag keeps no list of dangers and no judge: what the agent lets through, also reading a login, runs.
  - **Never as root** (`policy::starts_root`): a command that starts `sudo`, `pkexec`, `doas`, `su` or `run0` is refused at once, for every agent and role, in every mode but `bypass`, and is never a card. It is found
    behind wrappers, in pipes, in `sh -c` and in here-documents that a shell runs; a word in a text is none. The prompt of every role says it too: write the exact command into the result, the user runs it.
    Copilot's own rule knows only the first word of a command, so on Linux its roles run with `no_new_privs` as well: there none of these programs works, in no mode and no spelling.
    Known limit: frag sees only what it is asked, so not a script file, `ssh host sudo …`, or what Codex and Agy run in their sandbox, where it fails.
  - **A role for tests** hears that it may edit only tests. When its job ends and the changes hold other files, the Coordinator and the user are told which.
  - **A role that only reads** may in `auto` also run what only shows something (`policy::only_shows`, `policy/shows.rs`): a list of programs and options that change nothing, files that are no login, wherever they
    lie. Options are read as the program reads them (`-if` of `gh api` holds `-f`), an operand that a reader writes to
    (`uniq a b`) is a write, and so do a value that the shell would run again (`$((x))`, `${x@P}`) and a repository that is not the project's own and starts programs. So may a search on the web and a request that only names a public page (`outside::only_asks`,
    `plain_get` for `curl`): `https`, a public name of a host, no port, login, query or data, no variable in the line, no file written, and no word in it that is long and
    mixed enough to be a key. Known limit: `curl -L` goes where the page sends it. A word that only the shell knows (`$(…)`, in any part of a word that can begin with `-`) can be an option, so a
    program with options that write is not among them with one. All else is refused with a reason; only a login that is named is a card.
  - **A login that is named is a card in `ask` and `edits`, and for a role that only reads in every mode but `bypass`** (`policy::reads_login`), also in the project, in the history of git (`git show :.env`) and through a link or a
    pattern, each time and without a lasting yes: `.env` and its kinds, private keys, `credentials.json`, `secrets.*`, `.npmrc`, `.netrc`, `/proc/*/environ` and the like. Not for
    `.pub`, `.example`, `.sample`, `.template`, `.dist` and `.schema`, for names that only sound so in the project (`tokens.json`, `locales/en/password.json`), and for output
    that shows no contents (`wc`, `diff -q`, `grep -c`, `-l`). A search through the project asks only when it reads hidden or ignored files, looks for such words or shows nearly
    every line, and a login really lies there; `rg` and a search for ordinary words stay free. Known limit: `grep -rn DATABASE .` can show a line of `.env`.
    A file with names (`wc --files0-from`, `file -f`, `xargs -a`) is a file that is read, and `systemctl show -p Environment` shows logins.
  - **Only what frag knows only shows** (`policy/known.rs`): each program that only reads has a list of its options; a line with another option, or with a file name from a `$(…)` that
    does more than list names, is not among them. Neither is git in a folder that is a bare repository, as its config may start programs.
  - **In the other modes** `Unclear`, `Outside`, `Protected` and `Sensitive` are cards. A role that only reads may look around in `bypass` as in `auto`:
    a `Look` or `ReadOutside` that is a file read, or a line of only the programs in `only_looks` (`ls`, `cat`, `grep`, `ps`, …),
    which no file of a project can turn into something else.
  - **Syntax checks** (`node --check`, `bash -n`) of project files are project commands, also for a role that only runs tests.
  - **Notes of agents**: Markdown files in `~/.codex/memories` and `~/.agents/memory`, and the folders of the latter, count as an ordinary read,
    because agents are told to search them before they work; also as one command of a longer line (`cat`, `head`, `tail`, `wc`, `ls`, piped only into a filter). Writing Markdown files in `~/.agents/memory` is ordinary work outside the project, as agents are told to keep notes there; deleting them or moving them away, making links there, the notes of Codex, links out of there and all else in those homes stay closed.
    The long outputs Claude stores for the sessions of the project (`~/.claude/projects/<project>/<session>/tool-results/*.txt|json`) are an ordinary read too.
  - **Reading outside**: a search counts with all it can find (at most 20,000 entries are looked at); one that could reach a login file is
    a card. Git shows another repository, also one inside the project, without a question only if its settings, hooks and inner repositories start nothing.
  - **Local work** (`Local`, `src/crew/policy/local.rs`): a new branch from where the project stands, `chmod +x` of project files, a look beside project work. A card in `ask` and `edits`. Messages of
    `git commit|tag|merge` are no commands, if the whole line is plain git work that cannot run them.
  - **Budget**: a request has one budget of steps, bytes and folder entries. Once it is spent, or nested too deep, it is `Protected`. Variables put in their place count
    before they take memory.
  - **Paths** are compared after links are followed and `.`/`..` applied. Edits of `.git`, `.claude`, `.codex`,
    `.gemini`, `.agents` and `.mcp.json` inside the project are `Protected`: a card for each, without a lasting grant for
    the folder or for a command that names such a file. The rule holds where a stored grant is used as well. Reading them stays free.
  - **A yes for the crew** (`Grant`) is made when the card opens, for the real folder, which the card names when the path leads elsewhere; when it is another at the
    answer, that yes is refused. It counts, and the card closes, once the agent has the answer: for Claude that is its `can_use_tool` after the hook.
  - **More rights for Codex** (`item/permissions/requestApproval`): the card names the network and every folder, and that they hold for the rest of the turn. A request
    with something frag cannot name is refused without a card.
  - **Closed places** (`fs_safe::closed_places`) count as outside whatever the project is, for reads, edits and
    commands: the private places and `~/.agents`, and files that start programs by themselves (`.bashrc`,
    `.bash_profile`, `.profile`, `.zshrc`, `.zshenv`, `~/.config/fish`, `~/.config/autostart`, `~/.config/systemd`,
    `~/.local/bin`), these unless the project lies inside one, and where only a link outside the project leads into it (a
    crew in the folder of the dotfiles) the file there is an ordinary one. A folder that contains one is touched with it:
    `rm -r ~/.config`, a recursive read of `~`. Other files below `~/.config` are ordinary edits in a crew opened in home.
  - **The user's skills** are the one exception: a file read or search (not a command, not an edit) counts as `Read`,
    for every agent, mode and role, when its real place lies in a skill of `~/.agents/skills` or `~/.gemini/config/skills`: a folder right in it with a
    `SKILL.md`, or the place such a link leads to. That place may be a folder of `skills` in `~/.claude`, `~/.codex` or
    `~/.gemini`, but no other closed place and none that holds one, such as home. Not covered: a link that leads out of
    the skill, private names in it (`.env`, `.git`, …), and a folder that holds such a name.
  - **Commands** are allowed only if the whole text is in a small plain grammar and every program,
    option and operand is in a table; frag does not imitate a shell. The grammar: words of plain
    characters, `'…'`, `"…"` without expansion, `*` and `?`, unquoted `#` comments at a word boundary
    up to newline, trailing `;`, a here-document of `cat` (the end word quoted, or a text without `$`, backticks and
    backslashes; up to 256 KiB; the text is content, not commands, but a word of publishing, deleting or starting an agent
    in it makes a line `Sensitive` that also runs the project's code), joined by `&&`, `||`, `;`, `|` and newlines;
    `2>&1`, output to `/dev/null`, `< file`, `<( one reading command )`; `> file` and `>> file` count as
    an edit of that file. One outer `bash|sh|zsh -c|-lc` is taken off, `cd <folder> &&` counts only at
    the start (parts after `;`, newline, `||`, or `&` are judged in both folders and take the strictest
    class), a few harmless assignments (`LC_ALL=C`, `RUST_BACKTRACE=1`, …) or `env` with only
    `LANG`/`LC_*` assignments (empty, `C`, `POSIX` or a UTF-8 locale) may stand before a judged
    program. Globs are expanded on the file system, without regard to case and at most 1,000 results,
    and every result is checked. What only an option of bash or zsh makes special is not plain when
    unquoted: `#` inside a word, `**`, `~` beside a glob, `=` after `=` or `:`,
    `''` inside single quotes. An unquoted `^` is plain only in a git revision (`HEAD^`, `main^2`,
    `^dev`) before `--`, and the names it could match are checked as well.
  - **Table**: reading programs are `Read` (`git status|log|diff|show|stash list|stash show|…`, `ls`,
    `cat`, `grep`, `rg`, `find`, `command -v NAME`, bounded `sed` scripts with `p`/`q`/`d`/`=`/`s` and
    read-only flags, `jq` with field selectors, …), commands that run the project's code or change the
    git index `CommandInside` (`cargo`, `npm|pnpm|yarn`, `go`, `make`, `just`, `pytest`, `ruff check`,
    `git add`, `git restore --staged`, and a script or program that is a file of the project, started by its path or by
    `python`, `bash`, `sh`, `zsh`, `node`, `ruby` or `perl`), and `cargo fmt`, `--fix`, `mkdir`, `touch`, `cp`, `mv`, `rm`
    with fixed paths inside `EditInside`. An option or operand the table does not name makes the command
    `Unclear`. An operand outside the project makes it `Outside`. Only a `sed`/`jq` script that its
    small grammar accepts is kept out of the word scan. A command with a rejected script is
    scanned whole and is at least `Outside`.
    A **script** is read first (up to 32 KiB, more is `Unclear`; a built program is not): publishing, deleting or
    starting an agent in its text makes it `Sensitive` (but not the names of methods and fields and the delete words in a test file of the project, `without_names`; a git worktree of the project counts as the project here), and so do such words behind it; a path outside makes it
    `Outside`, also behind a link. One that an earlier command of the line may write is `Unclear`. In a crew of the home folder, where nearly every file is in the "project", a script stays `Unclear`.
    `$?` may stand in a word that `echo` prints.
  - **Everything else** is at best `Unclear`. A deliberately crude word scan, blind to quoting, can only
    make it stricter: `Outside` for network programs, package installs, git commands that write and
    paths outside; `Sensitive` for publishing, `rm` and its relatives, `sudo`, `chmod` and
    `git push|reset|clean|checkout|restore|stash` (stash hides the user's unfinished work).
    `Sensitive` too: starting `claude`, `codex`, `agy` or `copilot`, and `frag` with any command but those of `policy::FRAG_READS`,
    also behind a path, a wrapper or a shell. As a second barrier `frag` itself, when `FRAG_CREW` is set, runs only
    those, `mcp` and `index`: a role cannot answer a card or change a mode for the user.
    Limits: a program copied to another name, a name held in a variable, text piped into a shell and the project's own
    code are not seen, and neither is committed private content in the output of `git diff` or `git log -p`.
  - **Tools** are known by exact server and name: the reading tools of `frag` and the `crew_*` tools of
    `frag-crew`, or their Solo names of `frag-work`, are `OwnTool`. `memory_write` and every unknown name are `Protected`; a foreign tool
    whose name says that it only reads (`get_…`, `search_…`) is `Outside`.
    Claude's `Agent` is `Delegate` only with the fields `description`, `prompt`, `subagent_type`, `model`, `effort` and
    `run_in_background`; another one, such as `isolation`, makes it an unknown request. Its `TaskStop` is `OwnTool`: it stops only what this agent has started. `Glob` reads where its pattern begins.
  - Unknown requests are never allowed by themselves; in `auto` they are refused. Loading a skill is a card that names the
    skill, and in `auto` Claude's own check decides about it, if the skill
    is the user's own or of a plugin, the project has none of that name, and it runs no command while it loads.
    `Access::Read` refuses everything except `Read`, `OwnTool` and `Delegate` in every mode, `bypass`
    included. `Access::Tests` limits edits to test files (`tests/`, `test/`, `__tests__/`, `spec/`,
    `*_test.*`, `*.test.*`, `*.spec.*`, `test_*.*`, `*_tests.rs`); other edits, and every edit made by a
    command, become a card. In `auto` a direct edit of another file of the project is refused with that reason, and commands may write, which shows in the changes. Project commands stay allowed for it, because tests run the project's code
    anyway; the change recorder reports what a role changed in the project.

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
  secrets). Remote workspace tokens (`workspaces.local.toml`) and sync state
  are stored with mode `0600`, and remote URLs require `https://` outside loopback unless
  `--allow-insecure-http` is explicitly configured.
- `frag reset` (`src/reset.rs`) starts from zero: it sets the database aside and deletes what earlier versions left.
  - **The list** is fixed: in the config folder `memory`, `skills`, `AGENTS.md`, `overlays`, `agents`, `roles`, `claude`,
    `codex`, `agy`, `mcp.toml` and `mcp.local.toml`; in the data folder `env`, `env-ws`, `generated`,
    `snapshots/<id>.git` for each session id of the database (crews of earlier versions; the present ones use other
    names), `workspaces-state.json` and `workspaces/<ws>` for each team it names. All teams go, because the state counts what
    the database already has; each has to be joined again. Everything else is shown as `left alone`, `config.toml` too, with
    the names of its obsolete tables.
  - `--plan` prints the paths with their sizes, what is left alone, how many sessions of each agent only the
    old agent homes have, with their folder in the backup, and what is in the way now. It changes nothing and needs no backup.
  - `--backup DIR` is required for the reset: `DIR/config` and `DIR/data` are copies of the two folders. Each file on the list
    must be there byte for byte, each link with the same target and each folder as a folder, never through a link and never as
    the original itself (device and inode). Sockets and pipes hold nothing: they are named and need no copy.
  - It refuses without a terminal, with a `HOME` that is not absolute, when it could not look through the agents' homes for links into frag's folders within 60 s, while a host runs or starts, and while a process of the
    user has a file or folder of the list or the database open, works or runs in there, or has `CLAUDE_CONFIG_DIR`, `CODEX_HOME` or
    `HOME` there; it names the program (Linux: `/proc`, macOS: `lsof` and `ps`). A process of the user that the system lets nobody look
    into is named, and refused when it is frag or an agent; one of another user is named when it is called so, else only counted. It also refuses when a listed path, or a folder on the way to it, is a
    link or on another file system, and when it is, holds or lies in an agent's home, `~/.agents`, the backup or the target
    of a link at any depth in one of these (a skill of an agent may be a link into the old shared layer), however that is spelled. A folder
    of an agent's home that cannot be listed refuses the reset.
  - It asks for the word `reset`; there is no `--yes`, and what was typed before the question does not count. Then it takes the
    lock that keeps hosts from starting, repeats every check, and compares with the list that was shown.
  - **The database goes first**, with its WAL, as the files are, to `frag.db.v<version>.<epoch>`; SQLite reads only a private copy of it.
    The processes are checked right before the renames and right after them, by what the files are and by both names. Who opened
    it in between stops the reset before anything else moves, and is named. The files go back then; when their old names are
    taken again, they stay under the new ones. A new frag cannot make a database meanwhile: the reset holds the lock for that.
  - **Rename first, then delete**: everything on the list moves into a private folder `reset-<epoch>` in the config or data folder
    it was in. Then the processes are checked again, the backup is written to the disk, and what lies in `reset-<epoch>` is
    compared with the backup once more. Only what is equal is deleted, each file by itself and only if it is still the one that was
    compared. What changed, came later or cannot be compared stays there and is named at the end.
  - A stopped reset leaves such a folder; the next run goes on with it. It looks for a copy at the old place in the backup and
    at the place in `reset-<epoch>`, so a new backup works too.
- `frag rm` moves the frag session to trash (frag records only by default).
- Native deletion (`frag rm --native`, or the option in the TUI delete dialog) happens only after
  an explicit interactive confirmation that lists every native file (D5). There is no `--yes`
  flag and the MCP server exposes no delete tools, so an agent cannot delete sessions on its own.
  Native files move to `~/.local/share/frag/trash/<id>/` and can be restored until purge. Only
  regular (non-symlink) files whose canonical path stays inside a transcript folder of the active
  Claude (`projects/`) or Codex (`sessions/`, `archived_sessions/`) home may move (such a folder may
  itself be a link, as Omarchy makes them for added accounts), and only the files the user confirmed move: if the session's files changed
  while the prompt was open (inode, size or time of one is another), nothing moves and the user has to confirm the new list.
  Paths stand there escaped, and `yes` counts only once the end of the list was in sight (`↑↓`, `PgUp`/`PgDn`, wheel).
  When a move crosses filesystems or exclusive rename is unavailable, trash and restore copy
  to a free name, sync the copy and compare the source again before removing it. When the source changed or cannot go, both stay and the
  manifest keeps the entry.
- Restoring preserves any occupied directory entry (e.g. sync brought back an older copy):
  that file and its manifest entry stay in the trash, frag reports it, and the trash directory
  goes only once nothing is left in it. A file enters the manifest before it moves. A manifest that cannot be read
  stops the restore, and a file it does not name stays in the trash and is reported. A file goes back only from the session's own trash folder and
  only into a transcript folder of an account that is known now.
- A native session id must be a hyphenated UUID (as in the agents' file names). Ingest skips
  other transcripts.
- `frag show` escapes control characters (newline and tab stay), so a
  transcript cannot drive the terminal.
- Codex native deletion leaves the thread's index row in `state_5.sqlite`, because frag never
  edits Codex databases. Codex then reports "no rollout found" for that thread (S8); the
  confirmation dialog says so.
- Trash is purged after `trash.purge_after_days` (default 30). **Purging is irreversible.** Purge and reopen hold the start locks of the session, and
  purge looks at its state and age again in its transaction.
- **frag's own settings** (`config.toml`, tokens, `workspaces-state.json`): only a missing file counts as empty. One that cannot be read or parsed stops the
  change and is named. Every change of `config.toml` goes through one writer (`edit_config`): `config.lock` in the data folder, a backup beside it, a new file
  renamed over it; its link and mode stay.
- Every destructive TUI action requires an explicit confirmation.

## 19. Tech stack

`Cargo.lock` records the dependency versions tested for offline builds across the workspace.

Rust (edition 2024), ratatui + crossterm, vt100 (screens of hosted agents), clap, rusqlite
(bundled, with FTS5), notify, serde / serde_json, toml, uuid (v4 for Claude ids, v7 for Codex ids),
toml_edit (keeps the comments of `config.toml`), anyhow. MCP over stdio is frag's own small server. One
binary, installed with `cargo install --path .` first and a PKGBUILD later.

```toml
# ~/.config/frag/config.toml
# [frag]
# agents = ["claude", "codex", "agy", "copilot"]   # without this key: every one whose program is installed; one that is not here never runs
# crew = true                           # false: no crews
# [btw]                                 # without it: the Coordinator's agent
# agent = "claude"
# model = "haiku"
# effort = "low"

[agents.claude]
default_model = "opus"
default_effort = "high"
chars_per_token = 2.3

# Every agent: model and effort default to its most recently active segment (a pick in
# frag or a native /model change). default_model / default_effort pin them instead.
[agents.codex]
default_effort = "low"
chars_per_token = 3.5

[trash]
purge_after_days = 30

[memory]
auto_capture = true
llm_extract = "auto"          # auto | manual | off: only auto lets the memory pass of a crew run
# Without these keys: the small models of the first two agents that are turned on.
llm_command = ["claude", "-p", "--model", "haiku"]
llm_fallback_command = ["codex", "exec", "--ephemeral", "--skip-git-repo-check", "-c", "model_reasoning_effort=\"low\""]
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
