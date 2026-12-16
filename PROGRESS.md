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
- [x] M3 transfer orchestration, native writers, seeded mode, summaries, S7 (15c5681)
- [x] TUI, `resume --budget`, clean build (7136113); installed with `cargo install --path .`
- [x] Final verification: 68 tests, 0 warnings, `doctor --protected` unchanged (270 entries), TUI smoke on a pty

## Log

- 2026-11-27 22:40 Spikes done, foundation committed (00fa985, author Filip Spaldon, user asked
  for the whole project under their git). Shared layer seeded in ~/.config/frag and committed
  there (4b4d807). src/transfer.rs (selection algorithm, pure + tests) written, not yet wired in
  main.rs (M1 subagent owns main.rs/cli.rs/adapters until it finishes).
- Note: Claude CLI warned that the sign-in ends between 2026-12-02 and 2026-12-05 (`claude auth
  login` needed then) — tell the user.
- GitHub remote: not created (outward-facing); ask the user at the end.
- 2026-11-27 23:05 Done. Verified for real (cheap models): Claude->Codex and Codex->Claude native
  transfers, seeded transfers both ways (S7), LLM summary path with --budget 6000, MCP tools.
  Not exercised by an agent: an interactive launch from inside the TUI (needs a human at a TTY),
  `frag watch` and `rm --native` on real data.
- Test artifacts: sessions in ~/Work/frag-spike (Claude + Codex), and a test transfer appended a
  Codex segment to the frag session of the planning conversation (55911d82).
- Open: GitHub remotes for ~/Projects/frag and ~/.config/frag (ask the user); Claude sign-in
  expires 2026-12-02..05.
- 2026-11-28 Hidden sessions (user request: hide subagents and test sessions like "What is the
  capital of Slovakia", as done for the OpenCode import). `src/curation.rs` mirrors the rules of
  `~/opencode-work/session-import-pilot/revise_imports.py` (SPEC §13, Hidden sessions); TUI view
  `hidden`, `ls --all`, `search --all`, `reopen` shows one for good. Fixed: Claude plain-string
  user content was never classified, so IDE notices, `<task-notification>` and
  `<local-command-stdout>` counted as user turns. Schema v2 migration rebuilds items. After a
  code review: the copy rule confirms prompt-prefix pairs on the whole work (replies, tool calls),
  the migration runs once under BEGIN IMMEDIATE, the backup is 0600, only summaries of rebuilt
  sessions are dropped. Real store migrated (ca57ad9, backup `frag.db.v1-*.bak` in the data dir):
  59 of 231 sessions hidden (25 no-task, 20 one-shot, 8 subagent, 3 copy, 3 no-reply), 4.4 s
  once. The 6 frag-spike test sessions are archived. 74 tests.
- 2026-11-28 TUI redesign from the Claude Design canvas the user approved
  (claude.ai/code/artifact/22a3ddd3-00fb-4227-a886-c7bf54123af0): tabs with counts, rounded
  panes, clear column names (Session, Agent, Folder, Prompts, Dialog size, Last active; Hidden
  because in the hidden view), the agent column lists the agents (no chain arrow), search grouped
  by session, new detail and transfer layouts. Colors only from the ANSI palette, `NO_COLOR`
  aware (src/tui/theme.rs). Fixed: search opened the detail at turn + segment offset (the offset
  was added twice); the transfer preview counted turn 0 as a prompt. Checked against the real
  store with rendered screenshots (Tokyo Night and Solarized Light palettes) and a pty run.
  Solarized Light maps bright yellow/cyan to grays, so agent names are pale there.
- 2026-11-29 Codex transfers showed no history (user report): Codex 0.172 draws a resumed thread
  only from `event_msg` `item_completed` records, and the native write had only the
  `response_item`s the model reads. The writer now adds a UserMessage / AgentMessage item per
  message (SPEC §8.2); checked with `codex resume` in an isolated `CODEX_HOME` with a dummy
  provider (history shown; the old layout: empty screen). Also: search shows the newest matches,
  sessions by last activity, matches newest first; `enter` on a session in both agents asks where
  to continue and catches the other agent up through a transfer (SPEC §14, Continue); the new
  session folder is checked live (green / red) and a missing one can be created after a
  confirmation; transferred segments get the transfer time as start and last activity (a NULL
  time no longer turns into 0). 81 tests.
- 2026-11-29 TUI: sorting by columns (`s` next column, `S` reverse, arrow in the header); the key
  line, top line and list columns fit any width (least important first; `enter`, `?`, `q`
  stay). Model picker lists all models newest first with strength, purpose and window (Codex
  from `models_cache.json`, Claude from aliases plus Claude Code's `additionalModelOptionsCache`,
  alias versions from transcripts); effort is a colored slider over the efforts the chosen model
  supports (Codex models now offer `low` … `ultra`; `minimal` is gone from 0.172 models).
  86 tests; checked in tmux on the real store at 50 to 140 columns.
- 2026-11-29 Sort arrow fixes (user report: no arrow on Last active, the Prompts name shifted and
  got cut): every column keeps room for the arrow (after the name, before it in number columns),
  a narrow screen never drops the sorted column; `? Keys` only at the top right, on every width.
- 2026-11-29 Transfer progress (design approved on the canvas, row "Transfer progress"):
  `transfer_run` split into `prepare_transfer` (index, plan, summary, handoff; reports events;
  cancellable; writes nothing) and `launch_prepared`; the TUI runs the preparation on a thread
  with its own store connection (`Ctx::reopen`) and shows steps, a thick bar with a sheen, then
  Ready; `enter` writes and launches. Claude summaries stream (`stream-json`, partial
  messages) so the bar follows the tokens. Checked live on the real store with a haiku summary
  (1 363 tokens, 18 s); nothing was written into agent folders before `enter`. 92 tests.

- 2026-11-29 Fixes from the Codex review (gpt-6.2-sol, max effort, security included; the user
  approved the serious and medium findings). Security: summaries run without tools (Claude
  `--safe-mode --tools "" --strict-mcp-config --disable-slash-commands`, checked live: tools [],
  MCP []; Codex read-only, no user config, shell/connectors/web search off, checked live), in
  their own process group (cancel, timeout and exit kill helpers; bounded output); native ids
  must be UUIDs at ingest and launch; native writes 0600; `history_transfer` bound to its own
  session; MCP search skips reasoning, every reply hard-capped, checked arithmetic; `frag show`
  escapes control characters; `trash_native` moves only the confirmed list; restore keeps files
  whose path is taken (data loss before: the trash dir was removed with them); purge removes the
  seeded pages. Correctness: esc wins over a queued Ready, a crashed job fails (worker panics no
  longer touch the terminal), an empty Continue picker cannot panic, Continue indexes first and
  rechecks on enter, a resumed segment moves to the end only after it continued, a prepared
  transfer is rechecked before writing, esc works while indexing, a transferred segment keeps
  its effort; narrow dialogs: model rows fit, compact effort slider, progress keeps the bar,
  state and keys. Not done (low, needs local file access): symlink-safe moves and writes,
  relative PATH, counter overflow, bounded transcript reads, developer_instructions merge,
  doctor with CODEX_HOME. Also: Continue rows fit narrow screens, the transfer dialog keeps its
  fields on short ones (the preview gives way), and the summary group is killed before its
  leader is reaped (code-reviewer: the group id could otherwise be reused). Checked live at
  60x16 on the real store: a haiku summary through the locked-down command (2 154 tokens,
  24.5 s), nothing written before enter, no process left. 104 tests.
- 2026-11-29 Dialog only (user request): the TUI search and `frag search` match user messages and
  agent replies only (no tool calls, outputs, reasoning); MCP `history_search` keeps tool calls
  and outputs for agents, still without reasoning. Transfers leave tool calls out of the history
  (a real transfer had 428 `[t7 mcp__opencode__shell] …` lines, half of the agent text); the
  plan budgets the dialog alone, the header and MCP texts point to `history_show` for tool
  calls. Checked with the real store: `search restore` went from 19 tool + 12 reasoning hits
  among 50 to 49 agent + 1 user. 105 tests. Transfers made earlier keep their markers (frag
  never edits a written session).
- 2026-11-29 Settings modal (`,`): tabs for instructions, skills, subagents, memory, MCP and
  config; enter edits in $EDITOR, 1/2 scope per agent (toml_edit keeps comments), y y copies an
  agent's own MCP server into the shared `mcp.toml`. Shared MCP servers are injected per launch
  for both agents (own server of the same name wins); subagents reach Codex as a catalog in its
  instructions. Copying keeps env and header values out of git (`mcp.local.toml`, 0600,
  `.gitignore`). SSE survives the copy, and an agent's own server wins even when turned off.
  Claude's project `.mcp.json` counts. A broken `mcp.toml` shows as a row and fails a launch.
  Checked in tmux on the real config (read only). An accidental `cargo fmt` of the whole crate
  was undone: the features were applied again on the unformatted files. 109 tests.
- 2026-11-29 frag's own agent homes (user request): frag-launched agents run with
  `CLAUDE_CONFIG_DIR` / `CODEX_HOME` in `~/.local/share/frag/env`, synced from the shared layer
  at every launch (settings with changes taken back, skills as links, Claude agents as copies,
  Codex AGENTS.md and config.toml); the Claude plugin and Codex `-c developer_instructions` are
  gone. `frag setup` (also on first TUI start) chooses agents and copies from the originals;
  `frag login`. Found on the way: Claude ignores symlinked agent files, so frag's subagents never
  reached Claude before. Migrated the real setup with `frag setup --copy all --yes` (frag.db
  backed up to frag.db.bak-2026-11-29): 304 transcripts copied (reflink), 252 indexed sessions
  point to the copies, 3 point to files deleted earlier. Both homes need one login. 112 tests.
- 2026-11-29 Plugins in frag's homes (user request): `frag setup` copies Claude's plugin store
  (paths pointed at the copy, same plugins enabled) and Codex's plugins and hooks. Sync: Claude
  gets no shared copy of what its plugins bring; Codex links the plugins' skills live and lists
  their agents; a skill an agent installs itself in its frag home becomes shared. Settings has
  a Plugins tab that marks commands, hooks, LSP and MCP as unsupported in Codex, and Codex's
  plugins as unsupported in Claude. Migrated: frag's Claude has 7 plugins and 14 shared skills;
  Codex has 53 skills, 38 of them live from Claude's plugins. 113 tests.
- 2026-11-29 `frag login` without an agent: list with login state, pick one or all. `frag claude` / `frag codex`: new frag session here, or the agent itself in frag's home with the given arguments.
- 2026-11-29 A launch where nothing was said reports "nothing was said, so no session was kept" instead of an error (Codex writes its transcript with the first prompt). frag's Claude gets the user's custom themes (Omarchy) through `claude/themes/` links.
- 2026-11-29 `[agents.claude] allow_bypass_permissions`: frag's Claude offers bypass permissions in the shift+tab cycle (`--allow-dangerously-skip-permissions`); on in the user's config.
- 2026-11-29 Stale continuation fixed (user report: after `frag setup --copy sessions` the TUI
  said Claude was current and opened an old transfer). Cause: "behind" counted prompts in
  segments after the agent's latest one, by chain position, so a copy brought up to date in
  place (position 0) never counted, and late replies never did. Now each transfer records what
  it held (`segments.covers`, schema v3, backfilled by time for earlier transfers); per agent
  the segment that misses the least is resumed only when it misses nothing (prompts or replies),
  otherwise it catches up. Same in `frag resume`, single-agent sessions with several segments,
  and the transfer dialog. Turns of segments now interleave by the time they began (session
  items, search, `history_show`), so a turn made in a fork no longer lands at the end; cached
  summaries are keyed by a fingerprint of their dialog. Checked on a copy of the real store in a
  mount namespace: v3 backfill, Claude resumes the newest transfer, Codex catches up with 64
  turns, the Codex turn of Nov 27 sits at t21. 121 tests.
- 2026-12-01 Google Antigravity CLI (`agy`) as third agent (Codex segment, commits 85f0939,
  b863ea2): adapter over Agy's per-conversation SQLite, own home `env/agy`, login, launch and
  resume, TUI pickers, native and seeded transfers, model catalog from `agy models` with
  efforts as the slider. Verified with Agy 1.5.21 in an isolated profile. 132 tests.
- 2026-12-01 Agy review follow-up: `frag setup --copy sessions` skips an Agy conversation it
  cannot copy (open in the user's Agy) instead of aborting the whole copy; the frag MCP serves
  unscoped history in `frag agy <args>` (no tracked session); `frag doctor` lists the user's
  `~/.gemini` rules, config and settings as protected and shows frag's Agy home (rules,
  skills, subagents, MCP servers). Agy settings imported into `agy/settings.json`. Open:
  plain `frag resume` keeps a seeded Agy segment (TUI upgrades it to native); a model listed
  in `agents.agy.models` but absent from the catalog has no efforts; Agy login and the first
  real transfer still need the user.
- 2026-12-01 Codex `<subagent_notification>` results counted as user prompts (also in a
  Claude session that received them through a transfer). Now injected noise for both agents;
  the two affected segments of session 55911d822ad0 were re-ingested (DB backed up first). 132 tests.
- 2026-12-01 Session folders follow the latest active segment in the list, folder filters and
  transfers. Claude ingest recognizes a successful `/cd` during both incremental and full reads.
  Transferred segments' generated titles no longer replace the logical session title. Explicit
  Claude renames and titles set in frag keep their existing behavior. Verified the folder of
  session 55911d822ad0 on an isolated copy of the real index. Store upgrade v5 re-reads
  Claude metadata while preserving indexed items and transfer offsets. 134 tests.
- 2026-12-01 The TUI session list uses colored `CL`, `CX` and `AG` agent codes. All
  three fit in eight columns, including when sorting by Agent. Search and detail keep the
  full names. 135 tests.
- 2026-12-01 The TUI session list gives Folder up to 48 columns and keeps it visible ahead of
  optional totals and Agent on narrow screens. The numeric headers are Turns and Tokens,
  with compact right-aligned values. 135 tests.

- 2026-12-01 All agents remember the last model and effort: defaults come from the agent's
  most recently active segment (frag picks and native /model changes both land there).
  `default_model` / `default_effort` in config.toml pin instead. Replaces the Codex-only
  config write-back. Picker maps transcript ids (`claude-opus-5-5`, `gemini-x-low`) to its
  entries. Resume reuses the segment's own model and effort instead of the agent home's
  settings (frag Claude home has `sonnet`/`high`). 137 tests; clippy 14.
- 2026-12-01 `/model` and `/effort` count at once, before the next prompt: Claude's
  `<local-command-stdout>Set model to ...` / `Set effort level to ...` and Codex's
  `thread_settings_applied` update the segment's model and effort. Agy not covered. 138 tests.
- 2026-12-01 Codex `/model` in a session left without a prompt (no rollout is written) now
  counts: frag's Codex home config.toml wins when it changed after the last Codex segment.
  Home file sync skips unchanged writes so the mtime means a real change. 139 tests.
- 2026-12-01 Agy keeps its own settings changes: with a shared `agy/settings.json`, keys Agy
  changed since the last render go back to the shared file (as for Claude) instead of being
  overwritten. Its saved `/model` label maps to the model id and effort and wins over the last
  Agy segment when newer. 140 tests.
- 2026-12-02 Hardening, bug fixes, and transfer simplification:
  - Agy `settings.json` sync/write-back restricted to 5 portable keys (`model`, `effort`,
    `theme`, `pickerGrouping`, `queuedMessages`), keeping local keys (e.g. `trustedWorkspaces`)
    inside `env/agy` and out of git-tracked config.
  - Fixed Agy rewind `covers` lowering (`items.ord` instead of global `items.id`), Claude
    `is_attachment_line` false positives, `wrap_line` zero-width infinite loop, and `.stamp`
    write order in `render.rs`.
  - Security & reliability: `IMMEDIATE` SQLite transactions and `0600` DB creation, `model` /
    `effort` flag validation, `0600` temp file for Claude `--mcp-config`, TOML quoting for
    non-bare Codex MCP names, `trash_native` containment inside frag homes, MCP trashed-session
    rejection, symlink-safe `copy_plugins`, atomic `copy_sessions`, `mcp.local.toml` preview
    redaction, TUI control-char sanitization, and `Ctrl`/`Alt` modifier guard in list/detail.
  - Transfer dialog simplified: removed model/effort pickers (uses target's remembered/default
    model and effort) and dropped `auto` mode from UI (`native` | `seeded`, `"auto"` still
    accepted in config/CLI as `"native"`). Unified continuation check in `decide_continuation`.
  - Resolved all 14 baseline clippy warnings (now 0). 146 tests.
- 2026-12-02 Review follow-up fixes:
  - `setup::copy_plugins`: copy real directory contents into a fresh directory and verify
    containment under `claude_root()` so a symlinked `~/.claude/plugins` (or `~/.codex/plugins`)
    never writes back into the user's directory.
  - Early `model`/`effort` validation via `adapters::validate_model_effort` in `cli::new_spec`,
    `cli::resume`, `transfer_run::{plan,prepare_transfer,launch_prepared}`, and `launch::launch`,
    before placeholder sessions, indexing, summaries, or native writes.
  - Shared `env::AGY_PORTABLE_KEYS` between `env.rs` and `setup.rs`; documented the allowlist and
    updated `SPEC.md` for `0600` Claude `--mcp-config`, transfer dialog fields, `decide_continuation`,
    and removed the dangling `transfer.mode` fragment.
  - Relaxed `valid_model` to allow `@` and `+` (still rejects empty, >128 bytes, leading `-`,
    control/whitespace chars); Codex skips non-bare MCP names with a warning instead of TOML-quoting;
    cleaned up `is_attachment_line` and strengthened its regression test; preserved `Line::alignment`
    in `wrap_line`; switched `transfer_run` transactions to `store.immediate_tx()`; swept stale
    unlocked `generated/claude/mcp-*.json` files (>24h) on Claude launch and `render` while holding
    an exclusive `flock` on active launches. 150 tests.
- 2026-12-02 Titles, binary path and review leftovers:
  - Codex sessions started with `frag codex` stayed untitled: the first read came before the first
    prompt and later incremental reads never set a title. Ingest now titles an untitled segment
    from the first prompt of a later read, and `fill_missing_titles` repairs native segments left
    untitled. Codex renames (`session_index.jsonl` `thread_name`) become the title.
  - `launch::frag_exe` strips ` (deleted)` from `current_exe()`: a TUI running across
    `cargo install` launched agents with a dead frag MCP command.
  - Claude `context_window` maps full ids (`claude-opus-5-5`) to the family alias in
    `context_windows`; transfers into Opus got a 200k window instead of 1M.
  - `history_transfer` rejects trashed sessions; transfers fall back to the model's default effort
    when the remembered one is not supported; the transfer dialog says "Resume" when the target is
    up to date; `copy_plugins` refuses overlapping Claude homes; unit tests ignore `CODEX_HOME`.
    153 tests, clippy 0.
- 2026-12-03 Release v0.2.0 (version bump, GitHub release with Linux x86_64 binary).
- 2026-12-04 Per-session model isolation for Agy (and launch fallback for all agents):
  - Every Agy launch (new and resumed) now passes its own `--log-file` and pins `--model` when
    known, so switching `/model` in one Agy window does not leak into other running or resumed
    sessions via the shared `settings.json`.
  - `adapters::agy::selected_model` reads the last `Propagating selected model override` label
    from each launch's log on poll and exit and records `(model, effort)` on that segment;
    segments of any agent without a recorded model fall back to their launch `(model, effort)`.
    155 tests, clippy 0.
- 2026-12-04 tmux tab title while running an interactive agent:
  - `launch::TmuxWindow` renames the current tmux window (`-t $TMUX_PANE`) to `frag: <title>`
    (title capped at 24 chars with `…`, sanitized), updates it on the 5 s poll when a session
    gains or changes its title, and restores `automatic-rename on` (or the user's manual window
    name) on exit. 156 tests, clippy 0.
- 2026-12-04 Memory system upgrade (two-tier Markdown wiki + local episodes, MCP tools, auto-capture, optional local embeddings):
  - Core memory engine (`src/memory/{mod,frontmatter,privacy,embed,index,capture}.rs`) and Store
    Schema v6 (`memory_pages`, `memory_tags`, `memory_projects`, `memory_links`,
    `memory_access_log`, `memory_capture`, `memory_fts` with `porter unicode61` + diacritic
    folding). Supports curated git-tracked Markdown in `~/.config/frag/memory/` (default
    `pinned: true`) and local episodes in `~/.local/share/frag/memory/episodes/` (`0700`, outside
    git, default `pinned: false`), lossless YAML frontmatter updates, backward compatibility with
    existing notes, `[[wikilinks]]` 1-hop expansion, salience/time decay (`half_life_days = 45`,
    `cold_threshold = 0.20`, `hard_delete_after_days = 180`), and secret redaction via
    `memory::privacy::Scrubber`.
  - Hybrid search & optional local OpenAI-compatible `/v1/embeddings` client (`src/memory/embed.rs`
    over `std::net::TcpStream` for Ollama `:11434` / LM Studio `:1234`, loopback-only by default,
    silent FTS5 fallback when unavailable).
  - CLI `frag memory {search|ls|show|capture|consolidate|sweep|reindex|stats}` and MCP tools
    (`memory_query`, `memory_read`, `memory_write`, `memory_feedback`), all output-capped and
    auto-scoped from `FRAG_CWD` / `FRAG_AGENT`.
  - Hookless automatic capture: deterministic zero-LLM episode capture on interactive agent exit
    and `frag watch` 5m idle, plus detached background LLM extraction (`llm_extract = "auto"`,
    `min_llm_turns = 4`) via hardened `summary::run_prompt` and per-session `flock`.
  - TUI Settings Memory tab (`f` filter `curated|all|stale`, `p` pin, `P` promote episode to git
    memory, `x` archive/restore, metadata/links preview without access logging) and `frag setup`
    onboarding (auto-capture prompt, 300ms silent local Ollama/LM Studio probe, initial
    `memory::index::sync`).
  - Code review hardening across `embed.rs` (loopback DNS/IP checks, redirect/chunk-trailer caps,
    wall-clock deadlines), `privacy.rs`, `capture.rs` (dry-run/apply sweep parity, symlink-safe
    episode cleanup, per-session `flock`), and `index.rs`. 220 tests, clippy 0.
- 2026-12-04 Release v0.5.0 (version bump, GitHub release with Linux x86_64 binary).
- 2026-12-04 Simplified New session dialog and session rename:
  - Removed `ModelPick`, model list, and effort slider from TUI `NewForm` (now 3 fields: Agent,
    Folder, Title, width 76); `Pending::New` delegates to `cli::new_spec(..., None, None, ...)`
    so the agent uses its remembered/default model and effort (CLI `--model`/`--effort` intact).
    Cleaned up unused UI/model-picker helpers (`theme::effort`, `theme::effort_pill`,
    `Store::seen_models`, `adapters::resolve_aliases`, `agy::catalog::pin`).
  - Added session rename in store (`Store::rename_session`, sets `named=1` without touching native
    transcripts), CLI (`frag rename <session> <title...>`), and TUI (`e` in list and detail views
    -> `Dialog::Rename`, `ctrl+u` clears, `enter` saves). 221 tests, clippy 0.
- 2026-12-04 Alternate-screen PTY relay for TUI-launched agents (`src/pty.rs`):
  - TUI agent launches stay inside frag's alternate screen via a pure-`libc` PTY proxy with
    `SIGWINCH` forwarding and `AltScreenFilter` neutralizing `1049`/`1047`/`47` toggles, so exiting
    an agent transitions directly back into frag (`syncing session…`) with zero shell flash and
    quitting frag leaves zero agent resume banners in the main terminal.
  - `capture_session_zero_llm` switched to `index::sync_local` so agent exit never blocks on local
    Ollama HTTP embeddings. Verified end-to-end in tmux with a mock fullscreen agent. 230 tests,
    clippy 0.
- 2026-12-05 Release v0.5.5 (version bump, GitHub release with Linux x86_64 binary).
- 2026-12-06 Standalone Usage window & customizable keybindings:
  - Added `src/usage.rs`, `Store::agent_usage_stats`, and `frag usage [agent] [--cached] [--json]`
    CLI: fetches live quotas directly from frag's isolated agent homes (`env/claude` OAuth API,
    `env/codex` `app-server` RPC, `env/agy` `agy -p /usage`) with atomic cache
    (`~/.local/share/frag/usage-cache.json`) + instant offline `frag.db` stats (today/7d/all-time
    tokens, sessions, prompts, 7-day chart/sparkline, top models).
  - Added TUI `Dialog::Usage` (`u` by default) with `Overview` + per-agent tabs, async background
    refresh spinner, and responsive wide/compact layouts (`120x30`, `60x16`, `160x8`).
  - Added `[keys]` in `src/config.rs` (`KeysCfg`, `KeyAction`, conflict detection, `ctrl+`/`alt+`/
    named keys) and Settings `Keys` tab (`enter` interactive key capture, `x` reset to default,
    saved via `toml_edit` to `config.toml`), wired into main list dispatch, footer hints, and
    `Dialog::Help`. 236 tests, clippy 0.
