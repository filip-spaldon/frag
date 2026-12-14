# Crew usability: inputs, chat, message box, quotas, crew behavior

Source: the user's first real session with the new version (2026-12-13) and its event log.
Rules that stay: 16 terminal colors through `theme.rs` except the OSC 11 chat background; live data only, no cache files; agent, model and effort are
chosen from a list; no token or time limits; usable at 160x40, 120x30, 60x16, 50x30, 160x8.

## What the first real session showed
One question ("which computer model do I have, how much free disk space") took 6 turns and 64k tokens, and half of it
was never answered.
| # | Finding | Cause |
|---|---|---|
| S1 | "Computer model" became "AI model"; the user never got the answer | the Executor sees only the Coordinator's paraphrase; nobody compares the result with the user's words |
| S2 | A wasted Coordinator turn | `crew_run` without a task is rejected (`create a pending task before assigning the executor`) |
| S3 | A memory pass after a trivial read-only question, with its report in the Chat | runs after every finished crew |
| S4 | The approval card shows the command twice, the second time as raw JSON | Agy `rawInput` is appended to the title |
| S5 | Agy's reasoning summaries look like answers | shown as messages |
| S6 | The same result three times: `crew_done`, Executor message, Coordinator message | no folding |
| S7 | Eight `Updated planner` lines before the first message | every toggle is an event |
| S8 | `Tracked folder` although changes are `off` | label ignores the mode |
| S9 | Claude quota `unavailable` | the usage endpoint answers 429 to frequent polls; one failure hides the value and the wait doubles up to 15 min |

## A. One text field everywhere
A shared widget for every input: Title, Folder, Track also, preset name, list search and rename, picker filter, typed
confirmations, Answer, Message. Visible block cursor (the terminal's own cursor, placed by the widget), left/right, word
jumps, Home/End, delete word, paste, horizontal scroll of long values. No field without a cursor: a test walks all inputs.

## B. Path search (New session Folder, Track also; files in Message)
Built into frag, works like fzf, no external program: the list stays inside the dialog and works without fzf.
- Folder: suggestions open under the field while typing. Sources in this order: folders of earlier sessions, children of
  the typed path, fuzzy search under the home folder (background, bounded, skips hidden, `node_modules`, `target`,
  mounts). `tab` completes, `↑↓` choose, `enter` accepts, `esc` closes the list. `~` and relative paths work.
- Each row shows whether it is a Git repository and its branch.
- A Git repository selects Changes `git`, another folder `snapshots`, until the user changes Changes by hand. A dirty
  repository cannot use `git`: it selects `snapshots` and says why.
- Files: `git ls-files` plus untracked files in a repository, else a bounded walk; never offers protected files.

## C. Chat
1. Each turn is a block: a bar in the role's color down its whole left side, a header strip with a background (role,
   model, effort, task, time), an empty line and a thin rule between blocks. The user's messages get their own background.
   frag's own lines stay single dim rules. Two variants are rendered first; the user picks one.
2. The cursor stops only on role headers and on rows that open or close. Text is never selected, it only scrolls. `↑↓` go to
   the next such row, or scroll by line when none is near; `PgUp/PgDn` scroll by page, also while the Message box has the focus; `Home/End`.
   `enter` on a header folds the whole turn. Rows that cannot open get no marker and no stop. The reported case (Up from
   `history_show` jumps over `memory_query`) becomes a test built from the recorded events.
3. Every finished tool shows a result (`history_show` had none).
4. S5: reasoning is a closed dim `thinking` row. S6: the Executor's report is one row that opens; the Coordinator's answer
   is the visible one. S7: changes before the first message are not logged, later ones in a row become one line.

## D. Message box
- `/` opens a list of commands with a short description and the current value, filtered while typing.
- New or extended: `/changes`, `/approvals`, `/questions`, `/preset`, `/agent`, `/model`, `/effort`, `/role` (on, off),
  `/subagents`, `/rename`, besides `/pause /resume /stop /fix /undo`. Each opens its list; nothing is typed by heart.
- `/changes` counts from the next task. It is refused while a task runs, and `git` needs a clean repository. Earlier tasks keep their undo.
- `@` lists the roles and the files of the folder (part B). At the start of the message a role addresses it; a file is inserted as a path.
- Images: paste from the clipboard (`ctrl+v`: `wl-paste`, `xclip`, macOS `pngpaste`/`osascript`), a pasted or `@`-chosen image path. The box
  shows `[image 1 · 1101x141]`; backspace removes it. frag keeps the file with the session (0600) and deletes it with the
  session. Claude gets an image block, Codex `localImage`, Agy an ACP image block. The Coordinator can pass it on to a role.
  Formats PNG, JPEG, WebP, GIF, at most 10 images of 5 MB. Each driver is checked against the real CLI once.

