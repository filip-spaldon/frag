# Changelog

Notable changes per release. The design and current behavior are in [SPEC.md](SPEC.md).

## Unreleased

### Fixed
- Crew: an agent can no longer answer its own cards or start another agent through a command. `frag` commands that act for
  you, and `claude`, `codex` and `agy`, always ask, and `frag` refuses them inside a role.
- Crew in your home folder: private folders, `~/.agents`, shell start files, autostart, systemd units and `~/.local/bin` count
  as outside the project. Changes to `.claude`, `.codex`, `.gemini`, `.agents` and `.mcp.json` in a project ask every time.
- Agents' searches in a team's folder: your words stay on this machine while there was private or personal work today,
  or when they hold a secret (a team that redacts gets them without it), and in a folder of no team only a team that is
  named is asked.
- `history_search` in a team's folder leaves out private sessions and says how many.
- `frag mcp` reads new turns before it searches, also when no other frag runs, and a team's server that does not answer holds
  a call for at most 5 seconds. The answer then says how old its data is.
- Restoring from the trash never deletes a transcript that frag does not know, and a damaged list of files is an error.
- A session purged from the trash comes back only with `frag import`.
- Session titles and your own Codex instructions no longer stand in the process list. With `developer_instructions` in
  Codex's config, a handoff to Codex needs a first message.
- A handoff and "what changed since" contain every turn that is complete when you confirm the open dialog, and again when
  the agent asks for it, no longer only what the last index run had seen.
- A session made private leaves the team's list and the offline search, for you at once and for teammates with their next sync.
- A crew whose process is gone, for example after a reboot, says `stopped` instead of `needs you` for a permission nobody waits
  for; opening it goes on.
- Crew: what you allowed "until the crew ends" holds across a pause and the end of the crew's process. It ends with the
  crew, with another agent or access of the role, and with a stricter mode.
- Crew `/` list: Antigravity's skills stay listed and work after it starts, and Claude's list shows only skills Claude reads.
- Crew roles read the skills in `~/.agents/skills` without a question, also in plan mode and with read-only access.
- The quota warning of a crew offers only agents that are turned on, and `wait` only when the time of the reset is known.
- In a team workspace, the right row is selected when you come back from an agent or a new agent gets its session.
- Team sharing checks the chosen server and account again when queuing. Holds and automatic notes stay local after a destination change.
- Sync verifies receipt identities, retries token rejection automatically, and tracks withdrawals per server copy.
- Share confirmations name workspace moves. Converted crews keep their original dialog when the native transcript changes.
- Crew job details separate new, cached and output tokens. Late Codex subagent usage stays with its original job.
- Crew undo rows identify the exact change restored. Recovered commands with an unknown outcome keep that status.
- Crew window: a click or key answers only the question it was meant for; a reason for a question that is gone is no
  message until you say so (`tab`); texts that were not sent wait and come back into the line, also after the window closed.
- In the crew window's `/` list, enter no longer runs the first match for a part of a name (`/s` stopped the crew): choose
  an entry with the arrows or a click, or type its whole name. A paste into another view no longer lands in the line, and
  a `SKILL.md` that is a pipe no longer blocks the list.
- A shared crew sends only finished turns, and of open work only programs, exit codes and counts, never a role's words.
  A crew made from a shared session keeps the earlier dialog on the server.
- `p` on the Crew row (or `frag crew new --session S --private`) goes on with a shared session in private and withdraws it,
  also when it was shared with another account or server.
- `frag server init` writes `deploy/backup.sh` and `deploy/restore.sh`, and its README uses them.
- Team sharing knows a server by an id the server gives itself, no longer by its address. When another server answers
  at the address, frag sends nothing and says so. Update `frag-server` first, then join each workspace again.
- After joining a team again with another account or at another server, nothing is shared there by itself: earlier
  sessions say `not shared here` until you share them again. Making a session private withdraws it everywhere it was
  shared, and sharing it as another account no longer cancels that. What only an earlier account can remove is named in
  `frag workspace ls`, `frag workspace rm` and on the session.
