# Crew Phase 0: spikes

> Executor: Codex (gpt-6.2-sol, medium). Planner: Claude. Runs in the worktree
> `/home/filippaldo/Work/frag-crew/wt-spikes` (branch `feat/crew-spikes`), in parallel with Phase 2a
> in the main tree. Design doc (read §3, §6, §8, §10, §15 Phase 0):
> `/home/filippaldo/Projects/frag/docs/superpowers/specs/2026-12-11-crew-orchestrator-design.md`.

**Goal:** prove or disprove the protocol facts the crew drivers rely on, per agent, with the
cheapest models and tiny prompts. Results decide the drivers of Phase 2b.

**Done when:** a capability table per agent names the chosen protocol and its fallbacks; S7 routes
at least 18 of 20 requests right; S8 recovers the "before" state of an edited file outside the
tracked set for Claude and Codex.

## Environment (strict)

- Spike folder: `/home/filippaldo/Work/frag-crew/spike/` (probe scripts, logs, raw output, temp frag
  dirs, cwd of every agent run). Agents run with their cwd inside it and must not edit anything
  outside it.
- frag itself: temporary `XDG_DATA_HOME` and `XDG_CONFIG_HOME` under the spike folder. Build frag
  from this worktree (`cargo build --offline`). Never run frag against the live store or config.
- Claude: `CLAUDE_CONFIG_DIR=/home/filippaldo/.local/share/frag/env/claude` (frag's own home). Never
  copy, move or print its credentials. Its spike sessions land there: use cwd
  `spike/cwd-claude/...` and list every Claude session id you create in the report.
- Codex: an overlay home `spike/homes/codex` with only `auth.json` symlinked to
  `/home/filippaldo/.local/share/frag/env/codex/auth.json`, its own `sessions/` and a minimal
  `config.toml`. Never copy or print the token.
- Agy: an overlay `HOME=spike/homes/agy`. Share only the auth file(s) of
  `/home/filippaldo/.local/share/frag/env/agy` by symlink, never copy or print them. If Agy cannot
  run that way, use the overlay layout of `prepare_workspace_launch` in `src/env.rs` and list the
  conversation ids you created.
- Never touch `~/.claude`, `~/.codex`, `~/.gemini`, `~/.agents`, `~/.config/frag`, the live
  `~/.local/share/frag/frag.db`, or any existing transcript or Agy DB.
- Cheapest models: Claude `claude-haiku-5-5` (low effort where it applies), Codex the cheapest
  model in frag's catalog (`src/adapters/codex.rs`) at low effort, Agy the cheapest in
  `src/adapters/agy/catalog.rs`. Budget: at most about 80 Claude, 40 Codex and 40 Agy turns.
- Fixtures for git: sanitize (home paths to `/home/user`, ids to placeholders, no tokens, no
  account data) and keep them small, in `tests/fixtures/crew/<agent>/`.
- No commits (the sandbox keeps `.git` read-only), no `cargo install`, no `cargo fmt`.

## Spikes

For each: what you ran (script in the spike folder), what happened (quote the decisive event
lines), verdict (works / partly / no) and the fallback. Read the agents' `--help` and protocol docs
first; do not guess flags.

- S1 Claude `-p --output-format stream-json --input-format stream-json`: two turns in one process
  in `auto`, `plan` and `ask` modes (`--permission-prompts host` or whatever exists: verify);
  interrupt; resume with `--resume` and a new model and effort; subagent events with
  `parent_tool_use_id`; the session file appears in the Claude home and frag's ingest (temp XDG)
  picks it up.
- S2 Codex `app-server` (v2): `thread/start` with developer instructions, an MCP server,
  workspace-write and approval policy never; `turn/start` with model, effort and `outputSchema`;
  `turn/steer`; `turn/interrupt`; `thread/resume` in a new process; a subagent through
  `codex exec`; the rollout is ingested by frag (temp XDG).
- S3 Agy: stream-json versus ACP for auto mode, cancel, model, effort, MCP servers, resume and
  ingest. Pick one and say why.
- S4 Two concurrent sessions of the same agent in one home (Claude, Codex); Claude and Codex in
  parallel. Any lock or state clash?
- S5 Resume headless a session first made by the native TUI. You cannot drive a TUI here: make a
  session with the plain non-JSON CLI (`claude -p "..."`, `codex exec`, Agy's equivalent), then
  resume it from the JSON protocol. Note what differs from a real TUI session.
- S6 Subagents: does Agy have them; how to limit subagents per role for each agent (Claude
  `--agents` or permission rules, Codex config, Agy config).
- S7 Coordinator routing: write a Coordinator prompt draft (spec §4, §5, §8) and 20 sample
  requests with the expected route (answer itself, run the Executor directly, plan first). Run
  each through Claude Haiku 5.5 with the crew tools described as tools (a stub MCP server that
  records calls is fine, see `/home/filippaldo/Work/frag-spike/mcp_stub.py` for an old example).
  Score it; iterate the prompt at most 3 times. Keep the final prompt and the table.
- S8 Change tracking: a Claude PreToolUse hook from a plugin dir in `-p` mode that sees each
  Edit or Write path before it happens; reverse-apply of Codex `fileChange` patches to get the
  "before" state; Agy edit events; the time of a snapshot (`git --git-dir=<store> --work-tree=/
  add` of the tracked roots) on a synthetic 20k-file folder in `/tmp`.
- S9 Questions: Claude `AskUserQuestion` in headless mode (what arrives, can the host answer?);
  Codex `item/tool/requestUserInput`; a role that calls a stub `crew_ask` tool and ends its turn,
  then gets the answer as its next turn.
- S10 Approvals during a run: each agent picks up a new permission mode from its next turn;
  Claude `set_permission_mode` control request inside a running stream-json turn; Codex
  `approvalPolicy` and `sandboxPolicy` on `turn/start`.

## Output

- `SPEC.md` section 8 (adapters): a short "Headless (crew)" part per agent with the verified
  facts and the capability table (protocol, resume, interrupt, steer, model and effort change,
  subagent events, file-change events, questions, approvals, permission-mode change).
- `tests/fixtures/crew/`: sanitized event samples the Phase 2b parsers will test against.
- `/home/filippaldo/Work/frag-crew/phase0-report.md`: per spike the verdict, evidence, fallback;
  the S7 table and final prompt; the list of agent sessions created in frag's homes; cost in
  turns per agent; open questions for the planner.
- `PROGRESS.md`: a dated entry (2026-12-11) "Crew Phase 0: spikes" with the verdicts in one line
  each.
