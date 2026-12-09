# First-Class Workspaces Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Make team workspaces first-class environments in `frag` with top-level TUI switching, default-shared workspace sessions, live in-flight turn/memory sync for multi-day open sessions, workspace-distributed layered instructions & skills, local SQLite `v7` consolidation, and PostgreSQL 19 on `frag-server`.

**Architecture:** `frag-server` adds migration `002_workspace_assets.sql`, admin-only Instructions & Skills APIs + Admin UI tab, and PostgreSQL 19 (`pgvector/pgvector:pg19`). The `frag` client consolidates session workspace/sharing/sync state into SQLite schema `v7`, isolates per-workspace instructions/skills via Claude `--append-system-prompt-file` + `--plugin-dir` (preserving canonical `CLAUDE_CONFIG_DIR` for macOS Keychain) and lightweight symlinked overlays (`env-ws/<ws>/`) for Codex & Agy, routes MCP memory/history strictly to the active workspace, runs a non-blocking live sync worker during launches, and adds first-class workspace switching, sharing, and recovery dialogs to the TUI.

**Tech Stack:** Rust workspace (`frag`, `frag-server`, `frag-privacy`), SQLite (rusqlite WAL), PostgreSQL 19 + `pgvector` (`tokio-postgres`/`deadpool-postgres`), Axum, Ratatui, vanilla HTML/CSS/JS embedded Admin UI.

**Spec:** `docs/superpowers/specs/2026-12-09-workspaces-first-class-design.md`

## Global Constraints

- Never write to `~/.claude`, `~/.codex`, `~/.gemini`, `~/.agents`.
- Never mutate an existing native agent transcript file (Claude JSONL, Codex JSONL, Agy SQLite DB).
- Never leak secrets into git-tracked `~/.config/frag/memory/` (quarantine goes to `~/.local/share/frag/quarantine/` with mode `0600`) or CLI argv (use `curl --config -`).
- Preserve canonical `CLAUDE_CONFIG_DIR` (`env/claude`) for Claude launches so macOS Keychain credentials keep working; isolate Claude workspace skills via `--plugin-dir` and instructions via `--append-system-prompt-file`.
- TUI uses 16 ANSI colors only (`src/tui/theme.rs`); workspace selection in TUI is process-local only (never mutates `config.toml`).
- Do NOT run `cargo fmt` across the crate; hand-format only touched lines.
- All builds/tests run offline: `cargo test --offline --workspace --quiet` and `cargo clippy --offline --workspace --all-targets -- -D warnings` (0 warnings).
- Local DB schema version stays `SCHEMA_VERSION = 7` (all new session columns added idempotently via `add_column` in `migrate_v7` and fresh `SCHEMA`).
- PostgreSQL Docker image is `pgvector/pgvector:pg19` with volume mount `frag_pgdata:/var/lib/postgresql`.

## Review Focus

1. **Path traversal or symlink escape in workspace skill bundles**: Malicious or malformed `files` keys (`../evil`, `/abs/path`, `a/b/c/d/e/too-deep`, null bytes, non-UTF8, missing `SKILL.md`, >32 files, >512 KiB) must be rejected at both `frag-server` API (Task 1) and client disk materialization (Task 3), never writing outside `~/.local/share/frag/workspaces/<ws>/skills/<name>/`.
2. **Concurrent terminals in different workspaces (`Personal` + `frag-team`)**: Launching `frag-team` must never mutate `env/{claude,codex,agy}/skills/`, `env/{codex,agy}/AGENTS.md`, or `config.toml`, and `memory_query`/`memory_write`/`history_search` must resolve from `FRAG_WORKSPACE` / `sessions.workspace` rather than `cfg.workspaces.active` (Tasks 3, 4, 5).
3. **Strict-policy secret hit during live sync of an open shared session**: A secret in turn N must pause upload without mutating the immutable native transcript, set `sync_status = 'secret_blocked'`, avoid flooding the server with retries on every poll tick, and cleanly resume once the user opts into `redact_on_push = 1` or stops syncing on downgrade to `private` (Tasks 3, 4, 5).
4. **Idle multi-day open `rw` session vs teammate takeover**: An idle terminal (>30m without transcript growth) must stop renewing its `rw` lease so teammates are not deadlocked; if the user resumes typing later and `remote.version > local.remote_version` (or another actor holds the lock), live push must set `sync_status = 'conflict'` and preserve local turns without overwriting the server (Task 4).
5. **Offline launch or unreachable `frag-server`**: Pre-launch asset sync timeout/network failure must fall back cleanly to the locally cached `~/.local/share/frag/workspaces/<ws>/` assets and allow launching the agent without crashing (Task 4).