- A running `frag mcp` uses a workspace that was joined again at once, and never sends the new token to the old address.
- The title and summary of a shared crew come only from finished messages, and the dialog from before the crew stays on
  the server also when its agent writes no times.
- Crew window: a reason made a message with `tab` is always text, also when it begins with `/` (`/stop` stopped the crew).
- When a crew cannot be made, the dialog comes back with the first message and the reason.
- An agent that starts late in a herdr tab no longer takes the focus from an open dialog, search or crew.
- `skill_read` keeps its size limit also when frag's data folder has a very long path.
- A team server that refuses or answers nonsense no longer costs an agent its local brief; a brief that fits is never
  cut, and cut briefs and skills say so.
- A sync waits a moment for another one, and a busy workspace does not hold back the others. An agent that becomes ready
  no longer takes the screen from an open dialog.
- Crew: an answer to a question counts only when the agent has it. A request that was stopped or taken back no longer reads as
  allowed, leaves no permission for the crew and does not hide an earlier refusal; after a crash its outcome is "unknown".
- Crew: a job whose turn broke with an error is partial also when the role had reported "done", a failed command that two jobs
  could have run is listed for both, and a new agent session no longer loses the crew's history when its first message fails.
- Crew background tasks: a failed command is always listed, results that come late are kept, and what Claude says about a
  finished task no longer reads as the answer to your message. Commands that end in their own turn make no notice. A pause
  leaves tasks running and names them; when the crew's process ends it stops them, and names those it could not stop.
- Crew: failures and tasks that may still run are listed also for a stopped, paused or running job, and can be dismissed there;
  what fails later is listed again. A background task left behind when its agent ends always shows in the task list.
- Crew: stopping a task that has just ended is no error, a command that Claude's own check still blocks no longer counts as
  allowed, and what Claude says about a finished task is not your answer when your own message then fails.
- Crew: a message, command or job sent while Claude begins to work by itself no longer ends Claude and its tasks or loses your
  text: a message or job waits its turn, a command says that the Coordinator is working.
- Crew quotas: a used up quota counts only for the agent that hit it, and its card names that agent. The agent or wait you
  chose for one job ends with that job or when its role changes, and that agent takes no other job. When a background task
  keeps a role from changing its agent, a notice names the task.
- `frag crew stop` fails with the reason when a task does not stop, or when `--leave-tasks` is not possible (Antigravity).
- Crew slash commands: one the agent does not know is refused without ending the agent or its tasks, and a command that
  cannot run now says why.
- Team withdrawals stay pending until frag-server confirms them for the server and actor that
  uploaded the session. Leaving checks pending withdrawals before removing the workspace.
- Starting an agent in a background host keeps keyboard input and redraws responsive during team sync.
- Team briefs keep private goals local and use saved copies only for the same bound project and server
  during temporary outages. Briefs allow 6,000 characters and identify teammate-authored skills.
- Server backups publish without overwriting existing paths. Restore creates a fresh database.
- A session held back by a private start is no longer shared because its agent changed folder, and
  one you trashed meanwhile is never shared.
- A teammate's words are quoted and named as data also in the history tools and `frag show`; their
  tool turns stay tool turns, and the summary of a continued session counts only your own turns.
- A session started as new in a herdr tab is found again by its session: no second start, a warning
  outside herdr, and native deletion is refused while the tab runs it.
- A new agent is no longer matched to the session another agent took over.
- A shared transcript folder of a second account no longer reads as "belongs to another account".
- `frag open` passes keys typed during the color query to the agent and keeps a late terminal answer
  out of its input.
- A window title ended by an unusual escape sequence can no longer leave frag's screen.
- Team sync: a session made private is removed from the server also after a lost answer or a restored
  backup, a rewound session is sent again, and failed uploads wait longer each time.
- `R`, the sync in Settings and publishing a note no longer stop the window.
- `/clear` in a Claude agent that was started private keeps its new session private too.
- Native files of an added Omarchy account (or of linked transcript folders) can be moved to the
  trash again; only transcript folders are accepted.
