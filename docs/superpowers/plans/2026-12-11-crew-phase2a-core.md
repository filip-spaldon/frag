# Crew Phase 2a: core without UI, on MockDriver

> Executor: Codex (gpt-6.2-sol, medium). Planner: Claude. Main tree, branch `feat/crew`. Phase 0
> spikes run at the same time in another worktree; the real drivers (Claude, Codex, Agy) are
> Phase 2b, after the spikes. Design doc:
> `docs/superpowers/specs/2026-12-11-crew-orchestrator-design.md` (read all of it once; §4–§10
> and §13 are the contract for this phase).

**Goal:** the crew engine, data, crew MCP tools, change tracking and CLI, tested end to end on a
scripted MockDriver.

**Done when:** build, tests and clippy are green; engine tests on MockDriver cover routing, the
test and review loop, questions, the try limit, approvals changes, budgets and crash plus resume;
ChangeTracker tests on temp folders cover snapshots, a file outside the tracked set, undo, the git
branch with commit, revert and the end actions; the v9 migration ran on a copy of the live DB.

## Rules

- `AGENTS.md` hard rules apply. Never touch `~/.claude`, `~/.codex`, `~/.gemini`, `~/.agents`,
  `~/.config/frag` or `~/.local/share/frag` (read-only copy of `frag.db` for the migration test is
  fine). No real agents in this phase.
- `cargo test` never calls a real agent; tests use temp dirs and `Store::memory()` style helpers.
- Do not run `cargo fmt`, `cargo install`, commits or pushes. Format only your lines, by hand.
- Follow the existing code style; reuse what exists (ingest, curation, `llm.rs` runner, MCP
  server plumbing in `src/mcp.rs`, config loading in `src/config.rs`).
- Verify after every task:
  `cargo build --offline && cargo test --offline --quiet && cargo clippy --offline --all-targets --quiet -- -D warnings`.

## Tasks

1. **Migration v9** (§7): `sessions.kind/parent_id/role`, tables `crews`, `crew_roles`,
   `crew_tasks`, `crew_events`, `crew_inbox`; hidden reason `crew-role` for role sessions; archive
   and trash of a crew session include its role sessions. Store functions for every table. Test
   the migration on a copy: `sqlite3 ~/.local/share/frag/frag.db ".backup /tmp/frag-p2/data/frag/frag.db"`,
   then open the copy through frag's store code with `XDG_DATA_HOME=/tmp/frag-p2/data`; check
   `user_version` 9, the backup frag makes, and unchanged row counts. Delete `/tmp/frag-p2` after.
2. **Config** (§4, §13): `[crew]` keys (approvals, changes, test, review, questions,
   max_questions_per_task, budgets, tries) with defaults; role specs `agent:model:effort` or
   `off`; built-in presets `default`, `cheap`, `review-only` exactly as the §4 table (Tester on in
   `default`); user presets `[crew.presets.<name>]`; validation (Coordinator and Executor cannot be
   off). Tests.
3. **Model** (`src/crew/model.rs`): roles (Coordinator, Planner, Executor, Tester, Reviewer),
   statuses, tasks, events, inbox items, changes mode, approvals, questions mode.
4. **Driver trait and MockDriver** (`src/crew/driver/{mod,mock}.rs`, §6): the trait and
   `DriverEvent` as specified; MockDriver plays a script (per role: events per turn, tool calls
   into the inbox, questions, rate limits, failures) so tests are deterministic.
5. **Change tracking** (`src/crew/changes.rs`, §10): `snapshots` (private store
   `<data>/snapshots/<session>.git`, `--work-tree=/`, tracked roots plus files added by
   `before_edit`, size limit and excludes, undo per task or file as a new snapshot), `git`
   (branch `frag/<slug>` from the clean base, one commit per accepted task with the
   `Frag-Session` trailer and the user's identity, revert, end actions merge fast-forward / keep /
   discard, pause when HEAD moves outside frag), `off` (edited files only). Tests in temp folders
   and temp git repos.
6. **Crew MCP tools** (§8) in `frag mcp`, enabled by `FRAG_CREW` and `FRAG_ROLE`: per-role tool
   lists, each call writes a `crew_inbox` row; `crew_status` and `crew_diff` read the DB and the
   tracker; `crew_ask` tells the role to end its turn. Protocol tests like the existing MCP tests.
7. **Prompts** (`src/crew/prompts.rs`, §9): role prompt defaults (seeded into
   `<config>/roles/<role>.md` only when missing, tests use a temp config dir), crew rules, the crew
   card (at most about 1.5k tokens) and role digests for the Coordinator.
8. **Engine** (`src/crew/engine.rs`, §5, §6): event loop on a worker thread, inbox polling, every
   change to SQLite first. Covers: routing through the Coordinator's tool calls; plan then tasks;
   before and after each task through the tracker; Tester then Reviewer after a task with changes;
   failures back to the Executor, 3 tries then ask you; questions (`crew_ask` to the Coordinator,
   `crew_answer` or `crew_ask_user`, your answer as the asking role's next turn, 3 per task,
   `assume` mode); approvals change applies from each role's next turn; budgets and rate limits
   pause; one follow-up turn when a role ends without its tool; resume after a restart from the
   DB. Engine tests on MockDriver for each of these.
9. **CLI** (§13): `frag crew new`, `frag crew show <id>`, `frag crew log <id>`. Until Phase 2b,
   `new` runs only with a hidden `--driver mock --script <file>` (used by tests); with real
   agents it says the drivers come in the next phase.
10. **Docs and report**: SPEC.md section "Crew (core)" with what works now; PROGRESS.md dated
    entry with the test count and what is open (real drivers, console); write
    `/home/filippaldo/Work/frag-crew/phase2a-report.md` (per task what changed, deviations from the
    design with reasons, test count, proposed commit messages, one per task group).