- 2026-12-06 Release v0.6.0 (version bump, GitHub release with Linux x86_64 binary).
- 2026-12-07 macOS support & multi-platform CI/release workflows:
  - Fixed `libc::openpty` pointer mutability on macOS/BSD (`*mut termios` / `*mut winsize`) and
    portable `TIOCGWINSZ`/`TIOCSWINSZ` casts in `src/pty.rs`.
  - Replaced Linux-only `/proc/{pid}/stat` check in `summary::tests::cancel_kills_grandchild` with a
    portable `ps -o state=` fallback on non-Linux.
  - Added macOS login Keychain fallback (`Claude Code-credentials-<sha256(CLAUDE_CONFIG_DIR)[..8]>`,
    plain JSON + hex-decoded output) in `src/usage.rs` while preserving frag's strict isolation.
  - Added `.github/workflows/ci.yml` (`ubuntu-latest`, `macos-latest`) and `.github/workflows/release.yml`
    (`x86_64-linux`, `aarch64-macos`, `x86_64-macos`). 237 tests, clippy 0.
- 2026-12-07 Release v0.7.0-beta.1 (macOS support beta; Linux x86_64 + macOS arm64/x86_64 binaries).
- 2026-12-08 Team Workspaces (`frag-privacy`, `frag-server`, workspace sync/publish/sessions, TUI):
  - Added Cargo workspace crates `crates/frag-privacy` (dual-gate secret firewall with `Strict`/
    `Redact` policies, entropy + custom regex scanning, local path stripping) and
    `crates/frag-server` (Axum + PostgreSQL/`pgvector` HNSW + `tsvector` hub, `ro`/`rw`/`admin`
    RBAC, Gate 2 upload firewall + audit log, exclusive `rw` session locks, and embedded zero-CDN
    dark/light Admin Web UI at `/admin`).
  - Added Store v7 migration (`workspace`/`author`/`confirmations`/`remote_version`/`verified_at` on
    `memory_pages`, `memory_topics`, `shared_sessions_cache`), `src/workspace.rs` client, CLI
    `frag workspace {ls|join|sync|rm}`, `frag memory {publish|topics|topic}`, `frag session
    {share|ls|pull|lock|unlock|push}`, `frag server init`, and MCP `memory_topic` /
    `workspace_sessions` / `workspace_session_read`.
  - Integrated Team Workspaces into TUI `Settings -> Memory`: `MemoryFilter::Team` (`team` filter
    with `[ws:<workspace>]` / `[RULE]` / `★` badges and read-only `frag.db` cache preview),
    `S` Publish modal (`Dialog::Publish` with workspace selector, topic input, live Gate 1 scan +
    `x` `--redact` toggle), `R` Sync shortcut, and updated `.github/workflows/ci.yml` to run
    `--workspace` tests and clippy. 298 workspace tests (253 `frag`, 36 `frag-privacy`, 9
    `frag-server`), clippy 0. Open: end-to-end Docker PostgreSQL/`pgvector` test against live
    `frag-server`.
- 2026-12-09 First-Class Team Workspaces & live collaboration (`feat/team-workspaces`):
  - Server & assets (`crates/frag-server`): upgraded stack to PostgreSQL 19 (`pgvector:pg19`),
    added `/v1/workspaces/{ws}/assets`, `/instructions`, and `/skills/{name}` endpoints, `ro`
    session owner update support, and the `Assets` tab (instructions & skills editor) in `/admin`.
  - Consolidated Store v7 (`sessions` workspace/sync columns `workspace`, `share_mode`,
    `remote_snap_id`, `remote_version`, `last_synced_item_id`, `sync_status`, `redact_on_push`
    with idempotent `consolidate_v7`), `KeyAction::{Workspace, Share}`, symlink-safe `0600`
    `quarantine/` directory, and workspace asset sync/CLI (`frag workspace {assets|instructions|
    skill}`, `frag new --workspace --share`, `frag ls --workspace`).
  - Hybrid per-launch isolation & live sync (`src/env.rs`, `src/launch.rs`, `src/mcp.rs`,
    `src/memory/{index,capture}.rs`): Claude keeps canonical `CLAUDE_CONFIG_DIR` + `--plugin-dir`
    for macOS Keychain compatibility while Codex/Agy get per-workspace `CODEX_HOME`/`HOME` overlays;
    `LiveSyncWorker` debounces turn pushes (20s/60s), auto-capture (30s), and activity-aware `rw`
    lock heartbeats (5m, idle cutoff 30m) with exit flush & unlock; MCP/capture route by active
    workspace.
  - First-Class Workspaces TUI (`src/tui/{app,ui,mod,tests}.rs`, `src/settings.rs`): process-local
    `w` workspace switcher & responsive `[Personal]` `[<ws>]` pills (never mutating `config.toml`),
    unified local + unpulled remote list (`SESSION`/`MODE`/`LOCK`/`AGENT`/`LAST ACTIVE`), `NewForm`
    `Sharing` field, `Enter` fast-forward/lock/`Dialog::Divergence`/`Dialog::PullRemote`/read-only
    remote preview (`f` private fork), `p` Share & Decision 2A `secret_blocked` recovery modal,
    Decision 1A workspace-isolated `/` search (with `[remote]` unpulled hits), `R` workspace sync,
    and Settings `Workspaces` tab.
  - Whole-branch review hardening: `admin.html` error-safe asset load lock & audit filters, MCP
    `memory_query` personal+workspace merge & `memory_write` `redact` policy support, separate
    `memory_capture.{llm_last_turns,llm_last_item_id}` watermarks (consolidated into `v7`),
    `frag server init` PG 19 template, `frag session push --redact` SQLite sync & first-push
    recovery, `flock`-serialized asset materialization with 256 KiB cap, workspace-scoped TUI
    `Pick` (`m`), `403` force-unlock lease eviction, `Recovery` masked Gate 1 findings, conflict
    backoff, and `ContinueForm` cancel lock release. 361 workspace tests (301 `frag`, 37
    `frag-privacy`, 23 `frag-server`), clippy 0. Open: Copilot CLI Phase 5, optional Ollama
    semantic embeddings enablement.