- Settings → Instructions edits `~/.agents/AGENTS.md`, the rules agents read; `frag doctor` names an
  old `~/.config/frag/AGENTS.md` that is not used any more.
- A quoted `[frag:…]` line no longer moves a new session into a waiting one.
- A relative `CLAUDE_CONFIG_DIR` or `CODEX_HOME` is ignored; with `CLAUDE_CONFIG_DIR` set, frag uses
  the `.claude.json` inside it. `frag doctor` and the index say when frag's start date is in the future.

### Added
- `frag reset` starts from zero: it sets the old database aside and deletes what earlier versions left in frag's own
  folders, after it compared every file with your backup (`--backup DIR`) and you typed `reset`. `--plan` only shows the list.
  What the backup does not have stays in a `reset-<epoch>` folder and is named; a stopped reset is simply run again.
- Crew jobs warn before starting when live quota exceeds 95%, with options to use another agent once, go on or wait.
- Crews with recorded file changes get one memory pass at finish or after 30 idle minutes, unless `[memory]` has
  `auto_capture = false` or `llm_extract` other than `"auto"`. Personal and private notes stay local.
- Crew slash commands and Coordinator skills: typing `/` in the crew window shows frag's commands
  (`/mode`, `/roles`, `/changes`, `/stop`) first and then the Coordinator agent's live skills above
  the input (`↑↓`, `tab`, `enter`, `esc`; `/ Commands` hint). Live protocol skills are published
  while the Coordinator runs and cleared when it ends; folder fallback runs once off the drawing
  thread, skips broken `SKILL.md` files with a one-line notice, and forwards unknown `/name` to the
  driver. Frag commands win clashes (`/skill:NAME` reaches the skill), `/mode` confirms Bypass,
  `/roles` shows roles read-only, and skills keep the typed line verbatim in the log.
- Crew background tasks keep their outcome and last 16 KiB of output. Awaited tasks feed their results
  back to the role. `frag crew stop` asks for `--stop-tasks` or `--leave-tasks` when tasks are running.
