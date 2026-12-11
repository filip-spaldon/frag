# Crew Phase 2b: real agent drivers

> Executor: Codex (gpt-6.2-sol, medium). Planner: Claude. Contract: the design spec
> `docs/superpowers/specs/2026-12-11-crew-orchestrator-design.md` §4–§10, §13, and SPEC 8.4 and
> 16.x. Phase 0 evidence: `~/Work/frag-crew/phase0/` (report, probes, fixtures).

**Goal:** a crew runs on real Claude Code, Codex and Agy processes behind the existing `Driver`
trait. The engine, change tracking, MCP tools and MockDriver from Phase 2a stay; the mock tests
must keep passing unchanged.

**Done when:** build, tests and strict clippy are green; parser tests on `tests/fixtures/crew/`
cover each driver; `frag crew new` without `--driver mock` runs a cheap crew end to end in an
isolated home (task accepted by Tester and Reviewer, undo works, git mode branch and discard
work); the Coordinator routing score on Haiku 5.5 low is at least 18 of 20 (S7); SPEC, PROGRESS
and the report are written.

## Rules

- `AGENTS.md` hard rules apply. Never write to `~/.claude`, `~/.codex`, `~/.gemini`, `~/.agents`,
  `~/.config/frag` or `~/.local/share/frag`. Live agents run only in disposable homes under
  `~/Work/frag-crew/phase2b/`, with credentials taken the way `~/Work/frag-crew/phase0/probe.py`
  and `followup.py` did (read-only copies; never write back, never print tokens).
- Live runs use the cheapest models only: Claude Haiku 5.5 low, Codex GPT-6 Luna low, Agy Gemini 4
  Hydrogen low. Tiny prompts. Stop live work at 60 live turns in total and report.
- `cargo test` never starts a real agent. Live checks are scripts in `~/Work/frag-crew/phase2b/`
  or `#[ignore]` tests that read an env var such as `FRAG_CREW_LIVE=1`.
- No `cargo fmt`, no commits, no `cargo install`, no pushes. Format only your own lines.
- Run cargo with
  `env -u FRAG_SESSION_ID -u FRAG_CWD -u FRAG_AGENT -u FRAG_WORKSPACE -u FRAG_CREW -u FRAG_ROLE -u CODEX_HOME -u CLAUDE_CONFIG_DIR TMPDIR=/dev/shm`.
- Verify after every task:
  `cargo build --offline && cargo test --offline --quiet && cargo clippy --offline --all-targets --quiet -- -D warnings`.

## Tasks

1. **Driver source in the engine.** Replace the engine's `script: Script` with a driver source:
   `Mock(Script)` for tests and the hidden CLI path, `Real` for agents. Persist which one a crew
   uses (the mock fixture id stays for mock crews) so `restore` builds the same kind. A role's
   driver is created from its role spec (`agent:model:effort`) and the crew's approvals mode.

2. **Process plumbing** (`src/crew/driver/process.rs`): a JSON-lines child over stdio in its own
   process group; a reader thread that sends parsed lines to a channel with a per-line size cap;
   stderr kept in a bounded ring for errors; `shutdown` closes stdin, waits, then kills the group.
   Reuse the patterns of `src/llm.rs`. Unit tests with a small shell child.

3. **Headless launch per adapter.** `headless_command(&HeadlessRequest)` in
   `src/adapters/{claude,codex,agy}.rs`, built from the same injection as `src/launch.rs`:
   frag's agent home, shared instructions plus the role prompt appended, plugin dir, MCP config
   for `frag mcp` with `FRAG_CREW`, `FRAG_ROLE`, `FRAG_SESSION_ID`, `FRAG_CWD`, `FRAG_AGENT`,
   model and effort, and the permission mode from approvals and the role's access (read-only
   roles never get write permissions). Unit tests on the argument lists.

