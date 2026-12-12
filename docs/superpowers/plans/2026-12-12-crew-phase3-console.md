# Crew Phase 3: console TUI

> Planner: Claude. Executor: Codex (gpt-6.2-sol, medium). Contract: design spec
> `docs/superpowers/specs/2026-12-11-crew-orchestrator-design.md` §5, §12 (TUI) and Review 4 in
> §18 (binding: frag owns the session, agents only execute, no native resume). The crew core,
> real drivers and CLI from Phase 2 are done (`feat/crew` up to 77a1ada); read SPEC 16.x and
> `~/Work/frag-crew/phase2b-report.md` first.

**Goal:** a crew session is created, watched and steered in frag's TUI. The console is the only
chat with the agents. The native agent TUI stays reachable for old sessions until Phase 5 removes
it; nothing in this phase launches an interactive agent.

**Done when:** build, tests and strict clippy are green; TUI tests render the list, the New
session dialog and the console at 160x8, 120x30, 60x16 and 50x30; a tmux check with mock crews
(script below) looks right at those sizes; SPEC (TUI section and 16.x), PROGRESS and the report
are written.

## Rules

- `AGENTS.md` hard rules apply. Never write to `~/.claude`, `~/.codex`, `~/.gemini`, `~/.agents`,
  `~/.config/frag` or `~/.local/share/frag`. No real agents in this phase: tests and the tmux
  check use MockDriver crews only, in a temporary `XDG_DATA_HOME`/`XDG_CONFIG_HOME` under
  `/dev/shm` (delete after).
- Theme: 16 terminal colors only (`src/tui/theme.rs`). Follow the drawing and key patterns
  already in `src/tui/{app,ui}.rs`; new screens go in new files (`src/tui/console.rs`,
  `src/tui/crew_new.rs`) so `app.rs` and `ui.rs` only gain the wiring.
- No `cargo fmt` (format only your own lines), no `cargo install`, no commits, no pushes.
- Run cargo with
  `env -u FRAG_SESSION_ID -u FRAG_CWD -u FRAG_AGENT -u FRAG_WORKSPACE -u FRAG_CREW -u FRAG_ROLE -u CODEX_HOME -u CLAUDE_CONFIG_DIR TMPDIR=/dev/shm`.
- Verify after every task:
  `cargo build --offline && cargo test --offline --quiet && cargo clippy --offline --all-targets --quiet -- -D warnings`.
- Mock crews in the TUI: a hidden env var `FRAG_CREW_MOCK_SCRIPT=<fixture>` makes the TUI build
  crews with `DriverSource::Mock` from that script (tests and the tmux check only; ignored when
  unset). Mock scripts may pause between events (add a `sleep_ms` mock event if needed) so a
  running crew is visible.

## Tasks

1. **Crew host in the TUI process.** A `CrewHost` (new `src/tui/crew_host.rs` or in
   `src/crew/`) runs each started crew's engine on its own thread with the same loop as
   `engine::foreground` minus stdout, and publishes a cheap change signal (channel or counter) the
   TUI polls on its tick. Commands from the TUI go through the same inbox as the CLI, so a crew
   run by the CLI and one hosted by the TUI behave the same. A crew already run by another
   process (session lock) is shown read-only with a note. Tests: host starts a mock crew,
   delivers a message and a stop through the inbox, the thread ends and drivers shut down.

2. **List: State column.** Replace the Agent column with State as design §12 describes (`◐ 2/3
   Tester`, `! 3/3 question`, `! 2/5 approval`, `⏸ 2/3 rate limit`, `✓ 3/3 done`, `✓ 3/3
   merge?`, `■ 2/4 stopped`, `native` for old single-agent sessions). Sort by State puts "needs
   you" first. Narrow widths drop Size, Prompts and Folder before State. Role sessions stay
   hidden. Details (`v`) list the crew's roles and agents. Tests at the four sizes.