- Crews in team-bound folders are shared read-only through the team outbox (user messages,
  Coordinator answers, and one line per job with role, agent, result, changed file names and what
  is open, filtered for secrets, without roles' texts, command lines, output or diffs); making a crew
  private withdraws it, teammates see it in the list and read-only view and continue it as an
  ordinary own session with a handoff, and a new crew can start private (`p` on the Crew row in the
  open dialog or `frag crew new --private`) before its process starts.
- `frag server init` now derives `docker-compose.yml` (including `--external-pg`) and `0600` `.env`
  from `crates/frag-server/docker-compose.yml` and `.env.example` with the version-tagged published
  image (`v<version>`), removes the unused bundled Ollama service, and writes a matching `README.md`.
- Team briefs for every agent: in a team-bound folder `project_brief` fetches the server's brief
  (at most 2 s wait, 6,000-character limit, secrets filtered, quoted as data from teammates) or offline
  returns the last copy stored in frag's database with its age (`from 3 h ago`). A crew's
  Coordinator gets the team brief for the user's message on its first turn; other roles and unbound
  folders do not. `skill_read` checks all ancestor directories under frag's data directory against
  symlinks and path escapes.
- `enter` on a session asks which agent opens it (continue, or start with a handoff), with an
  optional first message; `n` starts a new session the same way. The list shows each session's
  agents after its title. History stays on `v`.
- Agents keep working after frag closes. `ctrl+]` (`[keys] detach`) returns from an agent to the
  list, `enter` switches back, `x` stops it, and `q` closes only the list and says what goes on. The
  State column says `works`, `needs you`, `idle`, `done in the background` or `open in another
  window`. A running session cannot be trashed.
- In herdr, frag opens agents in new tabs of the workspace instead: `enter` on a running session
  shows its tab, the list shows herdr's states, and frag closes only a tab of its own in which no
  agent started. Outside herdr, a session that was opened in a tab asks for a second `enter`.
- `frag open [session] --agent claude|codex|agy [--message ...] [--no-news]` opens a session in any
  agent and attaches: the agent's own resume, or a new session with a handoff. A return after
  another agent's work gets what changed since. A first message keeps its line breaks and tabs
  (at most 100 KiB); a session of another account is not continued.
- `frag setup` registers frag once in the agents' own configs: the MCP server, approval of its read
  tools, the shared memory and the shared skills. It shows each planned key/item edit directly
  (never reading neighbour lines), asks once, refuses read-only/BOM/CRLF-multiline/non-dir-skills
  cases before writing, and backs up each file. `frag setup --undo` takes back exactly what it added,
  prunes deleted active agent homes, and notes remaining inactive-home files and skill links. The TUI
  offers it on the first start and in Settings → Config, and `frag doctor` / `frag setup` flag when
  another `frag` binary is registered or `"disabled": true` disables the entry.
- `frag memory merge [--apply]` respects custom `[memory] redact_patterns` in screening, index
  rebuilding, and commits; verifies source and target freshness (size and hash) before writing;
  checks file/directory and case-only clashes (also of folders); uses `0700` backups while refusing special files;
  reports all symlinks and over-deep folders; merges subdirectory `MEMORY.md` and `.MD` notes; and
  writes without committing (with a notice) when the memory repo has staged changes or an open
  merge/rebase.
- Crews defined as data (`[crews.<name>]` in `config.toml`) with a built-in `default` crew, and a
  Settings tab `Crew` to add, copy and remove crews and roles and to change the mode and each role's
  agent, model, effort, access, run rule and job; saving keeps the comments of `config.toml`. The old
  `[crew]` table is ignored with a notice.
- Crew drivers for Claude, Codex and Agy report permission prompts, refusals, command exit codes,
  background tasks and role token usage. Lean Claude and Codex roles keep frag's MCP tools and
  suppress foreign servers.
- Crews run again: `frag crew new|open|say|answer|ls|log|stop` works with a crew in the terminal, also on top of an
  ordinary session (`--session`). The Coordinator does small things itself and asks before it leaves the project; you allow
  a command once or until the crew ends, or say no with a reason, and what was refused or failed stays listed, until the same
  or a wider command passes in the same folder. One answer per
  message. A crew survives crashes, kills and used up quotas and takes images: nothing is lost, done twice or started again
  after a stop. A job counts as done only when nothing it left open is known, a new mode takes back the questions it
  forbids, and background tasks stay with the job that started them.
- A crew has one simple window: your messages, one answer to each, and the roles only as lines with status, time and tokens.
  `enter` shows the details, `c` what changed (diffs, and undo for files outside the project), a question of a role is a
  card answered with `1`, `2` or `3`, and what was left open stays listed until it is solved or you dismiss it. A command
  whose process ended meanwhile is named as unknown and never sent twice.
- A crew works in a process of its own: it goes on when frag or the terminal closes, ends after 30 idle minutes, and the next
  message starts it again. The open dialog has a row `Crew` (`←→` crew, `shift+tab` mode); `enter` on a crew shows its
  window, in herdr in a tab that reports the crew's state. A desktop notification says when a crew
  needs you, has answered or is paused, unless a window shows it. In the open dialog `tab` on a row goes to the message.
- The five crew modes mean the same in Claude, Codex and Agy: frag decides before every tool. Settings → Crew and
  `frag doctor` list the user's own allow rules of Codex and Agy that no mode can stop, with a warning for those that
  publish or delete.
- A crew role that leaves `bypass`, or whose turn was interrupted or failed, gets a new process with the same session:
  approvals and late calls of the old one do not reach the next turn. What Codex wants to run outside its sandbox is
  always a question, an answer to Claude holds only for exactly that call, and the crew says which rules and MCP
  approvals of Codex work without frag in its folder.
- Role subagents are refused when calling `frag-crew` tools (`only the role itself may call the crew's tools`) while
  keeping access to `frag`'s reading tools; crew drivers enforce stop deadlines under continuous output, cut turns on
  messageless Agy ACP errors, keep Codex's ended-turn tracking separate from items, and report unrecognized Codex
  `.rules` files as unknown instead of none.
- Crew roles have a small set of tools (`crew_run`, `crew_continue`, `crew_cancel`, `crew_ask`; `crew_report`,
  `crew_ask`, `crew_diff`) and short prompts: one answer per message, in the language of the user.
- `frag-server`: idempotent session upload and tombstone deletion by source
  (`/v1/workspaces/{ws}/sessions/by-source/{source}`), unified text search over notes and session
  turns (`POST /v1/workspaces/{ws}/search`), and deterministic 6,000-character workspace project
  briefs (`POST /v1/workspaces/{ws}/brief`).
- Crew permission policy (`src/crew/policy.rs`): shared request classification (`Read`, `OwnTool`,
  `Delegate`, `EditInside`, `CommandInside`, `Unclear`, `Outside`, `Sensitive`), five-mode /
  three-access decision table, symlink-aware project boundary checks, and `Access::Tests` test-file
  matching. A command runs without a question only if its whole text is in a small plain grammar and
  every program, option and operand is in a table; everything else asks. A `sed` or `jq` script it does
  not know is a card, also in `auto`.
- Handoff between agents: the MCP tool `session_handoff` tells an agent what was asked, done and left
  open in a session it takes over, or what is new since its last turn. No model call, no secrets, at
  most 24 KiB.
- MCP tools `project_brief` (what is known about a project, at most 6,000 characters) and `skill_read`
  (a team skill and its files). `history_search` lists sessions without a query and covers sessions
  shared by teammates with `scope: "team"`.
- Team sync runs by itself: a shared session is kept up to date in the background (open TUI and
  running sessions), works offline through a queue, and follows rewinds. Making a session private
  removes it from the server.
- Sessions that start in a project bound with `frag workspace join --project` belong to the team:
  their dialog (no tool output, home folder shortened) is shared by itself. Only sessions started
  after joining. `p` makes one private or shares it again, the list says `team`, `private`,
  `removing…`, `still shared` or `not shared: secret` (detail adds the reason), and the first
  shared session of a workspace explains what is sent. Explicit sync (`frag workspace sync` / `R`)
  retries waiting removals and shares at once. Leaving a workspace (`frag workspace rm` / `x` in
  Settings → Workspaces) warns when removals still wait on the server, clears its queue and makes
  its sessions personal and private. A workspace joined without `--project` takes nothing by itself
  and is no longer searched for every folder. A project can be bound to one workspace only. Join
  again to start the automatic sharing for a workspace joined earlier.
- Stricter privacy boundary between personal and team work: `memory_write` stays local whenever any
  private or personal session worked in the project today (including hidden sessions, across all
  workspaces); `project_brief` in a team folder names only sessions shared with that team and drops
  personal notes marked for another project (keeping global notes); folders under `~/Work` no
  longer inherit `work` / `path:~/Work` project keys; the stricter of local and server
  `auto_publish` applies everywhere.

- A teammate's session opens like any other, also offline: it becomes a session of your own that
  starts with a handoff from theirs and says `continues <title> by <author>`. Theirs does not change.
- A new session in a team's folder can be private from the start: `p` in the open dialog, or
  `frag open --private`. Sessions frag cannot tell apart from it stay private until it can.
- `frag memory merge [--apply]`: report, then merge frag's, OpenCode's, Claude's and Codex's memory
  notes into the shared memory, with a pick for every conflict. Sources are not changed.
- `frag-server` fresh deployment setup: hardened `crates/frag-server/docker-compose.yml` and
  `Dockerfile` (non-root containers, loopback-only port, no published database port, required `.env`
  secrets with `.env.example`, `--healthcheck`), plus `crates/frag-server/deploy/backup.sh` and
  `restore.sh` (custom-format `pg_dump`, restore into a newly created database) and setup/update docs
  in `README.md`.

### Changed
- `frag workspace join` asks for the token, or reads it from standard input; `--token` is gone. Update `frag-server` too: its
  admin page shows the token and the join command apart.
- Without `[frag] agents` in `config.toml` frag offers every installed one of Claude, Codex and Antigravity (was Claude
  and Codex). A list of your own stays as it is.
- `[workspaces] active` is no longer used, and `frag workspace ls` marks no line with it. Detail lost the column
  `Started as`.
- Memory notes now live in `~/.agents/memory`, shared by all agents (was `~/.config/frag/memory`).
  Older notes show up after `frag memory merge --apply`.
- Sharing a session never waits for the server. Only the dialog is sent.
  `frag session share` lost `--mode`, `--topic` and `--include-tools`, the share dialog lost
  `Mode`, and `frag session push` is gone.
- Create a fresh version 10 store with session links, a sync outbox and the rebuilt crew schema.
  Older databases stay in place and the error points to `frag reset`.
- Index only sessions used since the store was created. `frag import` lists and brings older ones.
- Resolve each agent's active native home (`CLAUDE_CONFIG_DIR` / `CODEX_HOME`, then
  `omarchy-agent-account-home` with a 2 s limit, then `~/.claude` / `~/.codex`; Agy always
  `~/.gemini`; `~/.claude.json` beside `~/.claude` for the default home or inside custom roots)
  instead of frag's private `env/` directories. Legacy `env/` and `env-ws/` directories are left
  untouched.
