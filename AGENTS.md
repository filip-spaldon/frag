# frag: agent instructions

frag is a Rust TUI/CLI session hub. It opens Claude Code, Codex and Google Antigravity (`agy`) in
their own homes, keeps one session history across them and runs them together as a crew. Rules, skills
and memory are shared through `~/.agents`.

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
- `src/adapters/`: reading native transcripts. `src/homes.rs`: where each agent's home is.
- `src/store.rs` + `schema.sql` (SQLite), `src/ingest.rs`, `src/curation.rs` (hidden sessions).
- `src/open.rs`, `src/handoff.rs`: opening a session in an agent, handoff and news.
- `src/host/`: the process of each agent (PTY) or crew in the background. `src/herdr.rs`: herdr tabs.
  `src/herdr_app.rs`: tabs of herdr-app (another program).
  `src/running.rs`: what runs now.
- `src/setup.rs` (+ `setup/`): the only writer of agent configuration. `src/fs_safe.rs`: guarded writes.
- `src/crew/`: `def.rs` (crews in config), `flow.rs` (order of work), `runner*` (one transaction per
  step), `policy.rs` (permissions), `driver/` (one per agent), `record/` (changes), `report.rs`,
  `prompts.rs`, `snapshot.rs` (sharing), `cli.rs`.
- `src/memory/`, `src/llm.rs` (capture), `src/mcp.rs` (`frag mcp`), `src/usage.rs` (quotas).
- `src/workspace.rs`, `src/sync.rs` (outbox), `src/teammate.rs`, `crates/frag-server`, `crates/frag-privacy`.
- `src/tui/`: `app.rs` (state, keys), `ui.rs` (drawing), `open_dialog.rs`, `crew_*.rs` (crew window),
  `theme.rs` (16 ANSI colors only, but for the soft OSC 11 background in `theme::chat_user()`), `tests`.

- `skills/frag/`: the skill that teaches agents to use frag. A change of a command, a path or `config.toml` belongs there too.

## Hard rules
- Never write to the user's own agent dirs: `~/.claude`, `~/.codex`, `~/.gemini`, `~/.agents`.
  Exceptions in the product: `frag setup` (after a shown diff and a yes) and notes in `~/.agents/memory`.
  During development neither runs on the real homes. `frag doctor` lists the protected paths.
- frag never modifies or writes an agent transcript or an agent database.
- Live data only: quotas, models, efforts and agent state come from the agent while frag runs.
  No cache file and no built-in list for them; a failed catalog fetch shows `unavailable`.
  Only a quota may outlive a failed request, in memory, always with its age, until its window resets.
- Deleting native files needs interactive confirmation. No `--yes`, no MCP tool for it.
- Live tests of real agents run in an isolated home: `CLAUDE_CONFIG_DIR`, `CODEX_HOME`,
  `HOME` (Agy), or a temporary `XDG_DATA_HOME` / `XDG_CONFIG_HOME` / `XDG_STATE_HOME` /
  `XDG_RUNTIME_DIR` for frag itself.
- Version 10 starts a new database: a database of an older version is refused untouched and nothing is
  migrated. Try a later schema change on a copy of the real DB (temporary `XDG_DATA_HOME`) before it runs
  on `~/.local/share/frag/frag.db`.
- Secrets never go to git: `mcp.local.toml`, `workspaces.local.toml`, `frag.db`, transcripts.
- Never run a state-changing frag command (`frag setup`, `memory merge --apply`, `import`, `rm`, …) on
  the user's live config, homes or store to test something. Try it with a temporary `HOME`,
  `XDG_CONFIG_HOME` and `XDG_DATA_HOME`; if one must run live, back up first and diff afterwards.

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
  - Each new feature or fix gets its own branch from `master`. Never commit straight to `dev` or
    `master`, never branch from `dev` and never merge `dev` into a feature branch.
  - A fix of work that is not in `master` yet goes on the branch of that work.
  - `dev` is only for testing: merge a branch into it when the user asks. The local test build comes from `dev`.
  - Beta release, when the user asks: push `dev` to origin and tag a beta (`vX.Y.Z-beta.N`) from `dev`.
  - `master` holds final versions only. For a final (non-beta) release merge the tested branches the user
    names into it, never the whole `dev`, tag it there, then merge `master` back into `dev`.
- Parallel work may use a temporary git worktree under `~/Work/<task>/`. Commit to its branch, then remove
  the worktree. Never leave finished work only in a worktree.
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
`homes.rs`, `open.rs` (command lines), `handoff.rs`, `setup.rs` (registration), `crew/driver/`,
`crew/policy.rs`, `settings.rs`, `mcp.rs`, `doctor.rs` (protected paths, report), `tui/app.rs` +
`tui/ui.rs` + `tui/theme.rs`, and SPEC section 8. Verify parsing and the crew driver against the real
CLI in an isolated home.