3. **New session dialog** (`n`): title; folder (git repo, branch, clean or "not a git repo");
   changes `snapshots`/`git`/`off` (git disabled outside a repo or on a dirty tree; snapshots
   "Track also" paths); approvals `auto`/`bypass`/`ask`; questions `ask when unclear`/`assume and
   list`; preset `default`/`cheap`/`review-only`/user presets; roles table (agent, model, effort,
   5h quota if frag knows it; Coordinator and Executor cannot be off). `ctrl+s` saves the roles
   as a user preset (config write through the existing config code, with the `.bak.<epoch>`
   backup rule), `enter` creates the crew, starts it in the host and opens the console. Tests
   on dialog state and rendering.

4. **Console layout** (`Screen::Console`): header (title, status, task progress, elapsed time,
   tokens, approvals mode); left panel with Roles (agent badge, model, effort, status, tokens,
   subagents), Tasks (state, try, diff stat) and Crew (folder, changes mode, branch or tracked
   roots, approvals, tokens, time); tabs on the right; the input at the bottom. Narrow
   terminals collapse Roles and Tasks into a one-line strip; the input always stays. `esc` goes
   back to the list and the crew keeps running. Tests at the four sizes.

5. **Chat tab** (`1`): the whole session from frag's DB (the role transcripts and crew events):
   your messages, the Coordinator, every role's messages, one line per tool call with subagents
   nested, `enter` expands a line, `f` filters by role. A question line shows who asked and who
   answered. Follows new events while scrolled to the bottom; keeps position otherwise.

6. **Plan tab** (`2`): appears when the Planner submits a plan; shows it; typing in the input
   while the tab is focused sends a plan change as a user message to the Coordinator.

7. **Diff tab** (`3`): tasks and files with stats from the change tracker, the patch of the
   selected file, `u` undo of a task or file with a confirmation line (the same rules as
   `frag crew undo`), and in git mode the end actions merge, keep, discard (discard confirms).
   Untracked files without a preimage are marked "no undo".

8. **Roles tab** (`4`): table of the five roles (agent, model, effort, access, subagents,
   context %, tokens, state) and, for the selected role, its role session (native id, turns),
   prompt file, last assignment and result. Keys `a` agent, `m` model, `e` effort, `o` on/off
   (not for Coordinator and Executor), `p` opens the role prompt in `$EDITOR` (suspend and restore
   the terminal like existing editor calls), `ctrl+s` saves the crew's roles as a preset.
   Changes go through the engine (the next turn of a live driver applies them; agent change
   respawns seeded, per Phase 2b).

9. **Input**: multi-line, history, `@role` completion, `/` commands: `/pause`, `/resume`,
   `/steer <text>`, `/stop`, `/fix <text>`, `/model`, `/effort`, `/agent`, `/approvals
   auto|bypass|ask`. `tab` moves focus between input and panel; panel keys `1-4`, `↑↓`,
   `enter`, `f`, `m` `e` `a` `o`, `p` pause. Unknown commands show a short error line.

10. **Question and approval cards**: a card names the asking role ("Executor asks · via
    Coordinator") with options when present; it takes focus only while the input is empty;
    answering sends through the inbox. Approval cards show the action and path and take
    allow/deny.

11. **Background, notifications, quit guard**: crews keep running after `esc`; the list shows
    `◐` and `!`; `k` on a crew row stops it (confirm); quitting with running crews asks to stop
    them or cancel; an optional `notify-send` when a crew needs you or finishes (config flag,
    off by default; never fails the TUI when `notify-send` is missing).

12. **Continue as crew**: `enter` on an old single-agent (native) session starts a new crew
    seeded from that session's frag history (Review 4: no native resume), opens its console,
    and links it to the old session (parent or a note in the crew card). The old session stays
    unchanged.

13. **Checks and docs**: a tmux script in `~/Work/frag-crew/phase3/` that starts the TUI on a
    temp XDG home with `FRAG_CREW_MOCK_SCRIPT`, creates a crew through the dialog, waits for a
    question, answers it, opens each tab, and captures the screen at 160x8, 120x30, 60x16 and
    50x30 (`tmux capture-pane`); look at every capture and fix what is broken. Update SPEC (TUI
    section and 16.x), PROGRESS (dated entry: test count, tmux result, open items), and write
    `~/Work/frag-crew/phase3-report.md` (per task what changed, deviations with reasons, open
    items, proposed commit messages, one per task group). Final chat message under 15 lines.