- 2026-12-09 Single-window sessions. Personal and workspace sessions show `[open]` and
  reject concurrent Continue and Transfer. The workspace snapshot reservation protects the
  shared lease through pull, launch, sync, and cancellation. Lease cache edits serialize
  across processes. Verified 364 workspace tests, strict clippy, and two tmux windows with
  a mock agent at four terminal sizes.
- 2026-12-09 Background agents in the TUI (`src/bg.rs`, `src/detach.rs`, `src/tui/`):
  - Every TUI launch runs on its own thread in a host with its own PTY, `vt100` 0.18.1 virtual
    screen and reader. The detach key (`[keys] detach`, default `ctrl+]`, also `ctrl+\` or `ctrl+<letter>`; reserved `c h i j m`)
    keeps the agent running; several agents can run at once. Detach is recognized as the legacy
    byte, kitty `CSI cp;mods u` and xterm modifyOtherKeys `CSI 27;mods;cp ~`, and release events
    are swallowed. CLI launches are unchanged.
  - `enter` on a `[bg]` session reattaches: the saved virtual screen is painted at once, the
    agent's terminal modes are restored (mouse, bracketed paste, focus reporting, kitty keyboard
    flags) and `SIGWINCH` goes to the agent's process group. `[bg !]` marks a bell rung while
    detached. Transfer, delete, archive and pick are blocked on `[bg]` sessions.
  - Resize updates every running agent's PTY and virtual screen; the tmux title follows the
    attached agent. An agent that ends in the background is collected on the next tick and its
    exit sync runs on its own thread.
  - `q` / `ctrl+c` with background agents opens a stop dialog: `k` sends SIGTERM to each process
    group, SIGKILL after 3 s, waits for the exit sync, then quits; `n` / `esc` cancels; a second
    `ctrl+c` while stopping quits at once.
  - `src/pty.rs` no longer has `pty::run`; it keeps `AltScreenFilter` and helpers. SPEC §14 and
    §16 (PTY relay) updated.
  - Review fixes: the TUI keeps drawing while an agent starts ("starting <agent>…", `esc` leaves
    it in the background) and while its exit sync runs; quit with a starting agent is bounded;
    a process-wide spawn lock keeps PTY fds out of concurrent children; detached agents get
    answers to DA1, DSR, CPR and the kitty `CSI ? u` query; the detach key is ignored inside a
    bracketed paste.
  - Default detach key is now `ctrl+]` (`ctrl+\` and `ctrl+<letter>` selectable; Settings capture maps legacy ctrl+5/ctrl+4). 337 tests, clippy 0. `ctrl+b` was the first default; it collides with tmux prefix
    C-b and Claude Code's own `ctrl+b`, so the default is `ctrl+]`. Open: `workspace_sync_and_divergence_and_share_submit_round_trip` and
    `extract_session_llm_skips_when_session_lock_held` are flaky under parallel load (also on
    the previous commit).
  - Stop key `k` (`KeyAction::Stop`, `stop`): on a `[bg]` row or its detail screen opens `Dialog::StopAgent` (`y`/`enter` stops, `n`/`esc` cancels); `SIGTERM`, `SIGKILL` after 3 s from `tick`, row shows `[bg …]`, a second press kills at once; elsewhere `k` still moves up/scrolls. 340 tests, clippy 0.
  - Narrow header: the background count shortens to `N bg` before workspace pills or view tabs
    are dropped (Personal view no longer loses the workspace pills).
  - The `ctrl+]` hint left the footer (Help only). The header names where background agents run
    when they are outside the current workspace: `2 in background (Personal)`,
    `3 in background (1 here, 2 Personal)`; short form `N bg`.
  - `[bg !]` now also comes from desktop notifications (OSC 9 except 9;4 progress, OSC 777
    `notify`, OSC 99) and from an agent that went quiet for 5 s after working while detached.
    On detach frag sends focus-out (`CSI O`) to agents with focus reporting and focus-in on
    reattach, so Codex (`notification_condition = unfocused`) notifies when its turn ends.
  - 344 tests, clippy 0. Tests read the inherited `FRAG_SESSION_ID` / `FRAG_CWD` / `FRAG_AGENT`
    (set when the test run itself happens inside a frag-launched agent) and then fail; run them
    with those unset. Also flaky under parallel load, unrelated to this change:
    `active_session_lock_blocks_second_acquire_and_releases_on_drop` (a concurrently forked test
    child may briefly share the lock's open file description).
  - UI text says `bg` everywhere instead of "in (the) background": header `2 bg (Personal)`,
    `3 bg (1 here, 2 Personal)`, messages such as `<title> is running in bg — enter on [bg] to
    return`, `esc leaves it in bg`, Help `send it to bg`. 344 tests, clippy 0. Seen once: the
    memory/MCP tests that resolve a project under a temp home failed (`"tmp"` instead of
    `"work"`) while `/tmp/.git` existed; they passed on the next runs.
- 2026-12-10 frag tools block. In session 3356f6db Codex answered "what did we change" by
  grepping configs, backups and memory files, and used `history_search` only when told to.
  Every agent's rendered instructions now end with a built-in block (`render::FRAG_TOOLS`,
  ~90 tokens): earlier work -> `history_search` (`all_sessions=true`) + `history_show` before
  grepping files; facts -> `memory_query` first; `origin_session` -> `history_show`. The MCP
  `initialize` instructions say when to use the tools instead of only listing them. The user's
  `AGENTS.md` lost its now duplicate rule 8 and rule 7 starts with `memory_query`. 344 tests.
- 2026-12-10 Side questions (`/btw`, `/side`) belong to their session (plan
  `docs/superpowers/plans/2026-12-10-side-questions.md`; native samples in
  `~/Work/side-questions/`):
  - Store v8 (`side_questions` + index + `side_fts`, purely additive; purge deletes a session's
    side questions). A pre-consolidation v7 store still gets its v7 columns on the way to v8.
  - Parse: `SegmentMeta.side_of` (parent native id) and `ParseOutput.side` (`SideQa`). Ingest
    upserts the rows under the parent segment, keeps offset 0 for the side file and creates no
    segment or session. Rows stay when the native file is gone; re-reading fills the answer.
  - Codex `/side`: `thread_source: "tui_side_chat"` + `forked_from_id`; Q/A after the
    `Side conversation boundary.` message; discover also walks `archived_sessions/` (side chats
    only, read from the first line); `identify_new` skips side chats.
  - Agy `/btw`: `trajectory_type` 22 or the `side_question_boundary` step; parent from
    `parent_references` field 6; only steps after the boundary. While an Agy launch runs (TUI and
    CLI) an `AgySideWatcher` thread with its own store connection reads changed side databases
    every 2 s (read-only) and once more at exit, before the exit ingest.
  - Claude `/btw`: questions from frag's Claude home `history.jsonl` (incremental offset, on every
    index run and Claude launch poll), answer NULL.
  - MCP: `history_show` prints `tN btw user:` / `tN btw agent:` after the turn they were asked
    in (inside the cap); `history_search` also matches side questions (`tN btw:`, same scoping,
    at most half the limit when both kinds fill it). TUI detail shows them in place with a `btw`
    label (`theme::side`). Transfers and workspace pushes leave them out (`session_items`
    unchanged).
  - Migration checked on a copy of the live store (temporary `XDG_DATA_HOME`): v7 to v8, backup
    written, sessions 331, segments 371, items 27452, summaries 2, launches 230, ingest_state 444,
    memory_pages 265 unchanged, integrity ok. Indexing the native samples there gave 5 side rows
    (2 Claude, 2 Codex, 1 Agy) and 3 sessions, none for a side thread. TUI detail checked in tmux
    at 160x8, 120x30, 60x16, 50x30.
  - Review fixes: defer indexing Agy conversations with incomplete trajectory metadata, hide
    previously indexed side copies, require the Codex boundary, cache archive header checks,
    read Codex workspace archives, and clean up side rows on segment deletion. MCP detail
    shows side questions from the active workspace. Agy classification and chat reads share one
    SQLite snapshot, incomplete reads leave the index untouched, and v7 Codex cursors are reset
    to classify legacy side rollouts. Stale reads cannot replace newer answers and a purge
    prevents reimport from the native archive.
  - 417 workspace tests, strict Clippy clean. The v7 to v8 migration and legacy Agy repair
    preserved session, segment, item and memory counts on a fresh copy.
  - Open: Claude does not persist side answers. Agy capture needs the watcher or an index run
    before the overlay closes. TUI search (`/`) does not search side questions yet.
- 2026-12-11 Release v0.8.0 (team workspaces with frag-server, background agents, agent side questions; Linux x86_64 + macOS arm64/x86_64 binaries).
- 2026-12-11 Crew Phase 1: session transfer removed.
  - Removed transfer planning, seeded delivery, preview and progress, CLI flags, the MCP tool
    and transfer settings. Continue and `frag resume` open the last native segment.
  - Old multi-agent history, Detail labels, workspace native writes and SQLite schema v8 remain.
    New workspace imports use the native origin and the imported prefix. Detail labels them
    “workspace import”. Help describes last-segment Continue and bg reattachment.
  - Memory capture and consolidation share the prompt runner in `src/llm.rs`. If a command
    is unset in `[memory]`, the corresponding legacy `[transfer]` command still applies,
    including empty arrays. Doctor tells users where to move each old key.
  - 338 frag tests pass, including command exhaustion and typed cancellation at the runner
    boundary. Offline build and strict all-targets Clippy pass.
  - Open: Crew implementation is a later phase.
- 2026-12-11 Crew Phase 0 and 2a: protocol spikes and the crew core on a mock driver.
  - Phase 0: Claude stream-json, Codex app-server v2 and Agy ACP probed in disposable homes;
    sanitized frames in `tests/fixtures/crew/`, results in SPEC 8.4.
  - Phase 2a: schema v9, `[crew]` config and presets, model, `Driver` trait with `MockDriver`,
    engine (routing, plan, test and review loop, try limit, questions, approvals, budgets,
    follow-up turn, resume), change tracking (snapshots, git, off), crew MCP tools, prompts,
    `frag crew new|show|log`. SPEC 16.x.
  - Review fixes: snapshot undo refuses files a task snapshot could not hold and stages every
    restore before it renames; files added by `before_edit` keep their live bytes; git branch
    switches and merges never overwrite ignored files; crew MCP tool lists follow the role's
    access, `memory_write` only for the Executor, no team workspace tools, binding needs both
    variables and a running crew. A read-only role's edit fails on access before any task check.
  - v8 to v9 migration checked on a copy of the live store: backup `frag.db.v8-*.bak` (0600),
    sessions 359, segments 407, items 28486 unchanged, integrity ok. CLI smoke test with a mock
    script in a temp home: task accepted, show, log, undo.
  - Second review: a conflicted git revert is aborted; a failed undo rename removes the staged
    files and names what was restored; a failed capture after undo drops the half-made undo task;
    a crew role session trashed on its own stays trashed when the crew comes back. A deleted file
    restored by undo gets 0600 (0700 executable), never wider.
  - 361 frag tests pass (twice), offline build and strict all-targets Clippy clean.
  - Open: real drivers (Phase 2b), Coordinator routing score (S7), live edit capture for Claude
    hooks and Agy, console TUI (Phase 3). Git mode commits every untracked file the Executor
    creates (`add -A`), including a `.env` that `.gitignore` does not cover.
- 2026-12-12 Crew Phase 2b task 4: Claude stream-json driver registered. Private launch
  files, live controls, permission cards, and recorded protocol tests. Offline build,
  404 tests and strict Clippy pass. Authenticated protocol checks remain for task 10.
- 2026-12-12 Crew Phase 2b task 5: Codex app-server driver registered. Fresh threads,
  turn controls, usage, tool and file events, and recorded protocol tests. Offline build,
  406 tests and strict Clippy pass. Authenticated protocol checks remain for task 10.
- 2026-12-12 Crew Phase 2b task 6: Antigravity ACP driver registered. Verified selectors,
  streamed tool and text events, cancel and permissions, and recorded protocol tests. Offline
  build, 408 tests and strict Clippy pass. Authenticated protocol checks remain for task 10.
- 2026-12-12 Crew Phase 2b task 7: Claude pre-edit hook, Codex patch preimages and no-undo
  reporting for uncovered edit events. MCP connections retain their active driver binding
  across turns. Offline build, 414 tests and strict Clippy pass. Fake Claude CLI smoke
  exercised MCP across turns, hook acknowledgement, snapshot undo and launch-file cleanup.
  Authenticated edit and permission checks remain for task 10.
- 2026-12-12 Crew Phase 2b tasks 10–11: 60 authenticated turns in disposable homes.
  Claude snapshots passed through Tester and Reviewer with history and undo. Claude
  outside-root hook and undo, second-process question answers, and ask → bypass → ask
  respawns with a host permission grant were observed. Codex captured an outside-root
  preimage. Antigravity reported a tracked edit through ACP, with the crew handoff open.
  Git commit/discard and seeded restart passed with fixture drivers. Authenticated Git
  completion and restart remain open. Phase 0 routing scored 4/20 on the original prompt.
  Fixed snapshots at Git roots, Claude MCP availability for read-only roles, Coordinator
  dispatch instructions, message delta folding, and stop/pause during handoff drain.
  Offline build, 417 tests, strict all-targets Clippy and diff checks pass.
- 2026-12-12 Crew Phase 2b round 2. Hardened driver-bound MCP, snapshot patch
  round trips and deletion modes, native permission cancellation, immediate hook
  transactions, and interruptible live controls. Refreshed Coordinator cards and
  clarified Executor handoffs. In 36 additional authenticated turns, S7 scored
  19/20, Codex completed and undid an outside-root edit, S2 committed and discarded
  the crew branch, and S4 stopped at Edit approval and resumed with the original
  marker from the seed. Agy reached the correct MCP call and exposed an ACP approval
  denial. Scoped approval passed a protocol fixture and awaits an authenticated
  handoff. Offline build, 425 tests, strict all-targets Clippy and diff checks pass.
- 2026-12-12 Crew Phase 3 (console TUI, tasks 1-13). The TUI hosts crews on threads of its own
  process: List State column (waits first), New session dialog with presets, the console (Chat,
  Plan, Diff, Roles, input with `@role` and slash commands), question and approval cards, Stop
  crew confirmation, quit guard, `[crew] notify` (default now false) and continue-as-crew
  (`enter` on a native session; native resume moved to `o`). tmux check at 160x8, 120x30, 60x16
  and 50x30 with a mock fixture (`tests/fixtures/crew/tmux-console.json`, script in
  `~/Work/frag-crew/phase3/tmux-check.sh`, captures in `captures/`): create, question card,
  role question, plan, diff, roles, list State, quit guard all readable. Fixed from the
  captures: redundant "via Coordinator" on the Coordinator's own question, input prompt
  `Answer` while a question card is open, duplicate card hint in the footer, task lines
  clipped in the sidebar (wrap, `try N` only after a retry), duplicated path in the Crew
  panel, a Roles tab that cut State off below 90 columns (compact rows), footer clipped at 50
  columns. Review fixes (12 findings, 2026-12-12): failed host start removes the new crew row;
  bounded join on quit (3 s pause + 2 s join, then detach); a diff error no longer freezes
  refresh; Allow is bound to the card id (any new card resets it, a fresh arrow press is needed);
  continue-as-crew history lives in `runtime.context` and reaches every new Coordinator
  process; host results found during start/submit are reported; a hosted inbox error pauses the
  crew; reload throttled to 250 ms and the list reloads only while shown; input wraps and
  follows the cursor; preset save asks before overwriting and keeps role subagents
  (`agent:model:effort:name,name`); drafts kept per crew; plan scroll clamped. Also: snapshot
  diff headers are relative to the tracked root (outside files marked) and the waiting role
  shows `waiting`. Offline build, 455 tests, strict all-targets Clippy pass, tmux re-check at the
  four sizes. Open: context percent unknown, shared workspace crews, authenticated live check of
  the console with real agents, restart the running TUI to pick up the new binary.
- 2026-12-12 Crew Phase 4 tasks 1-2 (rate limits, mid-session changes). `RateLimited` now stops
  only that role (`runtime.limits`/`limit_pause`, role status `rate limit`); other roles' queued
  work continues and the crew pauses when only limited roles have work. Auto resume at reset
  plus 30 s (`Engine::resume_if_due`, injectable clock `set_now`), no resume after a user
  pause/stop/resume/restart; unknown reset stays paused with a note; a hosted engine and
  `frag crew run` wait for the timer; the TUI hosts paused rate-limited crews on start;
  `Command::Release` lets a quit leave such a crew paused. List State shows `⏸ n/m rate limit
  14:05` (State column widens to the longest crew label), console header and footer name the role
  and `/agent` (which defaults to the limited role). Switching the agent of a limited role
  resumes the crew. Task 2: turning an optional role off with queued work hands it to the
  Coordinator (event, turn and card decision); the old "outstanding assignment" refusal now
  covers only a running turn or open question. Tests: 470 (15 new: 12 engine, 3 TUI), build and
  strict Clippy pass, tmux checks at the four sizes (`~/Work/frag-crew/phase4/tmux-ratelimit.sh`
  plus the phase 3 script). Open: real-agent reset times (Claude gives `resetsAt`, Codex and Agy
  none), live check in task 6.
- 2026-12-12 Crew Phase 4 tasks 3-5 (subagents per role, Settings Roles tab, team workspaces).
  Task 3: `RoleConfig::allows_subagent/toggle_subagent` (empty = all, `-` = none); the factory
  (`driver::role_subagents`) gives Claude only the allowed `agents/<name>.md` in its crew plugin
  (`hook::plugin`) and Codex/Agy only the allowed subagents in the role instructions
  (`render::codex_instructions_for`, `subagents_section`); Coordinator gets none; the setting
  applies at the role's next process. Console Roles tab `s` picker; Chat `f` also filters by
  subagent (nested lines already existed). Task 4: Settings `Roles` tab (default specs in
  `[crew.roles]`, which `default` and user presets now follow, role prompts via the editor,
  preset rename and delete), `config::{save_crew_role_default, rename_crew_preset,
  delete_crew_preset}` with `.bak.<epoch>`. Task 5: crew sessions of a team workspace open a
  read-only console (no input, cards, undo, role changes, hosting); snapshot crew rows open a
  read-only Detail; sharing a crew is refused; missing is a crew snapshot format with a privacy
  scan. Tests: 481, build and strict Clippy pass, tmux at the four sizes. Open: Claude built-in
  subagents cannot be removed per role, live check of the plugin agents in task 6.
- 2026-12-12 Crew Phase 4 task 7 (docs only). SPEC: new section 16.5 Crew replaces the scattered
  16.x notes and the crew text of section 14 (ownership from Review 4, roles and presets, changes
  modes and undo, approvals and cards, questions, budgets, rate limits, mid-session changes,
  subagents per role, drivers, console and list, Settings Roles tab, team workspaces, CLI, MCP
  tools per role, config keys, Phase 2b live checks, open items). Section 14 keeps the key table
  and points to 16.5. README: Crew part (start in the TUI and CLI, presets, safety). No code
  changes. Open: authenticated Agy handoff (task 6), Phase 5 removes the native TUI.
- 2026-12-12 Crew Phase 4 review fixes. Subagent limits: Claude crew roles get
  `--disallowedTools` deny rules (`Task(x)` and `Agent(x)`) for every shared subagent not allowed
  and for the built-ins, all of `Task`/`Agent` when none is allowed (LIVE-CHECK); Codex and Agy
  role instructions end with a "Subagent scope" note (instruction-level only); a subagent named
  `-` is ignored. Rate limits: wait at least 60 s after a hit even for a past reset, doubling per
  repeated hit (cap 15 min), reset unknown after 5; a role change resumes when any queued work
  can run; a limited check gate holds later tasks' assignments. Role-off hand-back keeps the
  full text and cancels a Tester/Reviewer gate (task back to running). A role the built-in preset
  has off stays off when a role default is saved. Tests: 490 (9 new), build and strict Clippy pass.
  Open: LIVE-CHECK of the deny rules, the real Task/Agent tool name and rate-limit backoff.
- 2026-12-12 Crew Phase 5 (remove the native TUI), tasks 8 to 12. Shared workspace sessions pull
  into frag's DB only and open as a crew (no native file; `write_native`, `NativeWrite`,
  `NativeDoc` gone). No interactive agent launch: `o`, `n` without a crew, `frag new`,
  `frag resume`, `frag claude|codex|agy <args>`, `launch`/`identify_new`, the Agy side watcher,
  `LiveSyncWorker` and the live-sync/capture-on-exit code are removed. The PTY host is removed
  (`src/bg.rs`, `src/pty.rs`, `src/detach.rs`, `[bg]` rows, attach, detach key, `vt100`);
  `allow_bypass_permissions` and `[keys] detach` are ignored and `frag doctor` warns once. Kept:
  parsing and ingest of all adapters, Detail, search, memory, usage, workspaces, the shared layer
  and homes, `frag doctor`, `frag login` (argument building in `login_spec`, new test), crew list
  markers, `k` on a crew row and the quit guard. `launches` stays as a legacy table (old rows
  still keep sessions unhidden). SPEC §3, §4, §8 (trait `Adapter`, crew processes instead of
  launch/identify/native write), §9, §12, §14, §15, §16 and §22, README and AGENTS.md now match.
  Tests: 419 (490 before Phase 5): about 78 tests of removed code went with it (native write
  round trips, launch/identify/model tests, live sync and capture, the New dialog, `[bg]`
  attach/stop/quit, PTY, detach key, tmux title), 7 were added; build and strict Clippy pass,
  tmux at 160x8, 120x30, 60x16, 50x30. Open: authenticated Agy handoff and LIVE-CHECKs from
  Phase 4 (Claude `Task`/`Agent` deny rules, real rate-limit reset times), a crew snapshot
  format with a privacy scan, memory capture no longer runs on agent exit (only
  `frag memory capture` and `frag watch` idle), the frag skill text under `~/.config/frag`
  still lists removed commands (outside this repo).

- 2026-12-12 Crew Phase 4 task 6. Agy Hydrogen low completed an authenticated Executor handoff
  through scoped ACP approval. Claude Haiku low denied three named subagents and ran the allowed
  plugin subagent. A live switch to Codex seeded the next Executor from frag's transcript. Codex
  recovered the marker, but its auto-mode MCP approval blocked the handoff. No natural quota hit.
  Codex and Agy drivers now preserve reported reset times. Offline build, 422 tests and strict
  all-targets Clippy passed.

- 2026-12-12 Crew Phase 5 review. Guided setup directs users to frag login, which honors the
  configured Claude and Codex binaries. Search and Detail open the intended crew and leave team
  crews read-only. Continuing an old session holds its source reservation while seeding and
  uses enabled agents. Workspace snapshot export refuses crews and roles. Incremental Agy
  ingest skips legacy synthetic steps already indexed by old workspace imports. Added seven
  regression tests and strengthened the existing login test. Offline build, 430 tests, strict
  all-targets Clippy and isolated CLI smoke passed. Mock tmux captures checked at 160x8, 120x30,
  60x16 and 50x30.

- 2026-12-12 Crew: Codex roles in auto mode reach frag's crew tools. Codex refused unannotated
  MCP tools under approval policy `never`; frag's MCP entry now sets
  `default_tools_approval_mode = "approve"`. A rejected Coordinator action gets a follow-up turn
  with the error instead of ending the crew silently, and queued-action replies no longer show an
  id a model reads as a task id. Live (jail, Codex gpt-6-luna low, 12 turns): a Codex-only crew
  went from a rejected dispatch to done in 4 turns on the last run. 431 tests, strict Clippy.
  Open: other MCP servers in a Codex role still need approval under `never` (auto mode).

- 2026-12-12 Crew: Codex `ask` uses approval policy `untrusted` instead of `on-request`. Live,
  `on-request` let a Codex Executor edit README.md with no card; with `untrusted` each command
  became a card, and allowing both through `frag crew answer` finished the task (4 turns). The
  Codex driver no longer reports `reasoning` and other non-tool items as tool starts. 431 tests.

- 2026-12-12 Crew live, mixed agents (jail): Codex Coordinator and Tester, Claude Planner and
  Reviewer, Agy Executor, snapshots, auto. Plan, edit, test, review and acceptance all ran; a
  Tester failure went back to the Executor and passed on retry. After acceptance the Codex
  Coordinator tried to rerun the Tester (rejected); its prompt now says the crew runs checks
  itself and to report the outcome without tools once nothing is runnable. Rerun: done in 11
  turns. Agy `ask`: an edit became a card and finished after allow. Open: rerun the S7 routing
  check for the changed Coordinator prompt.

- 2026-12-12 Crew Phase 6 review. A Coordinator retry after a rejected action requires a
  handoff or a nonempty summary when no task is runnable. Queued replies omit action IDs and
  the Planner's plan reply no longer suggests an unavailable tool. Codex filters protocol
  bookkeeping from tool events. Three regression tests added. S7 passed 20/20 on Claude Haiku
  5.5 low in 20 jailed transport turns, with no misses. Offline build, 434 tests (twice) and
  strict all-targets Clippy passed.

- 2026-12-12 Crew: a Codex role with no subagents allowed (Coordinator, `-`, or none enabled)
  starts with `features.multi_agent = false` and `multi_agent_v2 = false`. Live, a Codex
  Executor's rollout listed `spawn_agent` and `wait_agent` while the model said it had none;
  with the flags both are gone. Codex with some allowed and Agy stay instruction-level. 434 tests.

- 2026-12-12 Crew Phase 7. The Roles table and selected role detail show context use from
  Claude stream-json, Codex app-server and Antigravity ACP. The latest prompt sample is
  checkpointed in runtime JSON and cleared on native respawn. Six authenticated turns in
  disposable jails yielded three sanitized usage fixtures. Five regression tests added.
  Offline build, 439 tests twice and strict all-targets Clippy passed. Mock tmux captures
  show known and unknown context at 160x8, 120x30, 60x16 and 50x30.

- 2026-12-12 Crew Phase 8. Team sharing supports read-only crew snapshots (format 1) with
  role-labelled Chat, roles, tasks and results, the current plan, and optional task diffs capped
  at 256 KiB. Gate 1 and Gate 2 scan the crew object. PostgreSQL migration 003 stores crew payloads,
  and the server supports versioned owner/admin updates without leases. Pull uses existing
  SQLite crew tables and opens the read-only Chat, Plan, Diff and Roles console. MCP lists crews
  and includes roles and task statuses when reading a snapshot. Added three regression tests
  and updated TUI and MCP tests. Offline build, 502 workspace tests twice, strict all-targets
  Clippy, PostgreSQL 18 upgrade/restart, and four-size tmux captures passed. The crew snapshot
  open item is closed.

- 2026-12-12 Crew Phase 8 review, client side (two reviews: 14 + 6 findings). A continued crew
  shares only `Continue the earlier session "<title>"` (no session ID, no history seed). Tool rows
  carry the tool name and one public summary line (never a driver record, output or patch).
  Diff headers are rebuilt from decoded paths, relative to the tracked roots; files outside the
  roots are left out. Verdicts keep their keys for Gate 1. `personal` is reserved as a local
  workspace name. A pull validates the crew format before caching and caches in the import
  transaction; Enter on a pulled crew loads a newer synced version first. Remote preview and
  search are crew-aware; MCP reports a list-only cache miss and still shows turns of an
  unreadable crew object. The share dialog shows build errors as errors. 516 workspace tests
  (twice), strict all-targets Clippy. Open: server and privacy-crate findings (timestamp and
  structure validation, key-aware credential scan, server diff budget, NUL, Postgres list query).

- 2026-12-12 Crew Phase 8 review, server and privacy side. frag-server validates crew snapshots
  after redaction: format-1 shape and turn labels (422 `invalid_crew_snapshot`, unknown formats
  named), a 256 KiB budget for stored task diffs (413) and no diff without `diffs_included`, no
  U+0000 in any string or key (422 `invalid_text`, same on both stores), and canonical turn
  timestamps on create and update (422 `invalid_turn`). The workspace name `personal` is reserved.
  PgStore lists count turns in SQL without reading chat or crew payloads. frag-privacy keeps key
  context in JSON (a value under a credential key is scanned as `key: "value"`) and catches short
  quoted and unquoted values after credential keys; plain words, counts and `&` references stay
  allowed. 523 workspace tests (twice), strict all-targets Clippy, PostgreSQL 18 check in a
  temporary cluster.

- 2026-12-12 TUI: the list key line says "enter Open" on a crew row (local, team or remote crew
  snapshot) and "enter Continue" elsewhere. `frag session pull` help no longer says resumable.
  524 workspace tests, strict Clippy.

- 2026-12-12 Crew: a Codex write role in `auto` or `bypass` approves the shared MCP servers'
  tools too (`default_tools_approval_mode = "approve"`), as the user decided; `ask` and read-only
  roles keep Codex's default. 524 workspace tests.

- 2026-12-12 Crew Phase 9 memory. After a Coordinator summary ends a crew with new accepted
  work, `[crew] memory = "auto"` runs one Coordinator memory pass while the crew stays `done`.
  The pass has a bounded outcome digest, role history IDs and local memory tools. Its checkpoint
  prevents replay, and errors or quota end the pass. `memory = "off"` disables it. Six regression
  tests added. Offline build, 530 workspace tests twice and strict all-targets Clippy passed.
  The isolated Claude Haiku low crew finished in four transport turns. The pass read memory
  and Executor history and reported that it saved nothing because the result was fixture-specific.
  Review fixes covered all 11 findings. A pass-owned lease revokes the driver grant on owner
  loss, and memory mutations serialize with pass closure. Finish, Pause, Stop, TUI exit and
  successful Undo close an active pass while preserving `done`. Worker exit accounts for
  concurrent messages. Legacy runtimes seed the accepted checkpoint, streamed summaries count,
  and later digests mark undone results. The prompt loader preserves unmatched comment openers,
  and Roles shows the complete prompt source at narrow widths. Ten regression tests
  added. The grant tests use a stub real-driver factory and assert Executor history content.
  Offline build, 544 workspace tests twice, strict all-targets Clippy and mock Roles captures
  at 160x8, 120x30, 60x16, 50x30 and 36x30 passed.
  Second review. Memory mutations recheck the engine-owned grant before Markdown publication or
  SQLite salience commit under the pass closure lock. A crash can still occur between the last
  check and publication. Snapshot undo records paths, combines separate undos and accounts for
  reversals without changing the historical acceptance count. The loader strips complete HTML
  comments everywhere and keeps unclosed openers. The Roles tab prioritizes the additions path
  when the draft wraps in a short, narrow terminal. The symlink guard test uses an existing target,
  and grant tests bind from actual driver launch credentials. All five targeted regressions
  failed with the reviewed behavior. Offline build, 546 workspace tests twice, strict all-targets
  Clippy and mock Roles captures at 160x8, 120x30, 60x16, 50x30 and 36x8 with a wrapped draft passed.

- 2026-12-12 Crew Phase 9 role prompts. Role files append to the current built-in prompt
  before the shared rules. Role starts create no files. The loader strips HTML comments and
  ignores exact seeded defaults, including the four older strings from git history. Settings
  and Console create the same commented additions template. The Roles detail shows the prompt
  source. Four regression tests added and the Settings template test updated. Offline build,
  534 workspace tests twice and strict all-targets Clippy passed. Isolated tmux showed both
  prompt states at 160x8, 120x30, 60x16 and 50x30, and the memory pass marker and reply in Chat.

- 2026-12-12 Crew Phase 10. A jailed Codex Luna low Executor in `auto` called a shared stdio MCP
  marker once without an approval card and frag accepted the task. The transport cap stopped the
  final Coordinator summary. In `ask`, Codex 0.177.3 emitted an MCP approval form that frag
  rejected as unsupported. The driver now maps that form to a permission card and replies with
  a one-call decision. The jailed rerun confirmed `frag crew answer` allowed the marker to run
  once and the crew finished. Regression coverage exercises accept, decline and rejection of an
  unrelated form. The Agy CLI 1.5.28 ACP probe used Hydrogen low with a custom main-agent tool
  list. It read the fixture and reported no subagent tools. The Agy CLI and ACP interfaces and
  Codex 0.177.3 schemas offer no named spawn allowlist, so partial subagent scope still relies
  on instructions. Ten transport requests including the Agy constructor failure. Offline build,
  546 workspace tests twice and strict all-targets Clippy passed.

- 2026-12-12 Crew Phase 11 integration review. Share and push keep memory-pass prompts, replies,
  tool rows and diagnostics local, and pulled Chat renders generic pass status. Later Coordinator
  seeds skip pass history. The pass uses dedicated instructions, and pulled Roles no longer shows
  the reader's prompt source. Pulled crews reject driver MCP bindings as well as engine restore
  and CLI commands. Running a done crew clears a stale pass without launching a driver or
  announcing a restart. Coverage confirms Codex's frag MCP pre-approval in ask mode and personal
  memory redaction reporting. Offline build, 548 workspace tests twice, strict all-targets
  Clippy, isolated CLI smoke checks and tmux at 160x8, 120x30, 60x16 and 50x30 passed. Earlier
  uploaded versions can still contain private pass rows.

- 2026-12-12 Crew console fixes after the first real use. Chat cut every message to one row, so
  replies could not be read: it now wraps whole messages, folds long pastes after 12 lines, keeps
  tool calls on one line and scrolls by line (`pgup`/`pgdn` also from the input). The crew budget
  counted from the creation of the crew, so every crew paused for good 120 minutes after it was
  made (or at 600000 tokens) and `/resume` paused again at once: a message, `/resume` or a restart
  now starts a new budget, and waiting for an answer or a rate limit does not use the minutes. The
  header clock stops when the crew does. Three regression tests added, all failing before the fix.
  551 workspace tests, strict all-targets Clippy, tmux on a copy of the real data at 130x34, 160x8,
  60x16 and 50x30, and a mock crew through its plan and first questions. Open: a crew row in
  the list shows 0 turns and <1k tokens; Enter on an old session starts the Coordinator at once,
  without a dialog.

- 2026-12-12 Continue as a crew opens a dialog. `enter` on an old session (list, search, Detail, a
  pulled shared session) shows the New session dialog with the title and folder filled in and the
  focus on the Coordinator row, so roles, preset, approvals and folder are chosen before any agent
  starts. `esc` creates nothing and returns to the search it came from. Disabled agents are
  replaced in every preset picked there. The server lease of a shared session is released when the
  dialog opens. `n` and continuation share one start path. Existing continuation tests now confirm
  the dialog and cover cancel, a changed model, the lease and preset changes. 551 workspace tests
  (twice), strict all-targets Clippy, tmux on a copy of the real data with the mock driver at
  120x30, 160x8, 60x16 and 50x30. Open: crew turns and tokens in the list.

- 2026-12-12 Crew rows in the list, Detail, `frag ls` and MCP count the crew's own Chat: turns are
  your messages, the size is the text of messages and tool lines, tool I/O comes from the role
  transcripts. They showed 0 turns and <1k tokens, because a crew has no segments of its own. The
  same query covers pulled team crews. One regression test added. 552 workspace tests (twice),
  strict all-targets Clippy, tmux on a copy of the real data at 120x30, 160x8, 60x16 and 50x30.
  Open: live check of the automatic resume after a rate limit.

- 2026-12-12 Crew CLI and doctor (phase 12 batch C). `frag crew ls [--all] [--json]` lists crews,
  newest activity first, with status, tasks done/total, current task, approvals, changes mode and
  last activity; `--all` adds archived crews. `frag crew log <id> --follow` polls the DB until the
  crew is stopped or done; Ctrl-C ends it with exit 0. `frag doctor` has a `crew:` part: per enabled
  agent the installed version against the SPEC 8.4 probe versions (ok / untested-newer / too-old
  and what may break), and the snapshot store count, total and three largest. Three tests added.
  555 workspace tests (twice), strict all-targets Clippy. Open: the verified versions are a
  constant; update them with each new probe run.
- 2026-12-12 Console look (phase 12 batch B). A subagent Chat line counts its nested tool calls
  and shows its tokens once it ended (`SubagentEnd` tokens now go into the `tool_result` payload).
  The Roles box and the Roles tab mark running subagents (open `subagent_start` rows of a running
  role), also in the one-line summary of a small console. Tasks show `N files +added -removed`
  from the recorded `git diff --stat` summary. The Crew box shows the 5h quota of the agents in
  use from the usage cache. Panel keys `r`/`R` select a role in the Roles box and `a m e o` act
  on it from any tab; the edit prompt names the role. The New session dialog checks the folder
  size in a background thread and says when snapshots fall back to edited files only. Three
  tests added. 555 workspace tests (twice), strict all-targets Clippy, tmux with a mock crew at
  160x8, 120x30, 60x16 and 50x30. Open: Claude subagents have no description text yet, so the
  line shows the role and subagent name.
- 2026-12-12 Crew engine gaps (phase 12 batch A1). Stall detection: a running turn with no driver
  event for `[crew] stall_minutes` (10, 0 = off) pauses with a Chat line and `cause: stall`; waits
  for you and rate-limit pauses never count. Budget pauses carry `cause: budget`, and
  `[crew] notify` now also notifies budget and stall pauses. Fresh role session: a role whose last
  context sample reaches `[crew] fresh_context_pct` (70, 0 = off) starts its next turn in a fresh
  seeded session, with a `fresh session` Chat line. `review-only` starts with a review of the
  current changes (task 1 with the git scope, Tester then Reviewer); the Coordinator's findings
  become `proposed` tasks that run only when picked with `Command::RunTasks` (inbox `run_tasks`,
  for `/fix 2 3`). Six tests added. 564 workspace tests (twice), strict all-targets Clippy. No
  layout change, so no tmux check. Open: `/fix <numbers>` in the console (batch A2) should send
  `Command::RunTasks`.

### 2026-12-12 · crew phase 12 batch A2: console cards and /fix numbers
- Rate-limit card in the Chat (wait, another model, another agent); git HEAD moved card (adopt,
  switch back, stop) with `Command::Head` and `Tracker::adopt_head`/`switch_back` (switch back only
  with a clean tree and an unchanged crew branch tip); bare `/approvals` opens a picker card (bypass
  keeps the typed confirmation); `/fix 2 3 [text]` sends A1's `Command::RunTasks` (by task number),
  text after the numbers goes on as a Coordinator message.
- 569 workspace tests (twice), strict all-targets Clippy 0 warnings. tmux at 160x8, 120x30, 60x16,
  50x30 (approvals picker, `/fix` error); the HEAD card needs git mode (the mock uses snapshots) and
  is covered by TUI render tests at the four sizes.

### 2026-12-12 · crew phase 12 batch R: review fixes (stall, HEAD, /fix, big folder)
- Stall detection skips turns with an open tool call (`tool_start` without its result) and
  restarts its clock on every frag MCP crew tool call of the turn (new `crew_inbox` row) as well
  as on driver events; silent turns still pause.
- `Tracker::adopt_head` refuses when the crew's last commit is not an ancestor of the new tip
  (reset, rebase); the runtime gets `head_rewritten` and the HEAD card offers only switch back and
  stop, with the reason. Switch back and stop on the HEAD card need the same digit pressed twice.
- `/fix` treats leading numbers as tasks only when all are proposed tasks; otherwise the whole
  text is a fix request (`/fix 2024 date regression`).
- New crew dialog: the big-folder check is debounced (300 ms unchanged folder or field exit), at
  most one runs, stale results are ignored (generation counter).
- 571 workspace tests (twice), strict all-targets Clippy 0 warnings. The HEAD card's new variant
  is covered by TUI render tests at 160x8, 120x30, 60x16 and 50x30 (needs git mode, the mock
  uses snapshots); no tmux check.

### 2026-12-12 · crew phase 12 live check: review-only, /fix, fresh session, HEAD pause
- Live run in a bwrap jail (Claude Haiku 5.5 low for every role, 16 transport turns): a
  `review-only` git-mode crew reviewed a branch commit that broke `add.sh` (Tester FAIL, Reviewer
  finding, `Coordinator · proposed` with `Pick the ones to fix: /fix 2`); picking task 2 ran
  Executor, Tester and Reviewer to done with one memory pass; `fresh_context_pct = 1` gave the
  Chat line `Context at 1% of the window: this turn starts a fresh session`; a commit on the crew
  branch paused with `git HEAD moved outside frag`.
- New `frag crew run-tasks <id> <n>...`: the CLI form of `/fix 2 3` (`Command::RunTasks`).
- `frag crew show` prints `runtime: {head_moved, head_rewritten}`.
- Fix: a reset made during a HEAD pause left `head_rewritten` false, so the card offered adopt;
  a resume or HEAD choice now refreshes the flag first (regression test).
- Open: the crew config is frozen at creation (`fresh_context_pct` edits apply to new crews
  only). Fixed in batch L: a review-only crew in git mode on a dirty tree starts in snapshots
  mode, and no memory pass runs while proposed tasks wait for the user's pick.
- 574 workspace tests (twice), strict all-targets Clippy 0 warnings. No TUI change.

### 2026-12-12 · crew phase 12 batch L: review-only on a dirty git tree, memory pass after picks
- A `review-only` crew with a goal in git changes mode on a dirty tree starts in snapshots mode
  for that crew (never touches the user's uncommitted files or branch). `frag crew start` prints
  and the Chat shows `Dirty tree: review-only uses snapshots (...)`; the New crew dialog offers
  git on a dirty repository root only for `review-only`, with the Changes row
  `git · dirty tree: review-only uses snapshots`. Other presets keep the clean-tree rule.
- The memory pass no longer runs while any task is `proposed`: it runs once the picked work is
  done and no proposed task remains (unpicked proposals keep it from running).
- 3 new tests (engine dirty-tree fallback and refusal, memory pass skip, dialog); 577 workspace
  tests (twice), strict all-targets Clippy 0 warnings. tmux: New crew dialog at 160x8, 120x30,
  60x16, 50x30.

### 2026-12-12 · crew phase 12 batch D: New crew dialog, dirty git tree and narrow notes
- Changes `git` on a dirty repository root with a preset other than `review-only`: the Changes row
  says `git needs a clean tree: commit/stash or pick snapshots`, and `enter` re-reads the folder's
  git state and shows that reason in the dialog instead of starting a crew that would fail.
- Folder and Changes notes (git status, big folder, dirty tree, review-only snapshots) that do not
  fit the dialog width go on wrapped lines under the row (value column); error lines wrap too. The
  dialog scrolls by lines so the selected row stays visible (160x8 checked).
- Regression asserts added to the dirty-tree and big-folder dialog tests (60x16, 50x30, 160x8);
  577 workspace tests (twice), strict all-targets Clippy 0 warnings. tmux: New crew dialog
  (default clean, default dirty+git with enter, review-only dirty+git, big folder) at 160x8,
  120x30, 60x16, 50x30.

### 2026-12-12 · crew phase 12 batch F: review of batch R/L/D, console design pass
- Review of ed6903e..5392188 (stall/open tools, head_rewritten, review-only snapshot fallback,
  memory pass vs proposals, `run-tasks`, armed HEAD options, dialog git guard and wrapping): no
  confirmed bug. Known by-design risks: a tool call without an end keeps stall detection off for
  its turn; never-picked proposals skip the automatic memory pass.
- Console fixes from a mock-crew tmux pass (160x8, 120x30, 60x16, 50x30): card text wraps on
  words (`/approvals` picker split "wr/ite" at 60 columns); permission card title names the role
  (`Approval needed · Executor`); sidebar role rows shorten a long model so the effort is not cut;
  wrapped Tasks lines hang under the title; Crew pane says `changes <mode>` instead of a bare
  `off`; Diff tab `1 file` (was `1 files`); Plan panel hint `↑↓ Scroll · tab Focus · esc Back`;
  New crew dialog `←` on a blocked git goes to snapshots (was off).
- 3 new tests plus asserts in the approval-card and dirty-tree dialog tests; 580 workspace tests
  (twice), strict all-targets Clippy 0 warnings.

### 2026-12-12 · crew phase 13 batch R2E: review fixes, engine side
- review-only: proposal mode no longer ends at the first `crew_set_tasks`; it lasts until `RunTasks`
  or a user message, and the Executor `crew_run` is refused meanwhile.
- review-only: crew row, review task, its `begin_task` undo baseline and the first check commit in one
  transaction after the scope is collected (was: crew committed `running` first, no baseline).
- `review_scope` git commands drop `GIT_*` (shared `changes::clear_git_env`).
- `adopt_head` checks and records one resolved OID.
- `drop_driver` clears open tool calls only for the active turn's role.
- review handoff keeps findings/failures whole; only evidence/summary/notes cut at 1,500 bytes.
- 2 new tests; 513 bin tests (582 workspace) twice, strict all-targets Clippy 0 warnings. No TUI change.

### 2026-12-12 · crew phase 13 batch R2T: Codex review fixes, console side
- `/fix 2 keep the API`: the note rides inside `Command::RunTasks(numbers, note)` (inbox
  `run_tasks` gets an optional `"note"`; the old form still reads) and reaches the Coordinator only
  when the numbers validate. `Action::Commands` is gone.
- HEAD card: the armed double press is bound to the option text, so a refresh to the rewritten
  card (2 = stop) does not turn an armed "switch back" into Stop.
- Rate limit: a model change of a limited role (`SetRole`) drops its limit like an agent change.
- Review-only on a dirty git tree falls back to snapshots also without a goal (New crew dialog).
- `wrap_line` wraps by display width (wide CJK characters take two cells).
- Roles box: running subagents only from the role's current turn.
- Crew pane: a long folder path keeps its tail on one line; the quota stays visible.
- Work timer stands still while the crew waits for an answer.
- 4 new tests plus asserts in the `/fix`, HEAD card, run-tasks, dirty-tree and console-look tests;
  583 workspace tests (twice), strict all-targets Clippy 0 warnings. tmux mock crew at 160x8,
  120x30, 60x16, 50x30.

### 2026-12-12 · crew phase 13 batch R3E: second Codex review fixes, engine side
- `crew_task` cannot promote a proposed review finding to pending while proposing; only `RunTasks`.
- The accepted review task records its after ref (`capture(.., true)`), so its Undo works.
- Review startup captures the baseline before the immediate SQLite transaction (placeholder id,
  `Tracker::rekey_task` inside the tx); other crews' edit hooks no longer wait on the scan.
- A git-mode start that fails after the branch switch goes back to the base branch and deletes
  `frag/<id>` (`Tracker::abort_start`).
- Proposal mode is scoped to the review-report Coordinator turn (`Assignment.propose`, serde
  default); a user request queued during the review runs its Executor normally.
- `SetRole` with another agent or model clears the role's rate-limit hit count too.
- 3 new tests plus asserts in the review-only proposal test; 588 workspace tests (twice), strict
  all-targets Clippy 0 warnings. No TUI change.

### 2026-12-12 · crew phase 13 batch R3T: second Codex review fixes, console side
- HEAD card: an armed `switch back`/`stop` clears when a refresh shows no card or another card, so a
  later HEAD pause with the same id needs two presses again.
- `wrap_line` wraps whole grapheme clusters (`unicode-segmentation`, `unicode-width` now direct deps,
  already in Cargo.lock) measured by display width.
- Crew pane: cwd tail and the `changes` line (long extra roots) fit one line by display width with
  `…`; the 5h quota stays visible.
- Work timer freezes at the first wait event (question/permission/ask/pause) since the crew started;
  a later cost event no longer moves it.
- 5 new tests (1 unit, 4 TUI); 521 workspace tests (twice), strict all-targets Clippy 0 warnings.
  tmux mock crew with a long wide-char path and emoji chat at 160x8, 120x30, 60x16, 50x30.

### 2026-12-12 · crew phase 13 batch R4T: third Codex review fixes, console side
- HEAD card id comes from its `paused` event: a resume plus a new HEAD pause between two refreshes
  gives a new card, so an old armed `stop` never confirms it.
- `tail_fit`/`head_fit` move to `ui.rs` and fit grapheme clusters measured like `wrap_line`
  (shared `grapheme_cells`); `#` + U+FE0F no longer overflows the crew pane.