---

### Task 1: PostgreSQL 19 Stack + Server Workspace Assets & `ro` Owner Update

**Files:**
- Create: `crates/frag-server/migrations/002_workspace_assets.sql`
- Modify: `crates/frag-server/docker-compose.yml`
- Modify: `crates/frag-server/src/model.rs`
- Modify: `crates/frag-server/src/store.rs`
- Modify: `crates/frag-server/src/pg.rs`
- Modify: `crates/frag-server/src/api.rs`
- Modify: `crates/frag-server/src/tests.rs` (or inline test module in `crates/frag-server/src/api.rs` / `main.rs`)

**Interfaces:**
- Consumes: `frag_privacy::{Firewall, ScanOptions, ScanPolicy}` (`crates/frag-privacy`), existing `HubStore`, `AuthContext`, `Workspace`, `SharedSessionRecord` in `crates/frag-server`.
- Produces:
  - Migration `002_workspace_assets.sql` (`workspace_instructions`, `workspace_skills`) executed idempotently in `PgStore::connect` right after `001_init.sql`.
  - Model structs in `crates/frag-server/src/model.rs`:
    - `WorkspaceInstructions { workspace_id: String, content: String, version: i64, updated_by: String, updated_at: DateTime<Utc> }`
    - `WorkspaceSkill { workspace_id: String, name: String, description: String, files: BTreeMap<String, String>, version: i64, updated_by: String, created_at: DateTime<Utc>, updated_at: DateTime<Utc> }`
    - `WorkspaceAssetsBundle { instructions: WorkspaceInstructions, skills: Vec<WorkspaceSkill>, etag: String }`
  - `HubStore` trait methods (implemented for both `InMemoryStore` and `PgStore`):
    - `async fn get_workspace_assets(&self, ws_id: &str) -> Result<WorkspaceAssetsBundle, StoreError>`
    - `async fn upsert_workspace_instructions(&self, ws_id: &str, content: String, actor: &str) -> Result<WorkspaceInstructions, StoreError>`
    - `async fn upsert_workspace_skill(&self, ws_id: &str, name: String, description: String, files: BTreeMap<String, String>, actor: &str) -> Result<WorkspaceSkill, StoreError>`
    - `async fn delete_workspace_skill(&self, ws_id: &str, name: &str) -> Result<bool, StoreError>`
  - HTTP API endpoints:
    - `GET /v1/workspaces/{ws}/assets` (any member `ro`/`rw`/`admin`; supports `If-None-Match` -> `304 Not Modified`)
    - `PUT /v1/workspaces/{ws}/instructions` (`admin` only; max 256 KiB; Gate 2 firewall scan; audit `instructions.update`)
    - `PUT /v1/workspaces/{ws}/skills/{name}` (`admin` only; validates name `^[a-z0-9][a-z0-9_-]{0,63}$`, file keys safe relative depth <= 4 no `..` no leading `/`, requires `"SKILL.md"`, <= 32 files, <= 512 KiB total; Gate 2 scan on all files; audit `skill.upsert`)
    - `DELETE /v1/workspaces/{ws}/skills/{name}` (`admin` only; audit `skill.delete`)
    - Updated `PUT /v1/workspaces/{ws}/sessions/{id}`: for `access_mode == "ro"`, allow update when caller is `admin` OR caller has role `rw` and `actor == session.shared_by` (no lock token required for `ro`); reject all other callers with `403`.
  - Docker compose `pgvector/pgvector:pg19` + `frag_pgdata:/var/lib/postgresql`.

- [ ] **Step 1: Write failing tests in `crates/frag-server`**
  Add tests verifying:
  - `assets_admin_crud_etag_and_rbac`: `admin` sets instructions + upserts skill -> `ro`/`rw` `GET /v1/workspaces/{ws}/assets` gets `200` + `ETag` -> repeat with `If-None-Match` gets `304`; `ro` and `rw` calling `PUT` instructions / `PUT` skill / `DELETE` skill get `403`.
  - `assets_gate2_firewall_and_path_validation`: secret in instructions or skill returns `422` under `strict` (and redacts under `redact`); path traversal (`../x`, `/etc/passwd`, `a/b/c/d/e/f.md`), missing `SKILL.md`, bad skill name (`Bad Name`), >32 files, or >512 KiB returns `400`.
  - `ro_session_owner_can_update_others_get_403`: `rw` actor `@alice` shares `ro` session -> `@alice` can `PUT` updated turns (version increments), `@bob` (`rw`) gets `403`, `admin` can `PUT`.