- Start Claude, Codex and Agy probes without setting `CLAUDE_CONFIG_DIR`, `CODEX_HOME` or `HOME`,
  and read Agy quotas from tab-separated `agy usage` output instead of `agy -p /usage`.
- `frag mcp` serves sessions started outside frag: no session or workspace argument, the project and
  its workspace come from the folder, reading tools are marked read-only, and the tool list is less
  than half as long.
- `frag mcp`: `project_brief` names only sessions and notes of this project, `skill_read` reads a
  team's skill in that team's folder or by the team's name, and secrets are removed before texts are
  cut. A handoff also names the background commands that were not seen to end.

### Removed
- Read-write sharing of sessions: locks, leases, `rw` pulls and their dialogs, `frag session
  lock|unlock`, and the lock routes of `frag-server`. `frag session pull` makes a private copy.
- The old Crew engine, console, role settings and client-side crew snapshot sharing. Ordinary sessions
  remain available, in the new store.
- Private frag agent-home syncing (`env.rs`), the shared-layer renderer (`render.rs`),
  `frag render`, `frag login`, `frag claude|codex|agy`, and the Settings tabs for Skills,
  Subagents, Plugins and MCP.
- MCP tools `history_sessions`, `memory_feedback`, `memory_topic`, `workspace_sessions` and
  `workspace_session_read`, and `frag mcp --session/--workspace`.