- Work timer freezes at the start of the current unresolved wait (latest wait/pause/stop with no
  later answer/resume/turn), not at the first wait since start.
- Cards wrap text with `ui::wrap_line` and cut title/hint with `head_fit` (grapheme clusters,
  display width) instead of code-point `wrap_text`/`truncate`.
- 4 new tests (2 TUI, 2 card unit) plus fit asserts; workspace tests pass (twice), strict
  all-targets Clippy 0 warnings. tmux mock crew with emoji, CJK and `#️` path and card at 160x8,
  120x30, 60x16, 50x30.

### 2026-12-12 · crew phase 13 batch R4E: third Codex review fixes, engine side
- Proposed tasks are user-owned: `crew_task` rejects any change to a proposed task (closes
  proposed → skipped → pending); only `RunTasks` makes one pending.
- A proposing (review-report) Coordinator turn cannot dispatch the Planner.
- Restore migrates runtimes saved before `Assignment.propose`: with `runtime.propose` and no review
  running, Coordinator assignments carrying the review-findings prompt (queue, active, question,
  waiting) become proposing.
- Review capture follows the Tester: the baseline exists only when the Tester runs first, its
  `crew_test` report captures (before any state change, so a capture error rejects the call and
  keeps task 1 testing and the review running); no Tester means no refs and no commit. The capture
  stays inside the event transaction like every task's (pre-existing).
