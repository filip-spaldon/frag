# Crew Phase 1: remove session transfer

> Executor: Codex (gpt-6.2-sol, medium). Planner: Claude. Work task by task; check each step.

**Goal:** remove session transfer from frag (design doc
`docs/superpowers/specs/2026-12-11-crew-orchestrator-design.md`, §14 "Goes in Phase 1", §15
Phase 1). No crew code in this phase.

**Done when:** `cargo build`, all tests and clippy are green; old multi-agent sessions still list,
open in Detail and resume in their last agent; memory capture still works; no transfer UI, CLI,
MCP tool or config remains.

## Rules

- Read `AGENTS.md` first and follow its hard rules. Read `SPEC.md` (transfer parts) and §14 of
  the design doc.
- Never touch `~/.claude`, `~/.codex`, `~/.gemini`, `~/.agents`, `~/.config/frag`,
  `~/.local/share/frag`. Do not run real agents or any frag command against the live store.
- No schema migration. The DB stays at `user_version` 8: keep every table and column, only stop
  reading or writing the ones that become dead.
- Keep `write_native` and `NativeWrite`: `src/workspace.rs` (open a shared team session) writes a
  new native session through them. Rename `TransferDoc` to `NativeDoc` (mechanical).
- Parsing and display of old sessions stay, including segments that came from a transfer (origin
  `transferred`, "Started as: transfer from #1" in Detail). History stays as it was.
- Old `[transfer]` keys in `config.toml` must still load (ignored); `frag doctor` warns that they
  are obsolete.
- Do not run `cargo fmt` (it rewrites ~28 files). Format only the lines you change, by hand, in
  the surrounding style.
- Do not run `cargo install`, do not commit, do not push. The planner reviews and commits.
- Code, comments and docs in English.

## Verify (after every task)

```
cargo build --offline
cargo test --offline --quiet                                  # all must pass
cargo clippy --offline --all-targets --quiet -- -D warnings   # 0 warnings
```

Record the test count before Task 1 and after Task 10.

## Tasks

### Task 1: neutral LLM runner
- Move `run_prompt`, `Cancelled`, `Live` and their private helpers from `src/summary.rs` to a new
  `src/llm.rs`. Update users: `src/memory/capture.rs`, `src/tui/app.rs`, `src/tui/ui.rs`,
  `src/tui/tests.rs`. Move their tests with them.
- Verify.

### Task 2: transfer engine
- Delete `src/transfer.rs`, `src/transfer_run.rs`, `src/standing.rs` and what is left of
  `src/summary.rs` once Task 1 moved the runner (the LLM summary of older turns for a transfer).
  Remove their `mod` lines and the store queries used only by them (keep the schema).
- Fix callers as the next tasks describe; the build may stay red until Task 6.

### Task 3: adapters
- `src/adapters/{mod,claude,codex,agy}.rs`, `src/adapters/agy/native.rs`: remove seeded-prompt
  builders, transfer-only helpers and their tests. Keep `write_native` / `NativeWrite`.
- Rename `TransferDoc` to `NativeDoc` in `src/model.rs` and all users (`src/workspace.rs` too).

### Task 4: MCP
- `src/mcp.rs`: remove the `history_transfer` tool, its seed pages, handler and tests. Keep the
  other history, memory and workspace tools unchanged.

### Task 5: TUI
- Remove the Transfer dialog (`draw_transfer`, `TransferForm`), its progress dialog if only
  transfer uses it (`draw_progress` / `ProgressForm`: check other users first), the transfer
  preview, the `t` key and every hint or help line that mentions it.
- Remove the catch-up logic behind Continue (`decide_continuation`, standings). Continue (enter)
  on a session that used several agents resumes the native session of its last segment's agent.
- Update `src/tui/tests.rs`: drop transfer tests; add or keep a test that Continue on a
  multi-agent session resumes the last agent. Run the TUI tests that render at 160x8, 120x30,
  60x16 and 50x30 if they exist; no tmux check in this phase (the planner does it).

### Task 6: CLI and launch
- `src/cli.rs`, `src/main.rs`: remove the transfer subcommand or flags and `decide_continuation`;
  `frag resume <id>` resumes the last agent of the session.
- `src/launch.rs`: remove `AgySeed` and seeding. The build is green again here.

### Task 7: config, Settings, doctor
- `src/config.rs`: remove `TransferCfg` and its fields. If `Config` denies unknown fields, keep a
  tolerant path so an old `[transfer]` table still loads.
- `src/settings.rs` and the Settings modal: remove transfer fields (budget and the like).
- `src/doctor.rs`: a warning when `config.toml` still has `[transfer]`: obsolete, can be removed.
- Test: a config with an old `[transfer]` table loads, and doctor reports the warning.

### Task 8: leftovers
- `grep -rn -i transfer src tests`. What may stay: parsing and display of old transferred
  segments, `store.rs` schema, comments that are still true. Remove the rest (dead code, unused
  imports, help texts, key lists, `src/trash.rs` or `src/ingest.rs` branches that only served
  transfer).
- Verify, including clippy with `-D warnings`.

### Task 9: docs
- `SPEC.md`: remove the transfer sections and keys; say old transferred segments still display.
  Update section 8 (adapters) accordingly.
- `README.md`: remove transfer usage.
- `AGENTS.md`: the hard rule "A transfer writes one new native session file. Never modify an
  existing agent transcript or an agent database" becomes "frag never modifies an existing agent
  transcript or an agent database; it writes a new native session file only when you open a
  shared workspace session". In "Adding or changing an agent", drop "native and seeded transfer".
  In "Layout", drop `transfer.rs`, `transfer_run.rs`, `summary.rs`, `standing.rs`; add `llm.rs`.
- The frag skill: only if a copy lives in this repo (search for `SKILL.md`); never edit
  `~/.config/frag`.
- `PROGRESS.md`: append a dated entry (2026-12-11): "Crew Phase 1: session transfer removed",
  what went, what stays, test count, open items.
- Do not edit the design doc in `docs/superpowers/specs/`.

### Task 10: report
- Verify one last time.
- Write `/home/filippaldo/Work/frag-crew/phase1-report.md`: per task what changed, test count
  before and after, `git diff --stat`, anything you were unsure about or left out, and a proposed
  commit message (Conventional Commits, e.g. `refactor!: remove session transfer`).