## E. Side panes
- Roles: one block per role with its color bar, a thin rule between them, state on the right; an off role is one dim line.
- Crew: facts first, then a quota table with bars and the reset time: `CL  5h ▰▰▰▱▱▱▱▱ 37%   7d ▰▰▰▰▰▱▱▱ 66%`. Narrow panes drop the
  bars, then the 5h column when 7d is the blocking one. Yellow from 75%, red from 90%. The agent pickers show both windows.
- S8: with changes `off` the pane says `nothing is tracked`.
- S9, every agent: the quota is asked at most every 5 minutes per agent; a running role that reports its own windows updates them at once. The age of
  the value is always visible (`37% · 4m`). After a 429 frag honors `Retry-After` and keeps the last live value with its age until its window
  resets; then it says `unavailable` and why. Memory only, never from a file.

## F. Crew behavior
- S1: every task carries the user's message word for word beside the Coordinator's instruction. The Coordinator's
  prompt: answer in the user's language, ask when a word has two meanings, and before the final answer check every part of
  the request; a missing part is a new turn, not a summary.
- S2: `crew_run` for the Executor without a pending task creates the task from the instruction. Saves one turn.
- **Automatic level.** The Coordinator judges every request and passes `level` with the work; the engine enforces what follows.
  | Level | Meaning | Route |
  |---|---|---|
  | answer | known from context, explanation, status | the Coordinator answers, no other role |
  | simple | one clear step, a lookup, a small edit | Executor on the Coordinator's agent and model at its lowest effort; no Planner |
  | normal | clear work in a few files | Executor as configured |
  | hard | several parts, unclear approach, risky | Planner first, then one task after another as configured |
  A simple task that fails its check, or whose role says it is harder, goes up one level by itself. Tester and Reviewer follow what really changed,
  not the level: a task with changed files is always checked as the user set it. New setting Routing `auto` (default) or `fixed` (always the
  roles as configured), in New session and `/routing`. The Chat and the task list show the level and the model that really ran.
- **What each role receives.** The engine builds it, not the Coordinator's paraphrase:
  | Role | Always gets |
  |---|---|
  | all | the user's messages for this goal word for word, the user's answers and decisions, the level |
  | Planner | memory hits for the goal, what earlier tasks found |
  | Executor | task, verification, the Planner's details, results and changed files of earlier tasks; on a retry the whole failure or finding |
  | Tester | task, verification, the Executor's summary and verification, the changed files |
  | Reviewer | the same plus the test result; the diff through `crew_diff` |
  | Coordinator | the whole final report of each role and the parts of the request that are still open |
  Today a report is cut to 700 characters. New: whole up to a generous bound; above it the text says it is cut and `crew_status` with
  a task number returns all of it. Nothing is sent twice to a role whose session already has it.
- S3: no memory pass when no file changed and the crew had one task; otherwise its result is one dim line.
- S4: the card shows the command once, readable, and the folder; raw JSON only for unknown tools.
- Replay of the recorded session as a regression fixture (without private data). Then the same question live, with the user's OK: expected
  at most 3 turns and both parts answered.

## G. Slimmer agent homes
The homes `~/.local/share/frag/env/<agent>` stay: they keep roles apart from the user's own agents, history and logins. A role now also loads what
only an interactive agent needs. Because `frag <agent>` comes back (part H), **the homes keep every setting**; a role is trimmed when it starts, not
in the home. Only real leftovers are deleted (table). Transcripts, logins, shared skills, memory and MCP stay.

Found:
| What | Size | State |
|---|---|---|
| `claude/security/agent-sdk-venv` | 442 MB | old place; the plugin now uses `plugins/data/.../agent-sdk-venv` |
| `agy/.rustup`, `agy/.cargo` | 1.0 GB | own Rust toolchain, downloaded because a role runs with `HOME` in frag's home |
| `codex/plugins/.plugin-appserver` | 313 MB | Codex 0.153.4 from September; installed is 0.177.4, whose binary does not name this folder |
| `claude/plugins/cache`: 11 old versions of security-guidance, superpowers 7.0.2 | about 30 MB | not in `installed_plugins.json`, no skill link points there |
| `claude/.caveman-sessions`, `claude/security/security_warnings_state_*` | small | one or more files per session, never cleaned |

Code:
1. `sync` keeps writing the full homes, with hooks, `statusLine`, `theme`, `tui` and themes. A role start leaves the interactive parts out by its own
   launch settings (Claude `--setting-sources` / `--settings`, Codex config overrides, Agy ACP options; check each on the installed CLI).