- `abort_start` deletes the crew branch with `update-ref -d <branch> <start-oid>` and keeps it when
  checked out in a worktree; a failed cleanup is appended to the start error with the branch name.
- A rate limit from a role's replaced agent/model (live driver differs from the role spec) only
  requeues the turn: no limit, no strike for the new model.
- 7 new tests; 600 workspace tests (twice), strict all-targets Clippy 0 warnings. No TUI change.

### 2026-12-13 · crew phase 14: live data and console design
- Quotas, models and efforts come from the agents, with no disk caches. Failed refreshes
  clear stale values. Crews have no token or time limits and count new input plus output.
- Reworked the console to follow the design screens. The New session and Continue dialogs,
  console and Settings use live pickers. Diff shows edits while the Executor runs and switches
  to the captured patch. Approval cards show the full request before Allow.
- Git capture names and excludes new protected files, even when staged. Snapshot undo checks
  live files before restoring them. Git revert, merge and discard handle conflicts and branch
  changes. Claude quota polling asks the CLI to renew an expired login before reporting expiry.
- Offline builds, strict Clippy and workspace tests passed in the work-package reports.
  Final count: 749 workspace tests. The separate capture test rendered all
  18 design screens at five sizes with mock data. Mock tmux checks covered the console and
  the live-to-captured Diff transition. An isolated Claude startup probe wrote no transcript.
