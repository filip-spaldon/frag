# Background agents (detach / reattach) — design and plan

## Goal
An agent launched from the TUI can be sent to the background with a detach key (default
`ctrl+b`, configurable in Settings → Keys). frag returns to its list; the agent keeps running.
Several agents can run in the background at once. `enter` on a session marked `[bg]` brings
its agent back with its screen intact. `q` (and `ctrl+c`) with background agents running asks
first: stop them all and quit, or cancel.

## Decisions
- Screen restore: a virtual terminal per agent (`vt100` 0.18.1). On reattach frag paints the
  virtual screen at once (`Screen::state_formatted`) and then sends `SIGWINCH` to the agent's
  foreground process group so the agent repaints itself too.
- Every TUI launch is hosted: the launch (`launch_locked`, transfers, post-exit ingest,
  live workspace sync, auto-capture) runs on its own thread with its own `Ctx` (`Ctx::reopen`).
  The TUI thread owns the terminal. CLI launches (`frag claude`, `frag resume`, …) are unchanged.
- Detach key reaches frag as raw bytes: legacy `0x02`, kitty `CSI 98 ; 5 [:1|:2] u`,
  xterm modifyOtherKeys `CSI 27 ; 5 ; 98 ~`. Only `ctrl+<letter>` is allowed, minus keys that
  collide with terminal basics (`c h i j m`).
- Terminal modes the agent set on the outer terminal (mouse, bracketed paste, focus, kitty
  keyboard flags) are reset on detach and restored on reattach. `vt100` covers mouse and
  bracketed paste; kitty keyboard flags and focus reporting are tracked by frag.
- tmux tab title follows the attached agent and returns to `frag` on detach.
- Sessions running in this frag process show `[bg]` (`[bg !]` after the agent rang the bell
  while detached). Sessions open in another frag window keep `[open]`.
- Quit with running agents: dialog lists them. `k` stops all (SIGTERM to each process group,
  SIGKILL after 3 s), waits for their exit sync, then quits. `esc` cancels.

## Known conflicts
- tmux `prefix2 C-b` eats `ctrl+b` before frag sees it. Users who run frag in tmux with that
  prefix must pick another detach key.
- Claude Code's own `ctrl+b` (run a command in the background) is shadowed in frag sessions.

## Tasks
1. `src/detach.rs`: `DetachKey` + `DetachScanner` (pure, unit tested). `KeyAction::Detach` in
   `config.rs` keys, Settings → Keys validation (ctrl+letter only).
2. `src/bg.rs`: agent host (PTY, reader, `vt100` parser, attach loop, resize, stop).
   Wire into `launch_locked` (replaces `pty::run` for TUI launches), `tui/mod.rs` event loop,
   `tui/app.rs` (registry, `[bg]` enter → attach, finished-agent collection, quit dialog),
   `tui/ui.rs` (badges, dialog, footer hint).
3. Docs: SPEC (TUI section), PROGRESS entry. Code review. tmux check with a mock agent.