### Fixed
- Failed commands of Codex are marked as failed in the history (MCP, `frag show`, TUI) and count as
  errors in memory capture.
- Note search in a team workspace no longer returns shared sessions as notes.
- CI: git-mode test fixtures get a Git identity, macOS uses a short canonical `TMPDIR`, and the
  process test no longer reads `/proc`.
- CI also runs on pushes to `dev` and by hand, and a newer push cancels the older run.
- The lock-held probe unlocks explicitly, so a child forked meanwhile cannot make a session look
  open in another frag window.

## v0.10.0-beta.1 (2026-12-16)

### Added
- **Crew**: frag's own way to run the agents. A Coordinator, Planner, Executor, Tester and
  Reviewer run headless as roles of Claude Code, Codex or Antigravity, with one native session per
  role. The crew console has Chat, Plan, Diff and Roles tabs.
- Change tracking per task in `snapshots`, `git` or `off` mode, with a live diff of the running task
  and file undo behind a typed confirmation.
- Approvals in `auto`, `ask` or `bypass` mode, with session-scoped "always" grants for read
  folders and commands.
- Task levels, role handoffs, rework sent directly to the Executor, checks gated by level and one
  final goal review for hard work. Review-only crews.
- Rate-limit pauses with automatic resume, stall pauses, HEAD-moved cards and a memory pass after a
  finished crew.