- Open: verify Claude login renewal with a signed-in account, run a real crew with this version,
  and check the real TUI in tmux at 160x8, 120x30, 60x16 and 50x30.

### 2026-12-13 · crew phase 14: part D review fixes (message box, images, `/changes`)
- Images & drivers: `images::outside_frag_data` checks canonicalized `config_dir`/`data_dir`/`state_dir`
  to prevent symlinked XDG bypasses; `images::store` and `Image::path` validate session IDs;
  `images::dimensions` handles standalone JPEG markers (`0x01`, `0xd0..=0xd8`) and rejects `0x00`;
  `images::data`/`verify` check magic bytes and Codex verifies `localImage` files before sending;
  `AgyDriver::send` keeps `preamble` until `session/prompt` succeeds; `Engine::send_turn` caps
  accumulated images across multiple user messages in one goal at the latest 10.
- `/changes`: `Command::Changes` also rejects switching while any role turn is active, while
  waiting on permission/retry, or while a task is `Blocked`.
- Message box & clipboard: `clipboard` shares one 2 s deadline across tools, stops immediately on
  timeout / >5 MiB / cancellation instead of falling through, can be cancelled with `esc`, and
  discards late results if the console became read-only or switched to an answer/command prompt;
  `paste_image_path` supports `./` relative paths while still rejecting `..` and protected paths;
  empty `@` mention menus let `enter`/`tab` pass through; `tab`/`backtab` and `F4` close open
  message menus cleanly.
- Verified: `cargo build --offline`, 819 workspace tests (0 failed, 2 ignored; +8 new tests),
  strict all-targets Clippy 0 warnings, and `capture_crew` passed.
- Open: step 2 (review part F), softer user message background, part G (slimmer roles), flaky
  `memory::index` test, and final tmux check/report.

### 2026-12-13 · crew phase 14: part F review fixes (resume effort, handoffs, escalation, plan model)
- Native session resume & drivers: `Native` records `effort` (with `#[serde(default)]` for saved
  runtimes) and `Engine::poll` requires `native.effort == spec.effort` before resuming a native
  session, preventing Agy/Claude/Codex from resuming with a stale effort; `CodexDriver::set_model`
  rejects clearing a non-empty model or effort back to `""` so a fresh process starts instead;
  `HeadlessRequest::validate` rejects invalid/leading-dash `resume` session IDs.
- Handoffs & workflow: `Engine::turn_text` no longer replaces a repeated identical user message
  (`assignment.message.is_some()`) with `"Continue with the assignment already in this session."`;
  `Workflow::ask` escalates `crew_ask(harder: true)` under `Questions::Assume` whenever
  `scope != Some("sensitive")`; `Workflow::run` rejects an explicit non-runnable `task` ID when no
  task is runnable instead of silently creating a new task; `crew_status` resolves `task` by `ord`
  with fallback to `id` within the crew.
- TUI Plan view: `Overview::load` prefers child `role_model` events over the turn's configured
  model alias/default in the Plan header.
- Verified: `cargo build --offline`, 827 workspace tests (0 failed, 2 ignored; +8 new tests),
  strict all-targets Clippy 0 warnings, and `capture_crew` passed (`plan-120x30.txt` checked).
- Open: step 3 (softer user message background via OSC 11), step 4 (part G slimmer roles), step 5
  (flaky `memory::index` test), step 6 (final tmux check and `REPORT.md`), and real-CLI resume check.

### 2026-12-13 · crew phase 14, step 3 · softer user messages
- On true-color terminals, query OSC 11 once at startup with a DA1 end marker and a 100 ms
  deadline (`src/tui/background.rs`). Mix 6% toward white or black and retain the terminal
  foreground (`theme::chat_user`). Keep the `DarkGray` + `White` and `NO_COLOR` fallbacks.
  Carry partial/late replies into a two-second `LateReplyFilter` in `event_loop`. Documented as
  the only allowed color outside the 16-color ANSI palette in `AGENTS.md` and `SPEC.md`.
- Verified: `cargo build --offline`, 835 workspace tests (0 failed, 2 ignored; +8 new tests),
  strict all-targets Clippy 0 warnings, `capture_crew` passed, and an isolated mock crew in tmux
  verified both the OSC 11 RGB background (`bg=#1a1b26` -> `rgb(40,41,51)`) and the `DarkGray`
  fallback with zero leaked escape bytes.
- Open: step 4 (part G slimmer roles, code only), step 5 (flaky `memory::index` test), step 6
  (final tmux check and `REPORT.md`).

### 2026-12-13 · crew phase 14, step 4 · slimmer role launches (G, code only)
- Kept full homes for direct launches. Claude roles use private filtered settings and temporary
  plugins for shared skills, namespaced plugin skills, allowed agents and the edit hook. The
  Coordinator skips plugins and skills. Only the Reviewer enables installed, enabled
  `security-guidance`. Planner and Reviewer can invoke Skill alongside Read, Glob and Grep.
  Every agent's Reviewer checks the diff and touched code for the eight security issues in §16.5.
- Codex threads disable hooks, plugins, apps and workspace UI. The Coordinator skips host skill
  discovery on Codex and default customizations on Agy. Both omit the Coordinator's subagent
  scope note. Agy reuses existing Rust homes. Removed the unused hosted workspace argument
  from Claude MCP launch config. Remaining hosted jobs belong to the crew engine.
- Checked installed Claude and Agy help, Codex feature overrides and app-server schemas offline.
  Verified: `cargo build --offline`, 841 workspace tests (0 failed, 2 ignored; +6 new tests),
  strict workspace all-targets Clippy 0 warnings, and `capture_crew` passed.

Offline measurements in bytes, before → after. `role_startup_instructions` uses one shared
instruction and one lint subagent, including the Executor handoff. The Claude settings column
compares compact JSON from the full and filtered settings in `role_files_keep_skills_and_capture_without_interactive_plugins`.
Absolute fixture paths affect sizes. The two measurements used equal-length temporary paths.

| Role | Claude appended prompt | Codex developer instructions | Agy preamble | Claude settings |
|---|---:|---:|---:|---:|
| Coordinator | 2002 → 2002 | 2150 → 2002 | 2150 → 2002 | 513 → 216 |
| Planner | 995 → 995 | 1484 → 1484 | 1458 → 1458 | 513 → 216 |
| Executor | 1223 → 1223 | 1712 → 1712 | 1744 → 1744 | 513 → 216 |
| Tester | 988 → 988 | 1477 → 1477 | 1451 → 1451 | 513 → 216 |
| Reviewer | 944 → 1119 | 1433 → 1608 | 1407 → 1582 | 513 → 245 |

The Claude fixture went from two configured SessionStart hooks (user and plugin) to zero.
These measurements exclude provider prompts, generated hook output, tool schemas and turn text.
Live first-request token counts remain unverified. Live home cleanup awaits user approval.

### 2026-12-13 — Phase 14 step 5, memory sync with identical timestamps

- Both versions of the SQLite tip were 81 bytes. Matching millisecond mtimes let sync skip
  the edit before reading the note. A fixed-mtime regression reproduced zero indexed pages
  before the fix and now checks same-size and different-size edits, stored text, unchanged
  syncs and retained salience. The original test is unchanged.
- Sync and local sync now check a full-file hash alongside size and mtime. The additive
  `memory_file_hashes` table is updated in the page transaction. Existing notes are indexed
  once to populate it. Semantic hashes and embedding reuse are unchanged.
- Verified: `cargo build --offline`, strict workspace all-targets Clippy 0 warnings,
  `sync_backward_compat_inference_and_preserves_salience_on_edit` 25/25 runs passed,
  13/13 `memory::index::tests` passed, and 842 workspace tests passed (0 failed, 2 ignored;
  +1 new deterministic regression test).

### 2026-12-14 — Second review of 0886b60 and 37950d2

- Fixed unknown legacy effort, unclassified harder questions in assume mode, duplicated user text,
  Answer whitespace, hard-linked attachments and tracking switches during driver drain. See REVIEW-CODEX.md.
- Added seven tests. Verified with `NO_COLOR` unset: offline build, strict workspace all-targets
  Clippy 0 warnings, and 849 workspace tests passed (0 failed, 2 ignored).

### 2026-12-14 — Audit of 0f2951b, 5cd2857 and 03983bb

- `0f2951b` (`src/tui/background.rs`, `src/tui/mod.rs`): fixed three terminal reply-handling bugs:
  (1) malformed or partial `OSC 11` / `DA1` prefixes could spill into user input during raw probe
  or `LateReplyFilter`, and non-printable/navigation keys (`0xff`, `\r`) arriving after a partial
  OSC reply could be swallowed or leak OSC bytes; added printable-ASCII check on OSC bodies,
  discarded reply prefixes instead of flushing them to keys, preserved real interrupting keys, and
  handled unterminated OSC followed directly by DA1 in `LateReplyFilter`;
  (2) retried `libc::poll`/`libc::read` on `EINTR` and clamped sub-millisecond poll timeouts to
  `1 ms`;
  (3) clamped `event::poll` wait to the `LateReplyFilter` expiry so a held `Esc` flushes promptly.
  Added `malformed_or_unterminated_replies_never_leak_and_preserve_real_keys`.
- `5cd2857` (slimmer role launches): verified approvals, edit-hook tracking, `permissions` denies,
  login, read-only role boundaries, `0600` private settings + cleanup, direct `frag claude|codex|agy`
  homes, `security-guidance` restricted to Reviewer only, and tightened `--tools`/`features` test
  assertions — no regressions found.
- `03983bb` (`memory_file_hashes`): verified on an isolated temporary SQLite backup copy of the real
  v9 DB (420 sessions, 466 segments, 32,935 items, 323 memory pages, 1,524 tags, 44 links, 1 crew);
  all counts preserved, 323/323 hashes populated, `PRAGMA integrity_check` = `ok`,
  `PRAGMA foreign_key_check` = 0 errors.
- Verified with `NO_COLOR` unset: offline build, strict workspace all-targets Clippy 0 warnings,
  850 workspace tests passed (0 failed, 2 ignored), and `capture_crew` passed.

### 2026-12-14 · Chat scroll ends and row highlight
- `↑↓` in Chat stop at the first and the last row; Down at the end no longer starts again at the top.
  The selected row is highlighted over its whole width instead of underlined.
- 1 new test; 851 workspace tests, strict Clippy clean.

### 2026-12-14 · Crew permissions, paused hint and hiding crew-role native sessions
- `AgyDriver` (`src/crew/driver/agy.rs`, `src/mcp.rs`): auto-approve all role-allowed `frag` MCP
  tools (`crew_*`, `history_*`, `memory_*`) matching `frag mcp`'s `crew_allows_tool`, instead of
  only `crew_*`.
- `Engine` (`src/crew/engine.rs`, `src/tui/crew_chat.rs`, `src/tui/console.rs`): show approval
  cards whenever an agent explicitly asks for permission in `auto` mode or for non-edit requests in
  read-only roles (`Planner`/`Reviewer`); keep auto-denying Coordinator, memory passes and read-only
  edit requests; auto-allow write-role permission requests in `bypass` (`permission_bypassed`).
- Clearer status-specific error when messaging a paused/stopped/waiting crew
  (`crew is paused — use /resume`).
- Hide crew-member native sessions (`src/crew/schema.sql`, `src/store.rs`, `src/ingest.rs`,
  `src/crew/engine.rs`): additive `crew_native_sessions` table records every `(agent, native_id)`
  started by a crew role; `ingest` skips them and backfills/hides previously indexed standalone
  copies (`kind='role', hidden='crew-role'`) so only the parent crew session is visible. Verified on
  an isolated temporary backup copy of the real v9 DB (430 sessions preserved, `~/Work/test` reduced
  from 3 visible rows to 1 crew row, `crew_native_sessions=4`, integrity ok, 0 FK errors).