2. Plugins: their skills stay available to roles that can use skills. The Coordinator runs without tools, yet gets about 3,600 characters of superpowers
   instructions at every start: it gets no plugins and no skills. Session-start hooks of plugins do not run in roles. frag's own PreToolUse hook (edit
   tracking, `--plugin-dir`) and approvals must keep working, so `disableAllHooks` is not an option. The security-guidance plugin stays on only in the
   Reviewer (user's decision, 2026-12-13); every other role runs without it, so nothing calls a model after the Executor's edits.
   Its hooks fire on Edit/Write, on the diff of the own turn and on `git commit` in Bash. The Reviewer does none of these and frag commits by itself, so
   the plugin alone would check nothing there. Therefore the security check becomes part of the Reviewer's built-in prompt, for every agent: injection,
   XSS, SSRF, secrets in code, missing authorization, unsafe deserialization, path traversal, weak crypto, in the reviewed diff and the code it touches.
   A finding is a normal `crew_review` finding.
3. An Agy role gets `CARGO_HOME` and `RUSTUP_HOME` of the user when they exist, like the roles of Claude and Codex, so nothing is downloaded twice.
4. Code that only served the old hosted launches (PTY, injection into a hosted window) goes, after a search shows no use and part H does not need it; SPEC section 9.1 follows.
5. Measure the first request of each role before and after; the goal is a clearly smaller start than 12.4k tokens for the Coordinator.

Cleanup of the live home, after the new version is installed and no crew runs: the rows of the table above, each checked again right before. Not
part of it: database and program backups in `~/.local/share/frag` (about 1.8 GB); the user keeps them for now (2026-12-13).

## H. `frag <agent>`: the agents directly, as a fallback
The user's request (2026-12-13): when the crew or the TUI does not work, each agent must still be usable through frag with all its settings.
Version 0.8.0 had it (`setup::run_agent`, `launch::build_injection`); e9ba64c removed it.
- `frag claude`, `frag codex`, `frag agy` without arguments open the agent's own interface in the current folder; with arguments everything is passed on
  (`frag claude --resume`, `frag codex resume`, `frag claude plugin install x`). Exit code and signals are the agent's: frag replaces itself with the
  agent (`exec`), no PTY host, no window around it.
- The agent runs in frag's home with everything: login, settings, status line, theme, hooks, plugins, skills, subagents, MCP, shared instructions and
  memory. Instructions and MCP that are not files of the home are passed as in 0.8.0, secrets only through private files.
- **It must work when the rest is broken**: it opens no database, runs no migration and needs no running TUI. The shared layer is synced first when that
  works; when config, sync or render fails, frag prints one warning line and starts the agent with the home as it is. Only a missing program or
  home stops it, with the command that fixes it. `frag login <agent>` gets the same independence.
- The help text and the TUI's fatal error screen name the fallback ("the agents still work: frag claude").
- History: frag indexes these sessions like other native sessions on the next start of the TUI or `frag index`; a session of a crew role is marked, and
  while its crew runs frag warns before the agent could open the same one, where the id is known from the arguments.
- No crew, no approvals by frag and no edit tracking there: the agent's own rules apply. frag's crew hooks stay out.
- Tests with stub programs only: arguments, environment, folder, exit code; broken config, locked and newer database, failing sync. The rule "no interactive
  agent launch" in AGENTS.md and SPEC (sections 1, 8, 9, 14, 16) changes to "only as a crew role, or directly through `frag <agent>`".

## Order and status (2026-12-13)
Codex works; Opus 5.5 low subagents may take its packages when Claude's weekly limit allows. The planner merges, tests and checks.
| Package | State (2026-12-13 evening, branch `use/engine`) |
|---|---|
| A, B, C, E, H | done and reviewed, merged in `feat/crew-live` |
| Chat look | Card with `❯` and text for user messages, including a soft OSC 11 background on true-color terminals (done) |
| Quota bars | the look of the Usage view; Agy shows one own window and up to two third-party ones (done) |
| F crew behavior | reviewed again 2026-12-14 (effort, question scope, handoffs); resume of native sessions never tried on a real CLI |
| D message box, images | reviewed again 2026-12-14 (hard links, draining turns, answers); real-CLI driver image checks still open |
| G slimmer homes | code done (points 1–5, offline startup measurements). Live home cleanup awaits user OK |
| End | one review, fixes, captures at five sizes, live question and cost check with the user's OK, install after the user's OK |

Found in F: the Coordinator got three native sessions because frag shut every agent down when the crew was done and again for the memory pass. Open: a
flaky test of quitting during a crew start ("database is locked", 8 of 32 runs before F, 17 of 32 with it); it may be a real race.
The user gave the remaining packages to Codex (2026-12-13 15:45), within its weekly limit.
Weekly limit of the user: 75% (Claude checked before each step, Codex before each run).

## Cost check at the end
The same question runs once in the crew and once in plain Claude Code (Haiku 5.5 and Opus 5.5), with the user's OK. Compare API-price cost, all tokens
including cache, time, number of calls and whether both parts were answered. Found so far (API prices): the crew cost at most $0.11: Executor (Gemini 4 Neon)
$0.10, Coordinator $0.009. The Coordinator used three native Claude sessions for one short talk; two of them wrote the ~12.4k-token prefix to the
cache from zero, 56% of its cost. Keep one native session, also for the memory pass. The `cost` events hold a running total per Claude process, so
adding them up counts some turns twice: store the difference.