4. **ClaudeDriver** (`driver/claude.rs`): `claude -p --input-format stream-json --output-format
   stream-json --verbose` with `--session-id` on the first turn and `--resume` after; one process
   per active role. Controls: `initialize`, `interrupt`, `set_permission_mode`. Map assistant
   text, `tool_use`/`tool_result` (with `parent_tool_use_id` as subagent parent), `result`
   (usage, cost, `TurnDone`), rate-limit errors (`RateLimited`). `set_model` returns `NextTurn`
   and relaunches with `--resume`. Questions go through `crew_ask`; native
   `AskUserQuestion` maps to `Question` only if the stdio permission tool exposes it. Parser tests
   on the Claude fixtures.

5. **CodexDriver** (`driver/codex.rs`): `codex app-server` v2. `initialize`, `thread/start` with
   `developerInstructions`, frag MCP under `config.mcp_servers`, sandbox `workspace-write` for the
   Executor and Tester and `read-only` otherwise, `approvalPolicy` `never` (auto, bypass) or
   `on-request` (ask); `turn/start` with model, effort and the role's `outputSchema`; wait for
   `turn/started` before `turn/steer` or `turn/interrupt`; `thread/resume` after a restart. Map
   `item/*` notifications, `fileChange`, `requestUserInput` (`Question`), approval requests
   (`Permission`), token usage and rate limits. Parser tests on the Codex fixtures.

6. **AgyDriver** (`driver/agy.rs`): ACP. `initialize`, `session/new` with the frag MCP server,
   `session/set_config_option` for model, effort and mode, `session/prompt`, `session/cancel`,
   `session/load` for resume, `session/request_permission` as `Permission`. Map
   `agent_message_chunk`, tool calls and updates, `end_turn`. If ACP resume or MCP fails live,
   fall back to CLI stream JSON per turn with `--conversation` and say so in the report. Parser
   tests on the Agy fixtures.

7. **Edit capture outside the tracked roots.** Claude: a PreToolUse hook in frag's generated
   plugin (`frag crew hook pre-tool`) that, inside a crew role, sends `before_edit` for
   Write/Edit/MultiEdit/NotebookEdit paths through the inbox and waits (max 5 s) for the engine
   to confirm before the edit runs; outside a crew it does nothing. Codex: build the preimage from
   the reverse of the `fileChange` patch and hand it to the tracker (new
   `Tracker::record_preimage(task, path, bytes)` with the same coverage rules as `before_edit`).
   Agy: if no usable edit event, the file shows in Diff as untracked with no undo. Tests on the
   synthetic fixtures.

8. **Ingest.** Native role sessions in frag's homes attach to their hidden `crew-role` session
   (`kind`, `parent_id`, `role`) from the `Ready` native id; history and search work on them;
   they never show as top-level sessions.

9. **CLI.** `frag crew new` runs real drivers (the mock path stays hidden). Add `frag crew run
   <id>` (resume after restart) and non-hidden `message`, `answer`, `approvals`, `pause`,
   `resume`, `stop`, `undo`, `finish` subcommands that the mock actions already model.

10. **Live verification** in disposable homes (rules above):
    - A temp git repo; `frag crew new --preset cheap --changes snapshots` with "add one line to
      README"; check the task is accepted after Tester and Reviewer, the native role sessions are
      indexed, `frag crew show`/`log` look right, `undo` restores the file.
    - The same with `--changes git`: branch `frag/<id>`, one commit, `finish discard`.
    - A role question (`crew_ask`) answered through `frag crew answer`.
    - S7: run `~/Work/frag-crew/phase0/routing.py` with the real Coordinator prompt on Haiku 5.5
      low; at least 18 of 20.
    - Keep sanitized new frames as fixtures if they cover something new.

11. **Docs and report.** SPEC 16.x (what works with real agents), PROGRESS dated entry (test
    count, live results, open items), `~/Work/frag-crew/phase2b-report.md`: per task what
    changed, live results, deviations with reasons, proposed commit messages (one per task group).
    Final chat message under 15 lines.