- Added 4 tests; verified with `NO_COLOR` unset: offline build, strict workspace all-targets Clippy
  0 warnings, 855 workspace tests passed (0 failed, 2 ignored), and `capture_crew` passed.

### 2026-12-14 · Markdown preview, folded Chat approvals, expanded Plan tab and plan approval handoff
- Added terminal Markdown renderer (`src/tui/markdown.rs`) using only `theme.rs` 16-color styles
  and wired it into Chat agent messages / expanded reports (`src/tui/crew_chat.rs`) and Plan task
  details / verification (`src/tui/crew_tabs.rs`).
- Collapsed multi-line or long approval rows (`permission`, `permission_denied`, `permission_bypassed`)
  in Chat to one line with `▸`/`▾` expand-on-Enter.
- Plan tab (`src/tui/crew_tabs.rs`, `src/tui/console.rs`) now keeps all tasks expanded by default
  with `PgUp`/`PgDn`, `Home`/`End`, `j`/`k`, `[`/`]` (and `←`/`→`) task jumps, `Enter` fold/expand
  and `c` fold/expand all.
- Fixed `crew_submit_plan` (`src/crew/engine.rs`, `src/crew/prompts.rs`) so `expand_plan` returns
  to the Coordinator with `task = None` and lets it present the plan and stop for user approval
  instead of forcing immediate Executor dispatch.
- Added 3 tests (`renders_headings_inline_lists_code_and_preserves_snake_case`,
  `multiline_approval_folds_until_expanded_and_messages_render_markdown`,
  `coordinator_can_present_expanded_plan_and_wait_for_approval_without_starting_executor`);
  verified with `NO_COLOR` unset: offline build, strict workspace all-targets Clippy 0 warnings,
  858 workspace tests passed (0 failed, 2 ignored), and `capture_crew` passed.

### 2026-12-14 · Crew input, pause and resume, and plan approval
- Crew Console inserts `?` in active text fields and picker filters. `F1` opens Help everywhere,
  and `?` opens it in the panel and on non-text cards. The footer follows focus and advertises
  `/pause` during work. The Help dialog uses two columns on wide, short screens.
- `/resume` offers the existing resume or restart and a message editor. `/resume <text>` replaces
  interrupted work and queued retries with a fresh Coordinator turn after the usual safety checks.
  A user message during a Coordinator task allows a plain reply without a forced handoff.
- New and revised plans persist a gate against Executor dispatch until the user replies or picks
  proposed tasks. The Coordinator summarizes the plan, waits and interprets the reply. A reply
  retains the planned goal. Retry plans for failed tasks keep their existing behavior.
- Added 7 tests. Updated scripted crews and the console fixture for the summary and approval
  turn, including the extra inbox ID. Footer checks now expect the Help key for the active field.
- With NO_COLOR unset, offline build, strict workspace all-targets Clippy (0 warnings),
  full workspace tests (865 passed, 0 failed, 2 ignored), and `capture_crew` (1 passed) all passed.

### 2026-12-14 · Chat activity groups, Markdown reports and padded user prompts
- Chat folds consecutive steps in each role card into a count and breakdown with a live tool
  hint. An approval and its answer count once. Enter opens groups and individual details,
  including thinking and progress. Ctrl+O expands or folds all steps from the input or panel.
- Executor summaries and verification, test evidence, review findings and check failures show
  in full as Markdown. User messages and answers have a bold green marker, a 12% OSC 11 tint,
  shaded padding and space between cards. Panes up to four rows high omit the blank lines.
- Added four tests. Updated navigation and screen fixtures to open the new groups before checking
  nested tools, results and selection. Replaced the old folded report, note, prompt and tint
  expectations with checks for the new defaults. Checked isolated console renders against the
  design at 160×8, 120×30, 60×16 and 50×30.
- With NO_COLOR unset, offline build, strict workspace all-targets Clippy (0 warnings),
  full workspace tests (869 passed, 0 failed, 2 ignored), and `capture_crew` (1 passed) all passed.

### 2026-12-14 · Antigravity auto mode and approval card UX
- Antigravity write roles in `approvals = auto` now pass `--mode auto` instead of `accept-edits`,
  keeping `--dangerously-skip-permissions` strictly for `bypass` (`src/adapters/agy.rs`).
- Approval cards still start on Deny and keep `scope_unknown` Deny-only, but Allow is now
  selectable immediately without scrolling through every line (`src/tui/console.rs`, `src/tui/crew_card.rs`).
- Confirming a permission card hides it immediately via `dismissed` instead of resetting focus
  back to Deny on the still-visible card before SQLite updates, eliminating the Allow→Deny flash.
- Multi-line Antigravity command approvals now place `toolSummary`, working folder (`in ~/…`),
  and non-default scope fields (`BypassSandbox: true`, etc.) ahead of the script while omitting
  internal timing keys (`WaitMsBeforeAsync`, `NotificationTimeoutSeconds`); long approval cards
  expand up to one third of console height (5–12 rows) with a numbered code gutter and `X-Y/N`
  scroll progress (`src/crew/driver/agy.rs`, `src/tui/crew_card.rs`, `src/tui/console.rs`).
- Added 3 tests (`agy_multiline_command_approval_puts_summary_and_scope_first_and_skips_timing_noise`,
  `crew_confirming_allow_hides_card_without_flashing_deny`,
  `crew_long_script_approval_renders_summary_header_and_gutter`) and updated existing Agy mode,
  long-approval, and screen capture assertions.
- With NO_COLOR unset, offline build, strict workspace all-targets Clippy (0 warnings),
  full workspace tests (872 passed, 0 failed, 2 ignored), and `capture_crew` (1 passed) all passed.

### 2026-12-14 · Session-scoped read-folder and command approvals
- Added `PermissionKind` (`Read`, `Command`) on `DriverEvent::Permission` (`src/crew/driver/mod.rs`)
  populated by Agy (`read`/`search`, `execute` unless `BypassSandbox: true`), Claude (`Read`/`Glob`/`Grep`/`LS`,
  `Bash`), and Codex (plain `item/commandExecution/requestApproval` without network or extra permissions).
- Added in-memory session-only approval grants on `Engine` (`allowed_read_dirs`, `allowed_command_roles`),
  never persisted to `runtime_json` and cleared on `Stop` (`allowed_command_roles` also clears on `/approvals ask`):
  - File/folder read approvals offer `Always read folder` (canonical directory, excluding `/` and `$HOME`,
    re-checked by canonical prefix so symlinks pointing outside still prompt).
  - Plain command approvals offer `Always for session` per `(role, agent)` while read-only roles still
    auto-deny any edit request.
- Added 3 tests (`session_read_folder_permission_auto_allows_only_inside_folder_and_stays_in_session`,
  `session_command_permission_auto_allows_role_commands_and_resets_on_ask`,
  `crew_approval_card_offers_session_read_folder_and_command_buttons`) and extended Agy driver tests.
- With NO_COLOR unset, offline build, strict workspace all-targets Clippy (0 warnings),
  full workspace tests (875 passed, 0 failed, 2 ignored), and `capture_crew` (1 passed) all passed.

### 2026-12-14 · Antigravity compact quota reset duration parsing
- Fixed `quota_reset` in `src/crew/driver/agy.rs` to parse compact shorthand durations emitted by
  Agy (e.g. `Resets in 8m28s.`, `1h5m28s`, `2d 3hrs`) alongside spelled-out units, while rejecting
  unknown units (`months`, `ms`), so auto-resume schedules the actual reset time instead of reporting
  `reset time unknown`.
- Extended `agy_quota_preserves_reported_reset_time` in `src/crew/driver/tests/agy.rs`.
- With NO_COLOR unset, offline build, strict workspace all-targets Clippy (0 warnings),
  full workspace tests (875 passed, 0 failed, 2 ignored), and `capture_crew` (1 passed) all passed.

### 2026-12-14 · Show only final reply instead of pre-tool Codex commentary
- `CodexDriver` (`src/crew/driver/codex.rs`) now suppresses `agentMessage` items with
  `phase = "commentary"` from `TextDelta`/`Message` and keeps them only as a `TurnDone` fallback
  when a turn emits no `final_answer`.
- Chat (`src/tui/crew_chat.rs`) hides an earlier `message` row within a turn when a later
  `message` immediately follows it (ignoring hidden internal handoff tools such as `crew_run`),
  cleaning up already-recorded sessions too.
- Added 2 tests (`codex_keeps_only_final_answer_and_falls_back_to_commentary_when_alone`,
  `chat_keeps_only_final_reply_when_pre_handoff_commentary_precedes_it`).
- With NO_COLOR unset, offline build, strict workspace all-targets Clippy (0 warnings),
  full workspace tests (877 passed, 0 failed, 2 ignored), and `capture_crew` (1 passed) all passed.

### 2026-12-14 · Session 74e9c5c29b96 crew fixes (Diff/Undo, goal preservation, Agy context, stop/resume, task numbering)
- `09eed4c` — **Agy structured edits, new-dir preimages and untracked Diff notices**
  (`src/crew/driver/agy.rs`, `src/crew/engine.rs`, `src/tui/crew_diff.rs`): populated
  `PermissionEdit` for `edit` (`edit_file`/`write_file`/ACP diff), `delete` and `move` with
  previews (`Always for this path` for single-file edits; deletes/moves always ask; read-only
  roles stay blocked); switched `before_edit` to `edit_path` (also capturing move destinations) so
  new files in non-existent outside directories record verified absent preimages for Diff/Undo;
  added Diff notices clearly explaining untracked auto-edits without promising Undo. Added 3 tests.
- `cc2d469` — **Preserve original goal while unfinished tasks remain** (`src/crew/engine.rs`):
  kept `runtime.goal` and `goal_event` across follow-up messages, `/resume <text>` and restarts
  while any task is unfinished (or a plan awaits approval), resetting only once previous tasks are
  finished or cancelled. Added 1 test.
- `4d47e9c` — **Agy context occupancy from `usage_update.used`** (`src/crew/driver/agy.rs`,
  `tests/fixtures/crew/agy-multi-tool-usage.jsonl`): confirmed `session/prompt` `inputTokens`
  sums across multi-tool model calls; derived `ContextUsage` from the turn's latest
  `usage_update.used` while keeping cumulative consumption (`Usage`) separate and emitting
  unknown context (no `fresh_session`) when no `usage_update` arrived. Added 1 test + fixture and
  updated 2 Agy context tests.
- `79c66d1` — **Coordinator stop on user request and clean `/resume`** (`src/crew/engine.rs`):
  allowed Coordinator to stop with a plain reply (keeping tasks unfinished) when a user message is
  queued or arrived since its previous turn; prevented duplicate appending of
  `"End with the crew tool required for this assignment."`; routed plain `/resume` after a
  Coordinator double-handoff pause to a clean recovery turn instead of repeating the failed prompt.
  Added 2 tests.
- `af2c6ae` — **Consistent Plan task numbering (`ord`)** (`src/crew/prompts.rs`,
  `src/crew/engine.rs`, `src/crew/tools.rs`): switched role prompts, events and crew tools
  (`crew_run`, `crew_task`, `crew_diff`) from SQLite `task.id` to Plan `task.ord` (with `id`
  fallback in tools). Added 2 tests.
- **Verified open item (not modified, per request):** confirmed with a mock agent that
  `"Always for session"` (`allowed_command_roles`) also applies to read-only roles (`Planner`,
  `Reviewer`), allowing Agy read-only roles (`--mode plan`, which retains workspace-writable shell)
  to run subsequent shell writes without prompting. Minimal fix: guard `remember_commands` and
  `Command::AlwaysPermission` with `role.access() != Access::ReadOnly`.
- With `NO_COLOR` unset: offline build, strict workspace all-targets Clippy (0 warnings),
  full workspace tests (886 passed, 0 failed, 2 ignored; +9 new tests), and `capture_crew`
  (1 passed) all passed. Not pushed or installed yet.

### 2026-12-14 · Part 1 security/Agy HOME fixes and Part 2 crew efficiency overhaul
- `0840732` (**1.1**): Disallowed `"Always for session"` shell command grants for read-only roles
  (`Planner`, `Reviewer`) both in the approval card (`remember_commands`) and in
  `Command::AlwaysPermission`. Added `readonly_roles_cannot_use_always_for_session_for_commands`.
- `fe7c251` (**1.2**): Added real user `HOME` and `XDG_CONFIG_HOME` environment note to Antigravity
  ACP preambles when running in frag's isolated Agy home (`src/adapters/agy.rs`), keeping login and
  the isolated Agy home unchanged. Added `agy_preamble_documents_real_home_and_keeps_isolated_process_home`.
- `1fd112b` (**2.1**): Changed `DriverEvent::Usage` across Claude, Codex and Agy to preserve unknown
  fields as `Option<u64>` (stored as JSON `null`, never `0`); recorded per-turn `turn_usage` events
  with `input`, `cache_read`, `output`, `role`, `task`/`task_ord`, `try`, and dispatch `reason`;
  displayed usage by task and role in Plan and Roles tabs.
- `08b29a2` (**2.2**): Added `Check::Always` for opt-in per-task checks; gated `Routing::Auto`
  checks by task level (`simple` skips Tester/Reviewer, `normal` runs Tester only, `hard` including
  escalated tasks runs Tester per task and ONE final goal review via combined `crew_diff` whose
  findings become ONE combined fix task while keeping per-task Undo); preserved per-task checks for
  `Routing::Fixed` and explicit user requests (`test`/`review`/`requested`, respecting disabled
  roles); updated Reviewer prompt to verify correctness/completeness without re-running passing tests.
- `2b0e4c8` (**2.3**): Added `Tracker::diff_since` and `Runtime.failed_check` so only the role that
  found a bug re-checks fixes (skipping Tester on Reviewer failures, including final-review fixes)
  with its previous findings and incremental diff; added optional `notes` on `crew_review` and
  updated Tester/Reviewer prompts to report all issues at once without failing on minor nits.
- `9b6ba9a` (**2.4**): Dispatched failed-check rework and the next pending task of an approved plan
  directly to Executor without Coordinator relay turns, keeping user messages/`stoj`, `/steer`,
  plan approval, questions, try limits and final replies on Coordinator.
- `42ba356` (**2.5**): Stepped up Executor effort one level from the agent's live catalog on `hard`
  tasks and rework under `Routing::Auto` (untouched under `Routing::Fixed`), logged in Chat;
  required Executor to verify every task requirement before `crew_done`.
- `b0c0eea` (**2.6**): Updated Planner, Coordinator and Tester prompts (minimal task count,
  deployment/service restart inside tasks, report sandbox limitations to user instead of extra
  tasks) and skipped memory pass after a continuation with a single `simple` task.
- `aef1344` (**Verification**): Added 4-task mock scenario matching session `74e9c5c29b96`
  (all 3 bugs found and fixed in **19 turns** vs **30 turns** before: Coordinator 10→4, Planner 1→1,
  Executor 7→7, Tester 7→5, Reviewer 5→2) plus flow tests for pause, `"stoj"`, `Engine::restore`
  restart, try limit and per-task Undo.