- [ ] **Step 2: Run `cargo test --offline -p frag-server` to verify tests fail**
  Expected: compile failure / missing routes & store methods.

- [ ] **Step 3: Implement migration, PG 19 compose, models, `HubStore` (`InMemoryStore` + `PgStore`), and API handlers**
  - Create `crates/frag-server/migrations/002_workspace_assets.sql` per Spec §5.2.
  - Embed `MIGRATION_002` in `crates/frag-server/src/pg.rs` and execute in `PgStore::connect`.
  - Update `crates/frag-server/docker-compose.yml` to `pgvector/pgvector:pg19` and `frag_pgdata:/var/lib/postgresql`.
  - Compute deterministic `etag` in `WorkspaceAssetsBundle` via SHA-256 over `instructions.version` + sorted `(skill.name, skill.version)` pairs (quoted `"<hex>"`).
  - Extract skill `description` automatically from `SKILL.md` frontmatter if not provided in request body.
  - Enforce Gate 2 scan (`Firewall` with workspace `extra_patterns` & `secret_policy`) on instructions and all skill files; return `422` with masked findings under `strict`, or redacted text under `redact`.
  - Extend `update_session` in `api.rs`, `store.rs`, and `pg.rs` for `ro` owner updates.

- [ ] **Step 4: Run tests & clippy**
  Run: `cargo test --offline -p frag-server --quiet && cargo clippy --offline -p frag-server --all-targets -- -D warnings`
  Expected: all tests PASS, 0 warnings.

- [ ] **Step 5: Commit**
  `git commit -m "feat(server): add pg19 stack, workspace assets API, and ro owner updates"`

---

### Task 2: Admin Web UI Assets Tab (`crates/frag-server/assets/admin.html`)

**Files:**
- Modify: `crates/frag-server/assets/admin.html`

**Interfaces:**
- Consumes: Task 1 endpoints `GET /v1/workspaces/{ws}/assets`, `PUT /v1/workspaces/{ws}/instructions`, `PUT /v1/workspaces/{ws}/skills/{name}`, `DELETE /v1/workspaces/{ws}/skills/{name}` (using existing `api()` helper and `isGlobalAdmin()` / `isWorkspaceAdmin()` role checks).
- Produces: Workspace **Assets** tab in embedded Admin Web UI with:
  - **Workspace Instructions** markdown textarea, version/updated_by metadata, `Save Instructions` button (disabled/hidden for non-admin), inline Gate 2 `422` finding display.
  - **Workspace Skills** table (`name`, `description`, file count, `version`, `updated_by`) + `Add Skill` / `Edit` / `Delete` modal supporting `name`, `SKILL.md` body, and dynamic add/remove of extra relative text files, with inline validation & Gate 2 `422` finding display.

- [ ] **Step 1: Verify existing `admin.html` tab structure and role helpers**
  Inspect tab buttons, pane switching (`switchWsTab`), modal helpers, and `escapeHtml` usage so new UI strictly avoids XSS (`textContent` / `escapeHtml`) and matches the existing design language.

- [ ] **Step 2: Add Assets tab markup, CSS, and JS handlers in `crates/frag-server/assets/admin.html`**
  - Add `Assets` workspace sub-tab beside `Knowledge`, `Sessions`, `Tokens`, `Settings`, `Audit`.
  - Load assets lazily on tab open (`loadWorkspaceAssets(ws)`).
  - Non-admin (`ro`/`rw`) users see instructions and skills read-only; `admin` gets full edit/save/add/delete controls.

- [ ] **Step 3: Add smoke assertion in `crates/frag-server` tests**
  Verify `GET /admin` HTML contains `Assets` tab / `/instructions` / `/skills` hooks and compiles cleanly.

- [ ] **Step 4: Run tests & clippy**
  Run: `cargo test --offline -p frag-server --quiet && cargo clippy --offline -p frag-server --all-targets -- -D warnings`
  Expected: PASS, 0 warnings.

- [ ] **Step 5: Commit**
  `git commit -m "feat(server): add workspace Assets (instructions & skills) tab to Admin UI"`

