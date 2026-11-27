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
- [ ] M1 store, ingest, adapters (read), `frag index/ls/search/show`
- [ ] M2 TUI, launcher, per-launch injection, `frag render`, shared-layer seed in ~/.config/frag
- [ ] M3 transfer engine, native writers / seeded mode, MCP server, S7
- [ ] `frag watch`, `frag doctor`
- [ ] Final verification and report

## Log