- **2.7 measurement (read-only, no code changed):** Inspected Codex Tester rollout
  `01a27469-0803-7ff1-ac65-1f2aeca3ed3b` (9 turns, 75 model calls, 4 tasks): initial 36,010 ctx =
  ~11.4k Codex base/tools + ~3.9k `developer_instructions` + ~2.65k duplicated `AGENTS.md` shared
  rules + ~3.2k seed/prompt + ~13.7k turn-1 tool outputs; 1 persistent session used 164,642 new
  input + 5,002,112 cached input. Fresh Tester session per new task (without full cross-task seed)
  keeps new input comparable (~150k–160k, avoiding cross-task cache-TTL misses) while cutting cache
  reads by ~55–60% (~2.0M vs 5.0M); deduplicating `AGENTS.md` vs `developer_instructions` would
  also save ~2.65k tokens on every Codex call.
- Verified with `NO_COLOR` unset: offline build, strict workspace all-targets Clippy (0 warnings),
  full workspace tests (**911 passed, 0 failed, 2 ignored**; +25 new tests), and `capture_crew`
  (**1 passed**). Installed via `cargo install --offline --locked --path .`; not pushed.

### 2026-12-14 · Follow-up: Planner retry timing, full-goal review scope, Codex Tester fresh session & deduplicated rules, Check::Always comparison
- `1d08086` (**1 — Planner after failed check**): tracked per-task `failed_checks` in
  `src/crew/engine.rs`; on unplanned tasks, the first failed check goes directly to Executor with
  stepped-up effort, while Planner (`plan_retry`) triggers only after the second failed check of
  that task or immediately on Executor `crew_ask(harder: true)`. `plan_retry` now dispatches
  Executor directly without a Coordinator turn (while keeping user message priority and keeping
  plan approval mandatory for new `hard` tasks). Added
  `unplanned_task_calls_planner_only_after_second_failure_or_harder_and_dispatches_retry_directly`.
- `1bb8978` (**2 — Final goal review scope**): kept triggering final review only when the goal
  included a `hard` task, but expanded `goal_review_tasks`, `prompts::final_review`, and
  `crew_diff` to cover all accepted tasks of the current goal (`simple`, `normal`, `hard`) while
  excluding previous goals, listing no-change tasks by title + outcome, and naming exact Plan task
  numbers to open individually whenever `crew_diff` truncates. Updated existing hard-only diff
  assertions and added
  `final_review_covers_all_current_goal_tasks_excludes_previous_goals_and_names_truncated_tasks`.
- `97f0533` (**3 — Approved 2.7 optimizations**):
  - Codex Tester (`src/crew/engine.rs`): tracks `task` on `Live` and `Native`; starts each new
    task in a fresh native session without cross-task transcript seeding (receiving only goal,
    user messages, task, Executor report and changed files), while reusing the session across
    re-checks of the same task. Added
    `codex_tester_starts_fresh_session_per_new_task_without_old_seed_and_reuses_session_on_recheck`.
  - Codex shared rules deduplication (`src/crew/driver/mod.rs`): verified across 25 real Codex
    rollouts (including Coordinator with `skip_host_skill_discovery=true`, Tester, resumed threads,
    and repos with their own `AGENTS.md`) that `$CODEX_HOME/AGENTS.md` (written by `env::sync`
    before every launch) reliably delivers shared rules on start and resume; removed the duplicate
    shared rules from `developerInstructions` (keeping only role prompt + non-Coordinator
    `## Subagent scope`). Added
    `codex_crew_roles_deliver_shared_rules_once_via_agents_md_including_on_resume`.
- `b883955` (**4 — `Check::Always` comparison**): added
  `four_task_plan_scenario_under_always_checks_verifies_thorough_turn_counts` verifying the same
  4-task / 3-bug scenario takes **23 turns** under `Check::Always` (Coordinator 4, Planner 1,
  Executor 7, Tester 6, Reviewer 5) vs **30 legacy** (−6 Coordinator relay turns from 2.4, −1
  Tester rerun after Reviewer fail from 2.3) and **19 under `Check::Auto`**.
- Verified with `NO_COLOR` unset: offline build, strict workspace all-targets Clippy (0 warnings),
  full workspace tests (**916 passed, 0 failed, 2 ignored**; +5 new tests), and `capture_crew`
  (**1 passed**). Installed via `cargo install --offline --locked --path .`; not pushed.

### 2026-12-14 · Development moved to `dev`
- Created `dev` in `~/Projects/frag` from `feat/crew-live` (`0915cb5`). It contains every earlier
  work branch. New work goes there; `AGENTS.md` (Workflow) has the rule.
- An unfinished model and effort picker from 2026-12-12 is kept unmerged in
  `wip/crew-pickers-2026-12-12`; `dev` already has live pickers.
- Workspace tests on `dev`: 916 passed, 0 failed, 2 ignored. Docs only, no code change.
- Open: live crew run compared with the earlier one, removal of the old worktrees, push.

### 2026-12-14 · Local data handling
- Require a dedicated database file. Store, trash and Undo subset, 29 passed. Full workspace checks pending.
- Preserve occupied entries when moving sessions. Same 29 tests passed.
- Check file identity for remembered edits. Permission subset, 15 passed.

### 2026-12-14 · Quota render tests
- Check filled and empty cells in both modes. All four targeted tests pass with and without NO_COLOR.
- Reuse Chat layout until events, catalog, expansion, filter or dimensions change. 24 Chat tests passed. Debug redraw of 2,000 messages fell from 124 ms to 1.6 ms on the same host.

### 2026-12-14 · Terminal input
- Add the mouse setting and terminal mode handoff. 10 focused settings, help and probe checks passed. Pointer dispatch follows.
- Preserve process locks on additional store connections. 20 store tests passed.
- Keep Chat layout across empty refreshes. 25 Chat tests passed.
- Preserve editor job control and custom Ctrl+Z bindings. Key capture regression passed.
- Record visible list, search, settings and dialog controls during layout. Six mouse checks passed, including resize, input placement and modal isolation.
- Connect new crew fields, path suggestions and live pickers to the frame. 10 mouse and new crew checks passed.
- Wire console tabs, panes, wrapped drafts and request buttons. 24 focused tests passed, including question replacement, draft preservation and wheel bounds.
- Ignore queued SGR mouse reports during the terminal background probe. Eight probe tests passed.
- Ignore clipped keys and ambiguous range captions in footers. Two focused regressions passed.
- Keep the crew Help shortcuts visible at 60×16 alongside Shift-drag. Regression passed at four sizes.
- Reserve Settings footer space while editing, confirming or rebinding. All 12 Settings tests passed.
- Let the user leave a previously selected Git mode by clicking Off. Four new crew dialog checks passed.
- Use the displayed text slice for unfocused Folder and Topics clicks. Both offset regressions passed.
- Use the same visible range for keyboard selection, rendering and Attach clicks. Two picker checks passed.
- Check quota fill and track widths and styles, including both endpoints. Four quota tests passed per color mode.
- Refresh one locked patch release. The dependency set is unchanged. Version check passed, along with 938 workspace tests in each color mode.
- Measure wrapped Attach hints before sizing the list. Regression passed down to 32×8.
- Show only offered shortcuts in question and branch prompts. Ten targeted question, header and mouse checks passed.

### 2026-12-14 · Final verification on improve/security-flow-mouse
- Completed independent review and follow-up checks. Documented mouse input, text selection and terminal handoff in README, help and SPEC.
- Offline build and workspace Clippy with all targets and warnings denied passed. Workspace tests passed twice, with 938 passed and two ignored per run, both with NO_COLOR unset and with NO_COLOR=1.
- The separate crew capture passed across 39 scenarios. Compared the layouts with 18 design references. Tested simulated mouse input in tmux and a direct PTY at 160×8, 120×30, 60×16 and 50×30, including resize.
- Open checks include physical terminal selection and the installed-agent catalog test. The verification used isolated fixtures and stubs.

### 2026-12-14 · Follow-up regression checks
- Respect terminal job control and keep a hosted crew running on Ctrl+Z. Three focused tests passed. The PTY test covers direct and sh launches, interactive Bash and an interactive shell with a wrapper, including fg and mouse restoration.

### 2026-12-15 · Follow-up regression checks
- Keep the session file choice across approved atomic saves. Track each operation through normal and late driver reports, including Claude edits and mock writes. All 56 focused permission and driver tests passed.
- Support symlinked data directories for creation, reopening, migration, backups and existing database connections. Clarify file requirements in errors. All 25 focused store, hook and launch tests passed.
- Fall back to an exclusive copy for trash and restore on filesystems without exclusive rename. All ten trash tests passed, including simulated unsupported operations, occupied destinations and cleanup after an interrupted copy.
- Final offline verification passed. Build and workspace Clippy with warnings denied succeeded. Each workspace run passed 953 tests with two ignored, both with NO_COLOR unset and with NO_COLOR=1. The separate crew screen capture passed. The installed-agent catalog test remained skipped.

### 2026-12-15 · Text selection
- Enable terminal motion reports while a mouse button is held. The isolated PTY test failed before the change and passed afterwards in all four launch modes. Background probing now has a queued drag report in its input fixture.
- Add asynchronous clipboard output and terminal fallback. Four tests with isolated mock helpers cover command selection, stdin, timeout, sanitizing, tmux policy, payload size and shutdown.
- Record logical text and display cells when drawing Chat, Plan, Diff, role and session details, list previews, request cards, Help, dialogs and inputs. Drag to copy within one pane, hold at an edge to scroll, double-click a word or triple-click a logical line. Preserve list actions, keyboard bindings and Shift-drag. Cancel actions on drag and discard stale highlights. Updated in-app Help, README and SPEC.
- Independent review led to regression tests for focus changes, modified releases, clipping, numbered rows, badges and clipboard shutdown. Compared crew captures with 18 design references. Private PTY and isolated tmux tests passed at 160x8, 120x30, 60x16 and 50x30 and after resizing back to 120x30. A stub checked clipboard input. A private PTY checked direct OSC 52 and all three tmux policy outcomes without accessing a real clipboard.
- The debug 120x30 TestBackend averaged 1.43 ms per changed frame while dragging across a 2,000-message Chat. Of 200 pointer reports, 100 repeated positions triggered no extra draws.
- All five offline checks passed. Build and workspace Clippy with warnings denied succeeded. Each workspace run passed 973 tests with two ignored, both with NO_COLOR unset and with NO_COLOR=1. The separate crew screen capture passed. The installed-agent catalog, physical Ghostty and real system clipboards remain untested.

### 2026-12-16 · Fixed Antigravity quota slots in Crew
- Show 5h, 7d and 3P 7d in order, including 0% and unavailable values. Wrap compact rows between slots and include the trio in the narrow summary. Keep picker, New session and Usage selection unchanged.
- Offline build and workspace Clippy with warnings denied passed. Workspace tests had 936 passes, 2 ignored and 38 failures with Operation not permitted in the sandbox. All 36 focused tests passed with NO_COLOR=1.
- The separate mock design capture passed. Compared console and narrow references. A private PTY with mock agents and an isolated database copy showed the three slots at 160x50, 160x8, 120x30, 60x16 and 50x30. Sandbox blocked tmux sockets and writes to the install directory. Full unrestricted tests, tmux and installation remain open.

### 2026-12-16 · Short Crew overview
- Reproduced the missing Agy slots at 60x12. Keep the inline Tasks layout when it fits. Otherwise reserve wrapped rows for all three slots, yielding summary space before tabs and input. Preserve the height of short-screen pickers and request cards.
- Extended the running console test with available and unavailable values at 60x12, 44x10, 32x9, 50x8 and 160x8. Checked mock PTY output using an isolated database copy, including three unavailable rows at 32x9. The 50x8 picker details regression found during verification was fixed and its test passed.
- Offline build, all-target Clippy with warnings denied, diff checks and 37 focused NO_COLOR tests passed. Final offline workspace run had 936 passes, 38 sandbox permission failures and 2 ignored. No tmux or installation retry.

### 2026-12-16 · Local prerelease v0.10.0-beta.1
- Includes 205 commits since v0.8.0 before the version bump, with 172 from dev, 31 from the
  security, workflow and mouse branch, and two Crew quota fixes. Only the frag package changes version.
- The redesigned Crew console brings together Chat, Plan, Diff and Roles. New session guides
  you through folder, preset, approvals and change tracking. Continue uses indexed history.
  Transfers and background attachment are retired. Direct agent commands still accept native arguments.
- Roles use live model and effort catalogs and show quota age, context use and usage by task and role.
  Automatic routing adjusts testing and review to task difficulty. Session approvals can cover a file,
  folder reads or a command. Diff previews tracked edits. Choose private snapshots with undo,
  one Git commit per accepted task or no tracking. Teams can share read-only crew snapshots.
- Mouse controls support clicks, wheel scrolling and drag selection within a pane. Release copies
  text across soft wraps. Double-click copies a word and triple-click copies a logical line.
  Reliability fixes cover terminal handoff, database locks, atomic saves and occupied trash paths.
- Crew keeps Antigravity 5h, 7d and 3P 7d in order, distinguishes 0% from unavailable and wraps
  the slots on short screens when they cannot fit inline. Picker ranking stays unchanged.
- Locked offline build, binary version and strict workspace Clippy passed. In each color mode,
  75 focused tests passed. Each workspace run had 936 passes, 38 sandbox permission failures
  and two ignored tests. The separate mock design capture passed for 39 scenarios. Compared
  console and narrow layouts with the references. Private PTY checks covered mouse input, copy
  and quota layouts with mock data. The sandbox denied tmux socket access.
- Independent testing, review and Crew acceptance remain pending before local tagging.
  The installed-agent catalog and system clipboard were not exercised.

### 2026-12-16 · CI on master: git identity, macOS TMPDIR, portable process check
- The master CI run for v0.10.0-beta.1 failed in `cargo test` (the Release workflow passed).
  Ubuntu: 9 git-mode tests found no Git identity; a fresh runner has no `user.name`/`user.email`.
  macOS: `$TMPDIR` sits under the `/var` symlink, which frag's no-follow opens refuse
  ("unsafe path /var", "Not a directory", SQLite CANTOPEN_SYMLINK); one test read `/proc`.
- CI now sets a Git identity and, on macOS, a canonical `TMPDIR`. The process test checks
  liveness with `ps -o stat=` instead of `/proc`.
- Reproduced locally: no identity failed the same tests; a symlinked `TMPDIR` failed 36 tests,
  all among the macOS failures. With the identity: 895 + 9 + 2 + 39 + 29 tests pass, strict
  Clippy clean. `live_quota_changes_in_an_open_console_and_dialogs` failed on macOS only, likely
  timing; watch the next run.
- Open: a crew in a directory under a symlink (for example `/tmp` on macOS) is still refused.
- Follow-up: the next run passed the ubuntu tests, but Clippy 1.100.1 (CI stable) flagged
  `needless_nonzero_get` in `src/crew/engine.rs`; the division now uses the `NonZeroU64` directly.
  Strict Clippy is clean on 1.100.0 and on the local default 1.98.1. The macOS job of that run
  was never picked up by a hosted runner.
- The macOS rerun left 2 of 47 failures: the 108-column diff tests show a temporary path in a
  46-column pane, and `$RUNNER_TEMP` made it too long. macOS CI now uses `realpath /tmp`.
- The next macOS run left 3 failures. Two 108-column diff layouts wrapped the longer
  `/private/tmp/.tmpXXXXXX` path; their fixture now makes its directory without the `.tmp`
  prefix (reproduced with a 12-character TMPDIR on Linux). The undo test read the file while undo
  had displaced it before linking the restored copy; its wait now treats a missing file as
  not yet restored.
- The next macOS run failed one test (`search_enter_routes_input_to_the_new_crew_and_esc_restores_search`):
  "session is already open in another frag window". `is_lock_held` released its probe's shared
  lock only by closing the file, so a child forked meanwhile by another thread kept it until exec
  and the following exclusive acquire failed. The probe now unlocks explicitly, like
  `ActiveSessionLock` on drop. Not reproducible on Linux; watch the next macOS run.