---

### Task 3: Local SQLite Schema `v7` Consolidation, Keys Config, Quarantine, and Client Assets Sync

**Files:**
- Modify: `src/store.rs`
- Modify: `src/config.rs`
- Modify: `src/workspace.rs`
- Modify: `src/memory/index.rs`

**Interfaces:**
- Consumes: Task 1 `GET/PUT/DELETE` workspace assets API, `frag_privacy::Firewall`.
- Produces:
  - `src/store.rs` (keeping `SCHEMA_VERSION = 7`):
    - New columns on `sessions` (in `SCHEMA` + idempotent `add_column` in `migrate_v7`):
      `workspace TEXT NOT NULL DEFAULT 'personal'`, `share_mode TEXT NOT NULL DEFAULT 'private'`, `remote_snap_id TEXT`, `remote_version INTEGER NOT NULL DEFAULT 0`, `last_synced_item_id INTEGER NOT NULL DEFAULT 0`, `sync_status TEXT NOT NULL DEFAULT ''`, `redact_on_push INTEGER NOT NULL DEFAULT 0`.
    - Index `idx_sessions_workspace ON sessions(workspace, updated_at DESC)`.
    - `SessionRow` fields: `workspace: String`, `share_mode: String`, `remote_snap_id: Option<String>`, `remote_version: i64`, `last_synced_item_id: i64`, `sync_status: String`, `redact_on_push: bool`.
    - `SessionFilter` field: `pub workspace: Option<String>` (when `Some(ws)`, restricts `list_sessions` and `view_counts_for_workspace` to `sessions.workspace = ws`).
    - New `Store` methods:
      - `pub fn create_session_in(&self, title: &str, workspace: &str, share_mode: &str) -> Result<String>`
      - `pub fn set_session_workspace_sync(&self, sid: &str, share_mode: &str, remote_snap_id: Option<&str>, remote_version: i64, last_synced_item_id: i64) -> Result<()>`
      - `pub fn set_session_sync_status(&self, sid: &str, status: &str) -> Result<()>`
      - `pub fn set_session_redact_on_push(&self, sid: &str, redact: bool) -> Result<()>`
      - `pub fn session_by_remote_snap(&self, workspace: &str, snap_id: &str) -> Result<Option<SessionRow>>`
      - `pub fn session_max_item_id(&self, sid: &str) -> Result<i64>`
      - `pub fn search_in_workspace(&self, query: &str, workspace: Option<&str>, limit: usize) -> Result<Vec<SearchHit>>` (existing `search` delegates with `workspace: None` or callers pass workspace).
      - `pub fn view_counts_for_workspace(&self, workspace: Option<&str>) -> Result<[usize; 4]>`
  - `src/config.rs`:
    - `Paths::workspace_dir(&self, ws: &str) -> PathBuf` (`~/.local/share/frag/workspaces/<ws>`), `Paths::workspace_env_root(&self, ws: &str) -> PathBuf` (`~/.local/share/frag/env-ws/<ws>`), `Paths::quarantine_dir(&self) -> PathBuf` (`~/.local/share/frag/quarantine`).
    - `KeyAction::Workspace` (default `"w"`, title `"Switch workspace"`), `KeyAction::Share` (default `"p"`, title `"Share / recovery"`), fields `workspace: String`, `share: String` on `KeysCfg` + conflict checks.
  - `src/workspace.rs`:
    - `pub struct WorkspaceAssetsMeta { pub instructions_version: i64, pub etag: String, pub synced_at: i64, pub skills: Vec<WorkspaceSkillMeta> }`
    - `pub fn workspace_instructions_path(paths: &Paths, ws: &str) -> PathBuf`
    - `pub fn workspace_skills_dir(paths: &Paths, ws: &str) -> PathBuf`
    - `pub fn load_workspace_assets_meta(paths: &Paths, ws: &str) -> WorkspaceAssetsMeta`
    - `pub fn sync_workspace_assets(paths: &Paths, cfg: &Config, ws_name: &str, timeout_secs: Option<u64>) -> Result<bool>` (supports `If-None-Match` -> `304`, strictly validates skill names & relative paths before materializing with `0644`, prunes removed skills, writes `assets.json` + `instructions.md`; also called inside `sync_workspace_with_token`!)
    - `pub fn set_workspace_instructions(paths: &Paths, cfg: &Config, ws_name: &str, content: &str) -> Result<i64>`
    - `pub fn push_workspace_skill(paths: &Paths, cfg: &Config, ws_name: &str, dir: &Path) -> Result<(String, i64)>`
    - `pub fn delete_workspace_skill(paths: &Paths, cfg: &Config, ws_name: &str, skill_name: &str) -> Result<()>`
    - `pub fn write_quarantine_note(paths: &Paths, ws_name: &str, title: &str, body: &str, findings: &[String]) -> Result<PathBuf>` (writes strictly inside `~/.local/share/frag/quarantine/` with mode `0600`).
    - `pub fn sync_local_shared_session(store: &Store, paths: &Paths, cfg: &Config, sid: &str) -> Result<LivePushOutcome>` (handles initial share vs incremental `PUT`, `ro` owner updates, `rw` lock check/re-acquire, `strict` -> `SecretBlocked` + `sync_status = "secret_blocked"`, `redact`/`redact_on_push` -> sanitized upload, remote divergence -> `Conflict` + `sync_status = "conflict"`).
    - `pub fn pull_or_fast_forward_session(store: &Store, paths: &Paths, cfg: &Config, ws_name: &str, snap_id: &str, agent: AgentKind, cwd: &Path, acquire_rw_lock: bool) -> Result<PullOrResumeOutcome>` (implements clean fast-forward when `remote.version > local.remote_version` with no unsynced local turns, or returns `Diverged` when unsynced local turns exist).
  - `src/memory/index.rs`:
    - `resolve_workspace_for_query` uses explicit arg or `FRAG_WORKSPACE` env (no longer relying on mutable `cfg.workspaces.active` for multi-terminal safety).

