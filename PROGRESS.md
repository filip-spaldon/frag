# frag — progress log

Working autonomously per user instruction (2026-11-27): finish everything, use cheaper subagents
where it saves tokens, stop before the 5-hour usage limit and resume after reset.

Usage check: `jq .rate_limits /tmp/claude-statusline-last.json` (five_hour.used_percentage,
resets_at). Stop new work at ~85 %, write this file, schedule a one-shot CronCreate after reset.

## Scope of "done"

M0 spikes, M1 store/ingest/CLI, M2 TUI/launch/injection/seed, M3 transfer/MCP, plus `frag watch`.
Out of scope (future): herdr/tmux parallel sessions, more adapters.

## Status

- [x] M0 spikes (S1–S6, S8 passed; results in SPEC §21; S7 needs the MCP server, done in M3)
- [x] Foundation: Cargo crate, src/model.rs, src/config.rs, src/store.rs, src/adapters/mod.rs, main.rs CLI skeleton (4 tests pass)
- [x] M1 store, ingest, adapters (read), `frag index/ls/search/show` (cf5c8f3)
- [x] M2 launcher, per-launch injection, `frag render/new/resume(same agent)/rm/doctor/watch` (1bcb11e)
- [x] Shared-layer seed in ~/.config/frag (4b4d807 in that repo)
- [x] MCP server `frag mcp` (1bcb11e)
- [ ] M3 transfer orchestration, native writers, seeded mode, summaries, S7 (subagent running)
- [ ] TUI (after M3)
- [ ] Final verification and report

## Log

- 2026-11-27 22:40 Spikes done, foundation committed (00fa985, author Filip Spaldon, user asked
  for the whole project under their git). Shared layer seeded in ~/.config/frag and committed
  there (4b4d807). src/transfer.rs (selection algorithm, pure + tests) written, not yet wired in
  main.rs (M1 subagent owns main.rs/cli.rs/adapters until it finishes).
- Note: Claude CLI warned that the sign-in ends between 2026-12-02 and 2026-12-05 (`claude auth
  login` needed then) — tell the user.
- GitHub remote: not created (outward-facing); ask the user at the end.