- `frag crew` CLI (`ls`, `log --follow`, `run-tasks`) and crew checks in `frag doctor`.
- Old sessions continue as a crew seeded from their history. Crews can be shared to team
  workspaces as read-only snapshots.
- Live quota and model catalog service: quotas, models and efforts come from the agents while frag
  runs. Quota bars with age and reset times; per-turn usage with cache reads.
- `frag <agent>` runs an agent directly in frag's home as a fallback.
- TUI: Markdown rendering, one text field with a cursor everywhere, path search in the crew
  dialog, message box with lists and images.
- Mouse support: clicks, wheel scrolling, drag selection and copy of logical text (OSC 52 and
  clipboard helpers).

### Changed
- Store schema v9 (frag backs the database up before it migrates).
- Crews have no token or time limits and count only new input.

### Removed
- Session transfer between agents.
- The PTY host and agent pass-through; shared workspace sessions open as crews instead of an
  interactive launch.
- The usage cache file.

## v0.8.0 (2026-12-11)

### Added
- **Team workspaces**: `frag-server` hub (PostgreSQL with pgvector, exclusive read-write session
  locks, embedded admin UI with an Assets tab), client sync, publish and auto-capture, workspace
  MCP tools, and the `frag-privacy` firewall crate. Store schema v7.
- TUI workspace switcher, unified session list, and sharing and recovery dialogs.
- Background agents: detach (`ctrl+]`) and reattach, attention marks, and `k` to stop one.
- Agents' side questions stay with their parent session.
- Every agent is told when to use frag's MCP tools.

### Fixed
- Concurrent launches of the same session are refused.
- Personal sessions are never auto-published to wildcard remote workspaces.
- Hardened server auth and RBAC, PostgreSQL TLS and locks, token writes and sync cursors.

## v0.7.0-beta.1 (2026-12-08)

### Added
- macOS support (Apple Silicon and Intel): portable PTY calls, APFS copy-on-write copies, and a
  login Keychain fallback for Claude Code OAuth credentials.
- GitHub Actions CI on Ubuntu and macOS, and prebuilt binaries for Linux x86_64 and macOS
  aarch64 and x86_64 with `.sha256` checksums.

## v0.6.0 (2026-12-06)

### Added
- Usage and quotas (`u` in the TUI, `frag usage`): live subscription quotas from each agent's frag
  home and offline token, session and prompt statistics from `frag.db`.
- Customizable keybindings under `[keys]` in `config.toml` and in Settings → Keys.

## v0.5.5 (2026-12-05)

### Added
- Session rename (`e` in the TUI, `frag rename`).

### Changed
- TUI-launched agents run in a PTY relay while frag keeps the alternate screen.
- Faster agent exit: episode capture syncs the local full-text index only.
- The New session dialog asks only for agent, folder and title.

## v0.5.0 (2026-12-04)

### Added
- Shared memory: curated Markdown notes plus a derived SQLite index (schema v6), automatic episode
  capture, optional LLM extraction and consolidation, MCP memory tools, optional local embeddings,
  `frag memory` CLI and a Memory tab in Settings.
- tmux pane titles follow the session title.

### Changed
- Each Antigravity launch pins its model and keeps its own model and effort.

## v0.2.0 (2026-12-03)

### Added
- Google Antigravity (`agy`) as a supported agent.
- Model and effort remembered per session and per agent.
- Session titles and folders follow renames and `/cd` inside the agents.

### Changed
- Simpler transfer dialog with `native` and `seeded` modes.

### Fixed
- SQLite `IMMEDIATE` transactions, a `0600` database, validated model and effort arguments and
  other hardening.

## v0.1.0 (2026-12-01)

First public release: a terminal session hub for Claude Code, Codex and Google Antigravity with one
session history across agents, transfers with the dialog carried over, and a shared layer of
instructions, skills, subagents, memory, MCP servers and settings.