- [ ] **Step 1: Write failing tests in `src/store.rs`, `src/config.rs`, and `src/workspace.rs`**
  - `store::v6_to_v7_migration_adds_session_workspace_columns`: open v6 schema DB -> run `Store::open` -> verify `workspace='personal'`, `share_mode='private'`, `remote_snap_id=NULL`, `sync_status=''`, `redact_on_push=0`, and `search_in_workspace` strictly isolates workspaces (Review Focus #2).
  - `config::keys_default_workspace_and_share_no_conflict`: verify `KeysCfg::default()` has `w` (`Workspace`) and `p` (`Share`) with zero conflicts.
  - `workspace::materialize_skills_rejects_traversal_and_prunes_stale`: verify `../escape`, `/abs`, missing `SKILL.md` are rejected, valid skills materialize with `0644`, and deleted skills are pruned on next sync (Review Focus #1).
  - `workspace::write_quarantine_note_uses_0600_outside_config_dir`: verify file lands in `paths.quarantine_dir()` with mode `0600`, never in `paths.memory_dir()`.
  - `workspace::sync_local_shared_session_secret_blocked_and_redact_recovery`: verify `strict` secret sets `sync_status="secret_blocked"` without mutating native transcript, and enabling `redact_on_push=true` allows clean upload (Review Focus #3).

- [ ] **Step 2: Run targeted `cargo test --offline` to verify tests fail**

- [ ] **Step 3: Implement schema `v7`, `KeysCfg`, `Paths`, assets sync/materialization, quarantine helper, and `sync_local_shared_session` / `pull_or_fast_forward_session`**

- [ ] **Step 4: Run full crate tests & clippy**
  Run: `cargo test --offline --workspace --quiet && cargo clippy --offline --workspace --all-targets -- -D warnings`
  Expected: PASS, 0 warnings.

- [ ] **Step 5: Commit**
  `git commit -m "feat: consolidate workspace session state into v7, keys, quarantine, and asset sync"`

---

### Task 4: Hybrid Per-Launch Isolation, Live In-Flight Sync, Workspace Memory/History Routing, and CLI

**Files:**
- Modify: `src/render.rs`
- Modify: `src/env.rs`
- Modify: `src/adapters/mod.rs`
- Modify: `src/adapters/claude.rs`
- Modify: `src/adapters/codex.rs`
- Modify: `src/adapters/agy.rs`
- Modify: `src/launch.rs`
- Modify: `src/mcp.rs`
- Modify: `src/memory/capture.rs`
- Modify: `src/cli.rs`
- Modify: `src/main.rs`

**Interfaces:**
- Consumes: Task 3 `Store` workspace session methods, `workspace::sync_workspace_assets`, `workspace::sync_local_shared_session`, `workspace::write_quarantine_note`, `Paths::workspace_env_root`.
- Produces:
  - `render::workspace_instructions(paths: &Paths, cfg: &Config, agent: AgentKind, ws: &str) -> String` (Personal `AGENTS.md` + agent overlay + Workspace preamble + synced `instructions.md`, plus Codex subagents section when `agent == Codex`).
  - `env::prepare_workspace_launch(paths: &Paths, cfg: &Config, agent: AgentKind, ws: &str) -> Result<WorkspaceLaunchEnv>`:
    - For `Claude`: leaves `CLAUDE_CONFIG_DIR = env/claude` untouched; renders `generated/ws/<ws>/claude/instructions.md` and (when workspace has >= 1 skill) builds `generated/ws/<ws>/claude-plugin/` (`.claude-plugin/plugin.json` + `skills/<name>` symlinks) returned as `plugin_dir`.
    - For `Codex`: builds symlinked overlay `env-ws/<ws>/codex/` (symlinks every entry of `env/codex/` except `skills` and `AGENTS.md`), writes `AGENTS.md` with layered instructions, links personal + plugin + workspace skills into `skills/` (workspace wins on name collision), returns `home_override = Some(env-ws/<ws>/codex)`.
    - For `Agy`: builds symlinked overlay `env-ws/<ws>/agy/` (`.gemini/antigravity-cli` symlinked to canonical; `.gemini/config/{agents,projects,mcp_config.json}` symlinked to canonical; `.gemini/config/skills/` merges personal + workspace with workspace winning; `.gemini/AGENTS.md` holds layered instructions), returns `home_override = Some(env-ws/<ws>/agy)`.
  - `adapters::LaunchRequest`: adds `pub workspace: Option<String>` and `pub home_override: Option<PathBuf>`.
    - All 3 adapters export `FRAG_WORKSPACE=<ws>` when `workspace` is `Some(ws)` (and Claude adds `--workspace <ws>` to `frag mcp` args and adds `memory_topic`, `workspace_sessions`, `workspace_session_read` to `--allowedTools`).
  - `launch::launch_with_pty` / `launch`:
    - Looks up `sessions.workspace` & `sessions.share_mode` for `spec.session_id`.
    - For `ws != "personal"`: runs quick conditional `sync_workspace_assets(..., Some(2))` (offline fallback to cached copy, Review Focus #5); calls `env::prepare_workspace_launch`; spawns non-blocking live background sync thread (`mpsc::sync_channel(1)` + `AtomicBool` shutdown):
      - Debounced 20s / 60s max lag live `sync_local_shared_session` push (skips repeated server attempts while `sync_status == "secret_blocked"` until user enables `redact_on_push`).
      - Debounced 30s live `capture_session_zero_llm` + background LLM capture when `>= min_llm_turns` new turns arrived.
      - Activity-aware `rw` lock heartbeat: renews lease every 5m only when transcript grew within last 30m (Review Focus #4).
    - On exit: joins live worker, runs final ingest, runs final `sync_local_shared_session` flush, releases `rw` lock (`unlock_session`), runs final capture.
  - `src/mcp.rs`:
    - Resolves active workspace from `--workspace` / `FRAG_WORKSPACE` / SQLite `sessions.workspace` for `FRAG_SESSION_ID`.
    - `memory_write`: defaults to active workspace when inside workspace `W` (unless caller passes `workspace: "personal"`); quarantines secrets to `write_quarantine_note` (`0600`), never `~/.config/frag/memory/`.
    - `memory_query` / `memory_topic` / `workspace_sessions` / `workspace_session_read`: default to active workspace `W`.
    - `history_sessions` / `history_search` (Decision 1A): strictly scoped to active workspace `W` (or `"personal"` in Personal sessions) unless explicit `workspace: "all"` is passed.
  - `src/memory/capture.rs`:
    - Reads `sessions.workspace`; when `W != "personal"`, publishes extracted candidates directly to `W` (regardless of `ws.projects`) and does NOT duplicate into git-tracked `~/.config/frag/memory/`; secrets quarantine to `write_quarantine_note` (`0600`).
  - `src/cli.rs` & `src/main.rs`:
    - `frag new` accepts `--workspace <ws>` and `--share rw|ro|private` (default `rw` in writable workspace, `private` otherwise).
    - `frag ls` accepts `--workspace <ws>`.
    - `frag workspace instructions set/get`, `frag workspace skill push/ls/rm`, `frag workspace assets sync`.
    - `frag mcp` accepts `--workspace <ws>`.

- [ ] **Step 1: Write failing tests covering isolation, routing, and live sync**
  - `env::prepare_workspace_launch_isolates_concurrent_workspaces`: verify Claude keeps canonical `CLAUDE_CONFIG_DIR` + generates `--plugin-dir` + layered instructions; Codex & Agy overlays symlink canonical auth/transcripts while keeping `Personal` `env/{codex,agy}/skills/` and `AGENTS.md` completely untouched, and workspace skill overrides same-name personal skill (Review Focus #2).
  - `adapters::claude_allowed_tools_and_frag_workspace_env`: verify `FRAG_WORKSPACE` env on Claude/Codex/Agy and all 12 MCP tools in Claude `--allowedTools`.
  - `mcp::workspace_session_isolates_history_and_routes_memory_write`: verify inside `FRAG_WORKSPACE=team-a`, `history_search` & `history_sessions` return only `team-a` sessions (excluding `personal` and `team-b`), `memory_write` defaults to `team-a`, and secret quarantine writes to `quarantine/` not `memory/` (Review Focus #2 & Decision 1A).
  - `capture::workspace_session_auto_publishes_without_duplicating_personal`: verify capture on a session with `workspace="team-a"` targets `team-a` directly and skips writing personal `~/.config/frag/memory/`.
  - `launch::live_sync_worker_heartbeat_stops_when_idle_and_offline_launch_uses_cache`: unit-test the live sync state machine (debounce trigger, `secret_blocked` pause without retry spam, 30m idle stops lock renewal, remote divergence sets `conflict`, offline asset sync falls back cleanly) (Review Focus #3, #4, #5).

- [ ] **Step 2: Run targeted tests to verify failures**

- [ ] **Step 3: Implement `render.rs`, `env.rs`, `adapters/`, `launch.rs`, `mcp.rs`, `capture.rs`, `cli.rs`, `main.rs`**

- [ ] **Step 4: Run full workspace tests & clippy**
  Run: `cargo test --offline --workspace --quiet && cargo clippy --offline --workspace --all-targets -- -D warnings`
  Expected: PASS, 0 warnings.

- [ ] **Step 5: Commit**
  `git commit -m "feat: add hybrid workspace launch isolation, live sync worker, and workspace MCP/capture routing"`

---

### Task 5: First-Class Workspaces TUI, Settings `Workspaces` Tab, and Documentation

**Files:**
- Modify: `src/settings.rs`
- Modify: `src/tui/app.rs`
- Modify: `src/tui/ui.rs`
- Modify: `src/tui/mod.rs`
- Modify: `src/tui/tests.rs`
- Modify: `SPEC.md`
- Modify: `PROGRESS.md`

**Interfaces:**
- Consumes: Task 3 & 4 `Store` (`workspace` filter, `view_counts_for_workspace`, `search_in_workspace`, `create_session_in`, `set_session_redact_on_push`), `KeyAction::Workspace` (`w`), `KeyAction::Share` (`p`), `workspace::{sync_workspace_with_token, pull_or_fast_forward_session, sync_local_shared_session, load_workspace_assets_meta}`.
- Produces:
  - Top bar workspace pills (`[Personal]` `[frag-team]` ...) with process-local `App::workspace: String` (default `"personal"`), cycled by `KeyAction::Workspace` (`w`); narrow-width responsive degradation.
  - Unified team workspace session list showing local sessions (`sessions.workspace == W`) merged with unpulled `shared_sessions_cache` rows (`MODE`: `rw`/`ro`/`priv`, `LOCK`: `@actor`/`—`, `sync_status` badges `secret blocked` / `conflict`).
  - `NewForm`: 4th `Sharing` field when `app.workspace != "personal"` (`Shared (rw)` default for `rw`/`admin` | `Shared (ro)` | `Private`; locked `Private` for `ro`).
  - `Dialog::PullRemote` (2-field `Agent` + `Folder` picker before locking/pulling an unpulled remote `rw` session), `Dialog::Divergence` (`Pull latest remote & archive local` vs `Keep local as private fork`), `Dialog::ShareSession` (share private session into workspace OR recover `secret_blocked` session via `Enable redact-on-push` / `Downgrade to private`).
  - `KeyAction::Refresh` (`R`) refreshes local index AND syncs active remote workspace when `app.workspace != "personal"`.
  - `/` Search strictly scoped to `app.workspace` (Decision 1A), including unpulled `shared_sessions_cache` matches inside `W`.
  - `settings::Tab::Workspaces`: lists joined workspaces (URL, role, auto_publish, synced notes/sessions/skills count, instructions active flag, `R` sync).
  - Updated `SPEC.md` and dated entry in `PROGRESS.md`.

- [ ] **Step 1: Write failing TUI & settings tests in `src/tui/tests.rs`**
  - `workspace_switcher_cycles_and_filters_sessions_without_mutating_config`: verify `w` switches between `Personal` and remote workspace, filters list + counts, and never writes `config.toml`.
  - `new_form_in_workspace_defaults_to_shared_rw_and_ro_locks_private`: verify `NewForm` in `rw` workspace defaults to `Shared (rw)` and cycles `Shared (rw)` -> `Shared (ro)` -> `Private`; in `ro` workspace defaults to `Private`.
  - `workspace_search_isolates_to_active_workspace`: verify `/` inside `frag-team` returns only `frag-team` local + cached remote sessions, excluding `Personal` (Decision 1A).
  - `share_key_opens_secret_blocked_recovery_and_enables_redact`: verify pressing `p` on a `secret_blocked` session opens recovery dialog and selecting redact sets `redact_on_push = true` (Decision 2A).
  - `settings_workspaces_tab_displays_joined_workspace_and_assets`: verify `Tab::Workspaces` renders workspace URL, role, notes/sessions/skills counts.
  - Render smoke tests at sizes `160x8`, `120x30`, `60x16`, `50x30` with remote workspaces configured (no panic, pills stay visible/graceful).

- [ ] **Step 2: Run `cargo test --offline tui` to verify failures**

- [ ] **Step 3: Implement `settings.rs`, `src/tui/{app,ui,mod}.rs`, `SPEC.md`, `PROGRESS.md`**

- [ ] **Step 4: Run full workspace tests, clippy, and tmux visual verification**
  Run: `cargo test --offline --workspace --quiet && cargo clippy --offline --workspace --all-targets -- -D warnings`
  Expected: PASS, 0 warnings.

- [ ] **Step 5: Commit**
  `git commit -m "feat(tui): add first-class workspaces switcher, unified sessions, sharing/recovery dialogs, and docs"`

---

### Task 6: Final Whole-Branch Review, Isolated Real-Agent Verification, Local DB v6->v7 Migration & Install, and Oracle PG 19 Deployment

**Files:**
- No planned feature code changes (only review fixes if found).

- [ ] **Step 1: Whole-branch final review**
  Dispatch `code-reviewer` (`inherit` model) over `26235a9..HEAD` checking security, concurrency, RBAC, macOS safety, and spec compliance. Fix any Critical/Important findings in one wave and re-verify.

- [ ] **Step 2: Live isolated verification**
  - Run `frag-server --memory-only` + `frag` CLI/MCP in a temp `XDG_CONFIG_HOME`/`XDG_DATA_HOME` verifying assets CRUD, sync, layered instructions/skills generation, and live session share/lock/update.
  - Check TUI rendering in tmux across `160x8`, `120x30`, `60x16`, `50x30`.

- [ ] **Step 3: Local DB v6->v7 clean migration & `frag` install**
  - Test v6 rollback + v7 re-upgrade on a temporary copy of `~/.local/share/frag/frag.db` first (verify session & memory counts intact).
  - Back up live `~/.local/share/frag/frag.db` to `~/.local/share/frag/frag.db.bak.<epoch>` (`0600`), roll `user_version` back to `6`, install new `frag` (`cargo install --offline --locked --path .`), and verify clean upgrade to `v7` with all sessions and notes intact.

- [ ] **Step 4: Deploy PostgreSQL 19 + updated `frag-server` on Oracle**
  - Dump `admin_users`, `workspaces`, `tokens` from current Oracle PG 17 container before swapping.
  - Sync updated repo files to `/home/ubuntu/frag-server`, stop stack, recreate `frag_pgdata` volume with `pgvector/pgvector:pg19` + `/var/lib/postgresql`, start stack, restore `admin_users`/`workspaces`/`tokens` (keeping user's existing admin password, `frag-team`, and token working seamlessly!).
  - Verify `/health` (`ok: true`, `pgvector: true`, `setup_complete: true`), verify PG version is `19.x`, and verify local `frag workspace sync` succeeds against Oracle.
