# frag: agent instructions

frag is a Rust TUI/CLI session hub. It runs Claude Code, Codex and Google Antigravity (`agy`)
in its own agent homes, gives them a shared layer (instructions, skills, subagents, memory, MCP,
settings) and keeps one session history across agents.

## Read first
- `SPEC.md`: the design and the source of truth. Section 4 (non-invasive) and section 8
  (adapters) matter for almost every change.
- `docs/design/crew/`: the agreed look of the crew UI, one PNG and text per screen. Compare every
  crew UI change with captures of the real TUI beside these screens; the spec text is not enough.
- `~/Work/frag-dev/PROGRESS.md` (local, outside the repo): the development log, with dates. Its
  tail shows the state the last session ended in and the open items. Planning notes are in
  `~/Work/frag-dev/superpowers/`. `CHANGELOG.md` in the repo lists user-visible changes per release.
- History of the conversation that built frag: frag MCP `history_search` / `history_show`
  (session `55911d822ad0`).

## Layout
- `src/adapters/{claude,codex,agy}.rs` (+ `agy/`): parsing native transcripts and building
  the headless crew commands (frag writes no native sessions: shared workspace sessions open as a crew).
- `src/env.rs`, `src/render.rs`: frag's agent homes (`~/.local/share/frag/env/<agent>`) and what
  the shared layer puts in them.
- `src/store.rs` (SQLite, migrations), `src/ingest.rs`, `src/curation.rs` (hidden sessions).
- `src/llm.rs` (prompt runner for LLM memory capture and consolidation).
- `src/launch.rs` (session and workspace locks, shared-layer injection, private config files),
  `src/cli.rs`, `src/main.rs`, `src/setup.rs` (wizard, `frag login`, copies),
  `src/settings.rs` (Settings modal backend), `src/mcp.rs` (`frag mcp` history and crew server),
  `src/doctor.rs`, `src/trash.rs`, `src/usage.rs` (quotas).
- `src/crew/` (engine, drivers per agent, roles, changes tracking, `frag crew` CLI, SQLite schema),
  `src/memory/` (shared memory index, capture), `src/workspace.rs` (team workspaces).
- Agents run as headless crew roles or directly through `frag <agent>` in frag's agent homes,
  with no PTY host. `frag login <agent>` starts the agent's own login flow in the same home.
- `src/tui/`: `app.rs` (state, keys), `ui.rs` (drawing), `theme.rs` (16 ANSI colors,
  with only the soft OSC 11 RGB background in `theme::chat_user()` allowed outside the palette),
  `crew_*.rs` and `console.rs` (crew list, dialog, console, chat, diff), `tests.rs`.

## Hard rules
- Never write to the user's own agent dirs: `~/.claude`, `~/.codex`, `~/.gemini`, `~/.agents`.
  frag only reads them (setup copies). `frag doctor` lists the protected paths.
- frag never modifies or writes an agent transcript or an agent database.
- Live data only: quotas, models, efforts and agent state come from the agent while frag runs.
  No cache file and no built-in list for them; a failed catalog fetch shows `unavailable`.
  Only a quota may outlive a failed request, in memory, always with its age, until its window resets.
- Deleting native files needs interactive confirmation. No `--yes`, no MCP tool for it.
- Live tests of real agents run in an isolated home: `CLAUDE_CONFIG_DIR`, `CODEX_HOME`,
  `HOME` (Agy), or a temporary `XDG_DATA_HOME` / `XDG_CONFIG_HOME` for frag itself.
- Test a schema migration on a copy of the real DB (temporary `XDG_DATA_HOME`) before it runs on
  `~/.local/share/frag/frag.db`. frag backs the DB up before each migration.
- Secrets never go to git: `mcp.local.toml`, `frag.db`, transcripts, agent homes.
- Never run a state-changing frag command (`frag setup`, `render`, `login`, `rm`, `reopen`, …)
  on the user's live config or store to test or "just apply" something. Read what the command
  writes first. `frag setup --agents <list>` REPLACES `[frag] agents` in `config.toml`; it does
  not add to it (running it with `--agents agy` once disabled Claude and Codex). Try commands in
  a temporary `XDG_CONFIG_HOME` / `XDG_DATA_HOME`; if one must run live, back up
  `~/.config/frag` and diff it afterwards.

## Build and verify
```
cargo build --offline
cargo test --offline --quiet          # all tests must pass
cargo clippy --offline --quiet        # no new warnings (baseline: 0)
cargo install --offline --locked --path .   # install after a finished change (lockfile pins a yanked serde)
```
- Do not run `cargo fmt` on the crate: the code is not rustfmt-formatted and it rewrites ~28
  files. Format only lines you change, by hand, in the surrounding style.
- TUI changes: also check in tmux on the real data at several sizes (e.g. 160x8, 120x30, 60x16,
  50x30). Never start a real agent in a test (use a mock crew script or stub program).
- A running frag TUI keeps the old binary. Tell the user to restart it (`q`, then `frag`).

## Workflow
- Branches and releases:
  - Each new feature or fix gets its own branch from `dev`. Never commit straight to `dev` or
    `master`.
  - After a local test, merge the branch into `dev`. The local test build comes from `dev`.
  - Beta release: push `dev` to origin and tag a beta (`vX.Y.Z-beta.N`) from `dev`.
  - `master` holds final versions only. Merge `dev` into it only for a final (non-beta) release the
    user asks for; final releases are tagged from `master`. No betas and no fixes on `master`.
- Parallel work may use a temporary git worktree under `~/Work/<task>/` for its branch. Merge the
  branch into `dev`, then remove the worktree. Never leave finished work only in a worktree.
- Experiments, clones and probe scripts go to `~/Work/<task>/`. Delete them once the change is
  committed in this repo and verified identical.
- Code review (separate reviewer agent) before committing a change that touches many files.
- With every change: update `SPEC.md` (behavior), add user-visible changes to the `Unreleased`
  section of `CHANGELOG.md`, and append a dated entry to `~/Work/frag-dev/PROGRESS.md` (what
  changed, tests count, what is open). Never put the log back in the repo.
- Before a session ends, also when it stops early, append the end state to
  `~/Work/frag-dev/PROGRESS.md`: branch and last commit, uncommitted or unmerged work, worktrees,
  running processes and the next step.
- Commits: Conventional Commits in English, author Filip Spaldon. Never push without the user's
  explicit OK.
- Code, comments, commit messages and docs in English.

## Adding or changing an agent
Touch every place that matches on `AgentKind`: `model.rs`, `adapters/mod.rs` + adapter,
`config.rs` (paths, defaults), `env.rs` (home sync), `launch.rs`, `crew/driver/`, `setup.rs` (copy, login),
`settings.rs`, `mcp.rs`, `doctor.rs` (protected paths, report), `tui/app.rs` + `tui/ui.rs` +
`tui/theme.rs`, and SPEC section 8. Verify parsing, the headless crew driver and `frag login`
against the real CLI in an isolated home.
