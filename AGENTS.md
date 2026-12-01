# frag: agent instructions

frag is a Rust TUI/CLI session hub. It runs Claude Code, Codex and Google Antigravity (`agy`)
in its own agent homes, gives them a shared layer (instructions, skills, subagents, memory, MCP,
settings) and keeps one session history across agents, with transfers between them.

## Read first
- `SPEC.md`: the design and the source of truth. Section 4 (non-invasive) and section 8
  (adapters) matter for almost every change.
- `PROGRESS.md`: what has been done, with dates. The tail shows the current state and open items.
- History of the conversation that built frag: frag MCP `history_search` / `history_show`
  (session `55911d822ad0`).

## Layout
- `src/adapters/{claude,codex,agy}.rs` (+ `agy/`): parsing native transcripts, launch arguments,
  native transfer writes, model catalogs.
- `src/env.rs`, `src/render.rs`: frag's agent homes (`~/.local/share/frag/env/<agent>`) and what
  the shared layer puts in them.
- `src/store.rs` (SQLite, migrations), `src/ingest.rs`, `src/curation.rs` (hidden sessions).
- `src/transfer.rs` (selection algorithm), `src/transfer_run.rs` (prepare and launch),
  `src/summary.rs` (LLM summary of older turns), `src/standing.rs` (who missed what).
- `src/launch.rs`, `src/cli.rs`, `src/main.rs`, `src/setup.rs` (wizard, login, copies),
  `src/settings.rs` (Settings modal backend), `src/mcp.rs` (`frag mcp` history server),
  `src/doctor.rs`, `src/trash.rs`.
- `src/tui/`: `app.rs` (state, keys), `ui.rs` (drawing), `theme.rs` (16 terminal colors only),
  `tests.rs`.

## Hard rules
- Never write to the user's own agent dirs: `~/.claude`, `~/.codex`, `~/.gemini`, `~/.agents`.
  frag only reads them (setup copies). `frag doctor` lists the protected paths.
- A transfer writes one new native session file. Never modify an existing agent transcript or an
  agent database (`state_5.sqlite`, Agy conversation DBs of the user).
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
cargo clippy --offline --quiet        # no new warnings (baseline: 14)
cargo install --offline --path .      # install after a finished change
```
- Do not run `cargo fmt` on the crate: the code is not rustfmt-formatted and it rewrites ~28
  files. Format only lines you change, by hand, in the surrounding style.
- TUI changes: also check in tmux on the real data at several sizes (e.g. 160x8, 120x30, 60x16,
  50x30). Do not launch a real agent from the TUI in a test.
- A running frag TUI keeps the old binary. Tell the user to restart it (`q`, then `frag`).

## Workflow
- Experiments, clones and probe scripts go to `~/Work/<task>/`. Delete them once the change is
  committed in this repo and verified identical.
- Code review (separate reviewer agent) before committing a change that touches many files.
- Update `SPEC.md` (behavior) and append a dated entry to `PROGRESS.md` (what changed, tests
  count, what is open) with every change.
- Commits: Conventional Commits in English, author Filip Spaldon. Never push without the user's
  explicit OK.
- Code, comments, commit messages and docs in English.

## Adding or changing an agent
Touch every place that matches on `AgentKind`: `model.rs`, `adapters/mod.rs` + adapter,
`config.rs` (paths, defaults), `env.rs` (home sync), `launch.rs`, `setup.rs` (copy, login),
`settings.rs`, `mcp.rs`, `doctor.rs` (protected paths, report), `tui/app.rs` + `tui/ui.rs` +
`tui/theme.rs`, and SPEC section 8. Verify parse, launch, resume, native and seeded transfer in
both directions against the real CLI in an isolated home.
