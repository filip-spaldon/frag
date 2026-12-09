# First-Class Workspaces in `frag` — Design Document

Date: 2026-12-09
Branch: `feat/team-workspaces`
Status: Ready for approval

## 1. Intent & Why

Team workspaces currently exist in `frag` only as a secondary CLI/MCP layer and a filter inside Settings -> Memory. To feel natural for daily team work, `frag` needs workspaces as first-class environments alongside `Personal`:

- Switching into a workspace (e.g. `frag-team`) shows that workspace's sessions right in the main TUI list (both your own workspace sessions and teammates' shared sessions).
- Starting a session inside a workspace defaults to shared (`Shared (rw)` for `rw`/`admin` members, `Private` for `ro` members), with an explicit choice at creation time.
- Everything learned inside a workspace session (team rules, decisions, gotchas — via `memory_write` or auto-capture) uploads automatically to the workspace server, guarded by the dual-gate secret firewall.
- Users often leave agent terminals open for days without exiting, so shared-session turns, auto-captured memories, and `rw` locks must stay fresh **live while the session is running**, not only on exit.
- A workspace distributes shared instructions (`AGENTS.md` additions) and skills (`SKILL.md` bundles) to every member automatically, layered on top of each user's `Personal` setup, with zero manual installation and zero cross-workspace leakage across concurrent terminals.

## 2. Goals, Non-Goals, Anti-Goals

### Goals
1. **Workspaces as top-level TUI scopes**: `[Personal]` + every joined remote workspace in the main header (`w` to switch), displaying unified local + remote team sessions with `rw` / `ro` / `priv` and `@lock` indicators.
2. **Workspace-native session creation (`NewForm`)**: Inside a remote workspace, `n` adds a `Sharing` selector (`Shared (rw)` | `Shared (ro)` | `Private`; default `Shared (rw)` when user role is `rw`/`admin`, `Private` when `ro`).
3. **Live in-flight sync for long-lived sessions**: Non-blocking background sync during active sessions handles incremental shared-session turn uploads, live auto-capture memory uploads, and activity-aware `rw` lock heartbeats — plus a final flush + unlock on exit.
4. **Automatic workspace memory routing**: Both `frag mcp` (`memory_write` / `memory_query`) and `auto_capture` know the active session's workspace (`FRAG_WORKSPACE` env + SQLite `sessions.workspace`) and automatically upload workspace memories through Gate 1 + Gate 2 secret filters.
5. **Workspace-distributed instructions & skills (Option A)**: Layered on top of `Personal` (personal + workspace; same-name workspace skill overrides personal), editable by `admin` only (Admin Web UI + CLI), synced automatically via `frag workspace sync` and pre-launch checks.
6. **Clean schema & infrastructure**:
   - Fold all new local session columns into SQLite **schema `v7`** (no `v8` before release; safely migrate the developer's existing live v7 DB back to v6 after backup so `v7` runs cleanly).
   - Upgrade `frag-server` Docker stack from PostgreSQL 17 to **PostgreSQL 19** (`pgvector/pgvector:pg19`, `pgvector 0.8.7`, `/var/lib/postgresql` volume mount).

### Non-Goals
- Multi-editor real-time collaborative editing of the same session simultaneously (single-editor exclusive `rw` lease remains the model).
- Allowing `ro` or `rw` non-admin members to edit workspace-wide instructions or skills (security boundary: `admin` only).
- Executing arbitrary binaries/hooks downloaded from a server without explicit admin trust; workspace skills are declarative bundles (`SKILL.md` + text reference files, no executable auto-run hooks).
- Adding GitHub Copilot CLI (tracked separately as Phase 5 of `team_knowledge_plan.md`).

### Anti-Goals
- **No secret leaks on auto-upload**: Automatic session and memory uploads MUST pass Gate 1 (`frag-privacy`) locally and Gate 2 on `frag-server`; under `strict` policy a finding blocks upload and notifies the user locally rather than uploading raw secrets.
- **No cross-workspace bleed**: Opening a `frag-team` session must never inject team skills or instructions into an already-open `Personal` or `other-team` session.
- **No extra logins**: Users log in to Claude, Codex, and Agy once inside `frag`'s canonical homes — never once per workspace.
- **No PTY typing lag**: Live sync network/LLM work must never run synchronously on the PTY relay thread.
- **No multi-day lock deadlocks**: Leaving an idle terminal open for days must not permanently lock a shared `rw` session against teammates.
- **Non-invasive rule preserved**: Never write to `~/.claude`, `~/.codex`, `~/.gemini`, `~/.agents`.

## 3. Constraints

- **macOS Keychain compatibility**: Claude Code derives its macOS Keychain credential slot from a SHA-256 hash of `CLAUDE_CONFIG_DIR`. Changing `CLAUDE_CONFIG_DIR` per workspace would break Claude auth on macOS. Therefore Claude MUST keep its canonical `CLAUDE_CONFIG_DIR`.
- **Agent discovery mechanisms**:
  - **Claude**: Supports `--append-system-prompt-file` and `--plugin-dir` per launch (already wired in `src/adapters/claude.rs`).
  - **Codex**: Supports `-c developer_instructions=...` per launch, reads skills from `$CODEX_HOME/skills/`.
  - **Agy**: Reads rules from `$HOME/.gemini/AGENTS.md` and skills from `$HOME/.gemini/config/skills/` (using `HOME` override).
- **PostgreSQL 18+/19 Docker layout**: Official `postgres:18+` / `pgvector/pgvector:pg19` images mount the persistent volume at `/var/lib/postgresql` (internal `PGDATA=/var/lib/postgresql/19/docker`), not `/var/lib/postgresql/data`.
- **Existing `frag` hard rules**: 16 ANSI colors in TUI, `cargo test --offline` + `cargo clippy --offline` baseline 0 warnings, no `cargo fmt` across crate, secrets off argv (`curl --config -`).

## 4. Approaches Considered

### Approach 1 (Selected): Hybrid Per-Launch Isolation
- **Claude**: Keeps canonical `CLAUDE_CONFIG_DIR` (`env/claude`). Injects layered instructions via `--append-system-prompt-file generated/ws/<ws>/claude/instructions.md` and layered workspace skills via `--plugin-dir generated/ws/<ws>/claude-plugin/` (containing `.claude-plugin/plugin.json` + symlinks to workspace skills).
- **Codex & Agy**: Lightweight symlinked per-workspace overlay directories (`~/.local/share/frag/env-ws/<ws>/codex` and `env-ws/<ws>/agy`) where canonical auth, transcripts/conversations, caches, and settings are symlinked into `env/{codex,agy}`, while only `skills/` (personal + workspace symlinks) and `AGENTS.md` (personal + overlay + workspace) are materialized per workspace.
- **Trade-offs**: ~150 LOC of overlay maintenance in `env.rs`/`launch.rs`, in exchange for full multi-terminal concurrency safety (`Personal` + `frag-team` open simultaneously), 100% macOS Keychain compatibility, zero extra logins, and unchanged transcript ingestion paths.

### Approach 2 (Rejected): In-Place Agent Home Switching
- Mutate the single `env/{claude,codex,agy}/skills/` and `AGENTS.md` right before each launch.
- **Why rejected**: Fails the concurrent-terminal anti-goal — opening a `frag-team` terminal mutates `skills/` and `AGENTS.md` underneath an open `Personal` or second workspace terminal.

### Approach 3 (Rejected): Full Separate Agent Homes per Workspace
- Duplicate full `env-ws/<ws>/{claude,codex,agy}` homes with no shared auth/transcript symlinks.
- **Why rejected**: Forces users to log in separately to every agent in every workspace, duplicates plugins/themes, and fragments ingest paths.

## 5. Detailed Design

### 5.1 PostgreSQL 19 Stack (`crates/frag-server/`)
- Update `crates/frag-server/docker-compose.yml`:
  - `image: pgvector/pgvector:pg19`
  - Volume mount: `frag_pgdata:/var/lib/postgresql`
  - Update header comments and docs (`SPEC.md`, `PROGRESS.md`).
- **Oracle deployment migration**: Because the live Oracle workspace currently has 0 notes and 0 shared sessions, recreate the empty `frag_pgdata` volume with `pg19` (preserving `.env`), re-run initial setup (or dump/restore `admin_users`/`workspaces`/`tokens` via `pg_dump` before swapping so the user's existing admin password, `frag-team`, and token keep working seamlessly without re-joining!). *(Planner call: prefer `pg_dump` -> restore of `admin_users`, `workspaces`, `tokens` if clean, otherwise recreate cleanly and confirm.)*

### 5.2 Server-Side Workspace Assets (`crates/frag-server/`)

#### Migration `002_workspace_assets.sql`
```sql
CREATE TABLE IF NOT EXISTS workspace_instructions (
    workspace_id TEXT PRIMARY KEY REFERENCES workspaces(id) ON DELETE CASCADE,
    content      TEXT NOT NULL DEFAULT '',
    version      BIGINT NOT NULL DEFAULT 1,
    updated_by   TEXT NOT NULL DEFAULT '',
    updated_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS workspace_skills (
    workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    name         TEXT NOT NULL,
    description  TEXT NOT NULL DEFAULT '',
    files        JSONB NOT NULL DEFAULT '{}'::jsonb, -- map of safe relative path -> UTF-8 text (must contain "SKILL.md")
    version      BIGINT NOT NULL DEFAULT 1,
    updated_by   TEXT NOT NULL DEFAULT '',
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (workspace_id, name)
);
```

#### API Endpoints & Security
- `GET /v1/workspaces/{ws}/assets` (any valid workspace member: `ro`, `rw`, `admin`):
  - Returns `{ instructions: { content, version, updated_by, updated_at }, skills: [{ name, description, files, version, updated_by, updated_at }], etag }`.
  - Supports `If-None-Match` / `since_version` for cheap pre-launch checks (`304 Not Modified` when unchanged).
- `PUT /v1/workspaces/{ws}/instructions` (`admin` only, `403` for `ro`/`rw`):
  - Body: `{ content: String }` (size cap: 256 KiB).
  - Runs Gate 2 secret firewall scan (respects workspace `secret_policy`; returns `422` on strict findings).
  - Increments `version`, records `audit_events` (`instructions.update`).
- `PUT /v1/workspaces/{ws}/skills/{name}` (`admin` only, `403` for `ro`/`rw`):
  - Validates skill `name` (`^[a-z0-9][a-z0-9_-]{0,63}$`).
  - Validates every file key in `files`: safe relative path (no leading `/`, no `..`, no null bytes, max depth 4), must include `"SKILL.md"`, max 32 files, max 512 KiB total per skill, UTF-8 text only.
  - Runs Gate 2 secret firewall scan on all file contents (`422` on strict findings).
  - Upserts skill, increments `version`, records `audit_events` (`skill.upsert`).
- `DELETE /v1/workspaces/{ws}/skills/{name}` (`admin` only, `403` for `ro`/`rw`):
  - Deletes skill, records `audit_events` (`skill.delete`).
- **Admin Web UI (`crates/frag-server/assets/admin.html`)**:
  - Add **Assets** tab inside workspace view:
    - Markdown editor for **Workspace Instructions** (`Save`, shows version, last editor, Gate 2 secret errors inline).
    - **Skills** list + Create/Edit/Delete modal: skill name, `SKILL.md` editor, optional extra reference files (add/remove relative `.md`/`.txt`/`.json`/`.toml` files), Gate 2 feedback, version display.
- **CLI (admin convenience)**:
  - `frag workspace assets sync [ws]` (also included in `frag workspace sync`)
  - `frag workspace instructions set --workspace <ws> <file>` / `get --workspace <ws>`
  - `frag workspace skill push --workspace <ws> <dir>` / `rm --workspace <ws> <name>` / `ls --workspace <ws>`

### 5.3 Local SQLite Schema `v7` Consolidation (`src/store.rs`)

Fold session workspace metadata directly into `SCHEMA_VERSION = 7` (`migrate_v7` + `SCHEMA`):
- Columns added to `sessions` (via idempotent `add_column` in `migrate_v7` and in fresh `SCHEMA`):
  - `workspace TEXT NOT NULL DEFAULT 'personal'` — `'personal'` or remote workspace name (e.g. `'frag-team'`)
  - `share_mode TEXT NOT NULL DEFAULT 'private'` — `'private'` | `'ro'` | `'rw'`
  - `remote_snap_id TEXT` — linked `shared_sessions.id` on `frag-server` once uploaded/pulled
  - `remote_version INTEGER NOT NULL DEFAULT 0` — last synced `shared_sessions.version`
  - `last_synced_item_id INTEGER NOT NULL DEFAULT 0` — watermark of last item pushed to `shared_sessions`
  - `sync_status TEXT NOT NULL DEFAULT ''` — `''` (clean) | `'secret_blocked'` | `'conflict'` | `'error:<msg>'`
  - `redact_on_push INTEGER NOT NULL DEFAULT 0` — per-session opt-in redaction flag enabled via explicit user recovery when a secret blocks a live shared session (Decision 2A)
- Index: `CREATE INDEX IF NOT EXISTS idx_sessions_workspace ON sessions(workspace, updated_at DESC);`
- `SessionRow` struct and `SessionFilter` gain `workspace: Option<String>` filtering (`"personal"` vs specific remote workspace) and `share_mode` / `remote_snap_id` / `sync_status` fields.
- **Developer live DB migration procedure** (explicitly approved by user):
  1. Test rollback + re-upgrade on a temporary copy of `~/.local/share/frag/frag.db` first.
  2. Stop running `frag` instances, take an explicit timestamped backup (`frag.db.bak.<epoch>`, mode `0600`), set `PRAGMA user_version = 6` on `~/.local/share/frag/frag.db`, and let the new binary run the complete idempotent `v6 -> v7` migration (preserving all 297 sessions & 188 personal notes, setting existing sessions to `workspace = 'personal'`, `share_mode = 'private'`).

### 5.4 Hybrid Per-Launch Workspace Isolation (`src/env.rs`, `src/render.rs`, `src/launch.rs`, `src/adapters/`)

#### Local Synced Asset Cache
`~/.local/share/frag/workspaces/<ws>/`:
- `assets.json` — cached metadata (`instructions_version`, `etag`, `synced_at`, list of skill names/versions)
- `instructions.md` — raw synced workspace instructions (empty/absent if none set)
- `skills/<skill-name>/SKILL.md` (+ any synced relative files; stale removed skills pruned on sync; every path validated strictly inside `skills/<skill-name>/`, mode `0644`, no executable bit set)

Pre-launch sync behavior:
- Before launching a session in workspace `W != "personal"`, `frag` performs a quick conditional sync (`GET /v1/workspaces/<W>/assets` with `If-None-Match` and short timeout, e.g. 2s).
- If offline or timeout: falls back silently to the cached local copy in `~/.local/share/frag/workspaces/<W>/` so offline work never breaks.

#### Layered Instructions Composition (Option A)
For workspace `W != "personal"`:
```text
<Personal AGENTS.md>
<Personal agent overlay (claude.md / codex.md / agy.md)>

---
# Workspace: <W>
You are working inside team workspace "<W>".
Shared memory: `memory_query` and `memory_write` default to workspace "<W>".
When the user establishes a reusable team rule, architecture decision, or invariant,
call `memory_write` immediately (never include secrets or credentials).

<Synced workspace instructions.md>
```
- **Claude**: Written to `generated/ws/<W>/claude/instructions.md` and passed via `--append-system-prompt-file`.
- **Codex**: Written to `env-ws/<W>/codex/AGENTS.md` (with Codex subagents section) inside the Codex overlay home.
- **Agy**: Written to `env-ws/<W>/agy/.gemini/AGENTS.md` inside the Agy overlay home.

#### Layered Skills Composition (Option A)
- Workspace skills live in `~/.local/share/frag/workspaces/<W>/skills/<name>/`.
- **Same-name conflict rule**: Workspace skill overrides same-name personal skill inside workspace `W` sessions; personal skills with distinct names remain available.
- **Claude**:
  - `CLAUDE_CONFIG_DIR` stays canonical `env/claude` (macOS Keychain safe!).
  - Generates `generated/ws/<W>/claude-plugin/` with `.claude-plugin/plugin.json` (`{"name": "frag-ws-<W>", "version": "1.0.0"}`) and `skills/<name>` symlinks to every synced workspace skill.
  - Passes `--plugin-dir generated/ws/<W>/claude-plugin/` (only when workspace has >= 1 skill).
  - Also adds `memory_topic`, `workspace_sessions`, `workspace_session_read` to Claude's `--allowedTools` list (fixing the existing omission).
  - *(Note: If a workspace skill has the same name as a personal skill in `env/claude/skills/`, Claude loads both plugin & user skills; we document the workspace skill in instructions as authoritative. Builder call: verify Claude's `--plugin-dir` skill precedence behavior against the real `claude` binary in an isolated test home!)*
- **Codex**:
  - Overlay dir `env-ws/<W>/codex/`: symlinks every top-level entry from `env/codex/` EXCEPT `skills` and `AGENTS.md`.
  - Materializes `env-ws/<W>/codex/skills/` containing symlinks to personal skills + plugin skills + workspace skills (workspace wins on name collision).
  - Launches Codex with `CODEX_HOME=env-ws/<W>/codex`.
  - `env/codex/sessions/` is symlinked directly, so native transcripts land in the canonical location and `frag ingest` works unchanged.
- **Agy**:
  - Overlay dir `env-ws/<W>/agy/`:
    - Symlinks top-level `$HOME` entries if needed; creates `.gemini/` with `antigravity-cli` symlinked to `env/agy/.gemini/antigravity-cli` (auth + conversations DBs + settings untouched!).
    - Creates `.gemini/config/` with `agents`, `projects`, `mcp_config.json` symlinked to canonical `env/agy/.gemini/config/...`, and materializes `.gemini/config/skills/` (personal + workspace symlinks, workspace wins on name collision).
    - Writes `.gemini/AGENTS.md` with layered personal + workspace instructions.
  - Launches Agy with `HOME=env-ws/<W>/agy`.
  - Because `FRAG_WORKSPACE=<W>` and `FRAG_SESSION_ID=<sid>` are exported on the launched process environment, Agy's spawned `frag mcp` subprocess inherits both automatically!

### 5.5 Automatic Workspace Memory Routing (`src/mcp.rs`, `src/memory/capture.rs`)

- **Process environment**: `launch.rs` sets `FRAG_WORKSPACE=<ws>` on every launched agent process (and passes `--workspace <ws>` to Claude's generated `frag mcp` args).
- **`frag mcp` workspace resolution**:
  1. Explicit tool argument `workspace` (e.g., `"personal"` or `"frag-team"`).
  2. If omitted (or `"auto"`): check `FRAG_WORKSPACE` env var (or `--workspace` flag), falling back to SQLite `sessions.workspace` for `FRAG_SESSION_ID`.
  3. If resolved workspace is a configured remote workspace `W`:
     - `memory_write`: publishes directly to `W` via `workspace::publish_note` (passing Gate 1 + Gate 2). If user role is `ro`, returns a clear message explaining `ro` cannot publish to `W` (and offers `workspace: "personal"`). If Gate 1 or Gate 2 detects secrets, refuses upload and writes locally tagged `quarantined` (under `strict`) or redacts (under `redact`).
     - `memory_query`: queries both `W` and `personal` (prioritizing `[TEAM RULE / INVARIANT]` results from `W`).
     - `memory_topic`: defaults `workspace` to `W`.
     - `workspace_sessions` / `workspace_session_read`: default `workspace` to `W`.
- **Quarantine & workspace memory storage (builder call)**:
  - Quarantined notes (containing secrets caught by Gate 1/2) MUST NEVER be written into git-tracked `~/.config/frag/memory/`. They are stored exclusively in `~/.local/share/frag/quarantine/` (mode `0600`, out of git).
  - Auto-captured notes from a remote workspace session `W` are published to `W` (and cached in SQLite `memory_pages` with `workspace = W` + `~/.local/share/frag/workspaces/<W>/notes/`), NOT duplicated into git-tracked personal `~/.config/frag/memory/`.
- **Process-local workspace selection (builder call)**:
  - `memory_query("auto")` / `memory_write("auto")` inside a launched agent resolve workspace from `FRAG_WORKSPACE` env / `sessions.workspace` — NEVER from a mutable `cfg.workspaces.active` in `config.toml` — so concurrent terminals in different workspaces never interfere.
- **History search & session isolation (Decision 1A)**:
  - Inside workspace `W` sessions, MCP `history_sessions` / `history_search` and TUI `/` search strictly within `W` (matching local `sessions.workspace == W` plus cached `shared_sessions_cache` for `W` in TUI `/`). Inside `Personal`, search strictly within `Personal`. This prevents accidentally pulling personal or other-team transcripts into an auto-uploading shared session.
  - Explicit opt-in override (`workspace: "all"` on CLI/MCP if ever needed) remains optional and never the default.
- **`auto_capture` (`src/memory/capture.rs`)**:
  - Looks up `sessions.workspace` for the captured `session_id`.
  - When `session.workspace != "personal"`: auto-publishes extracted candidates directly to that workspace `W` (without requiring `ws.projects` to match cwd!), respecting `W.role` (`rw`/`admin`), `W.auto_publish` (`live`/`review`), and Gate 1 + Gate 2 secret firewall.
  - Personal sessions (`session.workspace == "personal"`) retain existing project-matching behavior (only auto-publishing if a remote workspace explicitly lists the project in `ws.projects`).

### 5.6 Live In-Flight Sync & Multi-Day Open Session Support (`src/launch.rs`, `src/workspace.rs`)

To handle users who leave a session open for hours or days without exiting:

- **Architecture**: While `launch_with_pty` (or non-PTY `launch`) runs a session belonging to workspace `W != "personal"`, `frag` spawns a lightweight **non-blocking background sync worker thread** communicating over a bounded `mpsc::sync_channel(1)` (with an `AtomicBool` shutdown signal).
  - The existing 5-second `poll_cb` continues ingesting native transcripts into SQLite as today and sends a non-blocking `SyncEvent::TranscriptUpdated { max_item_id, turns }` whenever `max_item_id` advances.
  - Because the sync worker opens its own SQLite connection (WAL mode, 10s busy timeout), it NEVER blocks PTY keystrokes or terminal rendering!
- **Three periodic responsibilities of the live sync worker**:
  1. **Live shared-session turn push** (when `share_mode` is `'rw'` or `'ro'`):
     - Debounced: waits **20 seconds** after the latest `max_item_id` bump (so a streaming turn finishes cleanly), capped at **60 seconds** max lag during continuous chatting.
     - Reads items from SQLite (`id > last_synced_item_id`), builds full/updated sanitized turn list, runs Gate 1 (`frag-privacy`) respecting the workspace's `secret_policy` and the session's `redact_on_push` flag:
       - If `secret_policy == strict` and `redact_on_push == 0` and a secret is detected (Decision 2A): pauses upload without mutating the immutable native transcript, sets `sessions.sync_status = 'secret_blocked'` (caching the masked finding summary), and surfaces a `secret blocked` badge in TUI. Pressing `p` (Share/Recovery) in TUI (or running `frag session push --redact`) shows the masked finding and offers: **(1) Enable `redact_on_push` for this session** (replaces matched secrets with `[REDACTED:type]` during upload so live sync resumes cleanly; native transcript stays untouched) or **(2) Downgrade session to `private`**.
       - If `secret_policy == redact` or `redact_on_push == 1`: replaces matched secrets with `[REDACTED:type]` before upload and clears `sync_status` on success.
     - On first push (`remote_snap_id == None`): calls `POST /v1/workspaces/{ws}/sessions` (`share_session`), saves `remote_snap_id`, `remote_version`, `last_synced_item_id` in SQLite `sessions`, and (if `rw`) immediately acquires the exclusive `rw` lock so teammates see it is live-locked by `@actor`.
     - On subsequent pushes (`remote_snap_id == Some(id)`):
       - For `rw`: pushes via `PUT /v1/workspaces/{ws}/sessions/{id}` with the active `lock_token` (server verifies lock ownership + Gate 2).
       - For `ro`: allows the original `shared_by` owner (`rw`/`admin`) to update their own `ro` snapshot (`PUT /v1/workspaces/{ws}/sessions/{id}` — extend server check so `ro` snapshots can be updated by their `shared_by` actor or `admin` while remaining read-only for everyone else!).
  2. **Live incremental auto-capture** (for ALL workspace sessions — `rw`, `ro`, and `private` when `auto_capture` is enabled):
     - Whenever new items arrive (`max_item_id > memory_capture.last_item_id`), debounced **30 seconds** after last activity:
       - Runs fast `capture_session_zero_llm` (zero LLM cost, runs immediately on new turns).
       - Spawns detached `frag memory capture --session <sid> --llm` once at least `min_llm_turns` new user turns have accumulated since the last LLM capture watermark (preventing duplicate concurrent LLM runs via an atomic/PID guard).
       - Captured rules/decisions auto-publish to `W` right away — teammates see new knowledge within ~1 minute even if the session stays open for days!
  3. **Activity-aware `rw` lock heartbeat**:
     - While the session holds an `rw` lock (`lock_token`), the worker renews the lease (`POST .../lock`, TTL = 900s / 15 min) every **5 minutes** **ONLY IF** the session had new activity (transcript growth) within the last **30 minutes**.
     - If the user leaves the terminal idle for >30 minutes (e.g. overnight or for days), the heartbeat stops renewing -> the lease expires naturally after 15 minutes so teammates are NOT deadlocked!
     - If the user returns later and types a new prompt:
       - Before pushing new turns, the worker checks if its lease expired.
       - If expired, it fetches remote session `version` and tries to re-acquire the lock:
         - If remote `version == local remote_version` (nobody edited while idle): transparently re-acquires lock and pushes new turns!
         - If remote `version > local remote_version` (a teammate continued the session while idle) OR another teammate currently holds the lock (`423`): does NOT overwrite server turns; logs a conflict status on the session so the TUI shows a clear conflict/fork warning (`remote updated while idle — local turns preserved`).
- **Final flush on exit**:
  - When the agent exits, `launch` stops the background worker, runs final ingest, executes one synchronous final shared-session push (if `max_item_id > last_synced_item_id`), releases the `rw` lock (`DELETE .../lock`), and triggers final capture.
- **Note on `private` sessions inside a workspace**:
  - Never pushed to `shared_sessions` (stays strictly local), while workspace memories/rules still follow workspace auto-capture (unless user sets `workspace: "personal"`).

### 5.7 TUI Workspaces First-Class Experience (`src/tui/`, `src/settings.rs`)

#### Top Bar & Workspace Switcher
```text
◆ frag  [Personal] [frag-team]   Active 3  Archived 1  Hidden 0  Trash 0    ? Keys
```
- Active workspace pill highlighted; shows `[Personal]` plus each configured `workspaces.remote` entry (truncated gracefully on narrow terminals like `60x16` / `50x30`, collapsing unselected workspace pills first before view tabs).
- Key **`w`** (`KeyAction::Workspace`, customizable in `[keys]`, conflict-free): cycles workspaces (`Personal` -> `frag-team` -> ... -> `Personal`). Workspace selection is **TUI-process-local only** (never mutates `config.toml`, preventing bleed across concurrent terminals). Only shown in hints when >= 1 remote workspace is configured.
- All 4 view tabs (`Active`, `Archived`, `Hidden`, `Trash`) filter by the active workspace.
- CLI parity (builder call): `frag new` and `frag ls` accept `--workspace <ws>` and `frag new` accepts `--share rw|ro|private`.

#### Team Workspace Session List
- Inside `Personal`: identical to today (zero regression for single-user workflow).
- Inside a remote workspace `W`:
  - Shows a unified list combining:
    1. Local sessions where `sessions.workspace == W` (showing `rw`, `ro`, or `priv` badge + live lock state if linked to `remote_snap_id`).
    2. Remote teammates' `shared_sessions_cache` rows for `W` that don't yet have a local session linked (marked with remote badge + `ro`/`rw` + lock holder `@actor` + `shared_by`).
  - Columns adapt cleanly to width: `SESSION`, `MODE` (`rw`/`ro`/`priv`), `LOCK` (`@actor` or `—`), `AGENT` (or `@author` for unpulled remote), `LAST ACTIVE`.
  - Pressing **`R`** (`KeyAction::Refresh`, existing default key) on the main screen inside a remote workspace refreshes the local index AND runs `workspace::sync_workspace` (syncs notes, shared sessions, and workspace assets) with a status toast.
  - Pressing **`Enter`** on a row inside `W`:
    - **Own local session (`priv` / `ro` / `rw`)**: resumes directly in workspace `W`. If `rw` and linked to `remote_snap_id`, checks remote version first (builder call):
      - `remote.version == local.remote_version`: acquires lock and resumes local native session.
      - `remote.version > local.remote_version` AND no unsynced local turns (`max_item_id <= last_synced_item_id`): clean fast-forward — unlinks `remote_snap_id` from the stale local session (archives it), pulls a fresh local session for the latest remote snapshot, acquires lock, and launches (zero turn duplication, native transcripts untouched).
      - `remote.version > local.remote_version` AND unsynced local turns exist: opens a divergence dialog (`Pull latest remote & archive local` vs `Keep local as private fork`).
    - **Remote teammate session (`rw`, unlocked, user role `rw`/`admin`)**: opens a quick 2-field **Pull & Open** modal (`Agent` + `Folder`, pre-filled with default agent + TUI `cwd`; builder call). Confirming acquires the `rw` lock, pulls into a local session (`workspace = W`, `share_mode = 'rw'`, `remote_snap_id = snap.id`, `remote_version = snap.version`), and launches the chosen agent in `W`.
    - **Remote teammate session (`rw` locked by someone else, OR `ro`, OR user role is `ro`)**: opens read-only Detail preview showing turns, lock holder, and a keybind (`F` / `Fork`) to pull a private local copy if desired (never overwrites server).
  - Pressing **`p`** (`KeyAction::Share`, customizable in `[keys]`, avoiding `S` which is `KeyAction::SortDir`; builder call) on a local `priv` session inside `W` (or on a `Personal` session): opens the Share dialog to publish it into `W` (`ro` or `rw`) via Gate 1 check (or open secret-blocked recovery if `sync_status == 'secret_blocked'`).

#### `NewForm` (`n`) Inside a Workspace
- Inside `Personal`: unchanged 3 fields (`Agent`, `Folder`, `Title`).
- Inside remote workspace `W`: 4 fields (`Agent`, `Folder`, `Title`, **`Sharing`**):
  - `Sharing` cycles with `←→`:
    - If user role is `rw`/`admin`: **`Shared (rw)`** (default) | `Shared (ro)` | `Private`
    - If user role is `ro`: **`Private`** (default, locked with hint `ro token: private only`)
  - Creates session with `workspace = W`, `share_mode = 'rw' | 'ro' | 'private'` and immediately launches with full workspace overlay + live sync worker.

#### Settings Modal (`,`) — New `Workspaces` Tab
- Adds `Tab::Workspaces` to Settings showing every configured remote workspace:
  - Name, URL, Role (`ro`/`rw`/`admin`), `auto_publish`, last sync time, counts of synced notes / shared sessions / workspace skills, and whether workspace instructions are active.
  - Keys: `R` (Sync now), `Enter` (inspect synced instructions/skills summary).
- Existing `Memory` tab continues supporting `Team` filter, `S` Publish, and `R` Sync.

## 6. Decisions Made vs Left to the Builder

### Decided with User
- Option A: Workspace instructions and skills layer on top of `Personal`; `admin`-only edits.
- Approach 1: Hybrid per-launch isolation (Claude `--append-system-prompt-file` + `--plugin-dir`; Codex & Agy symlinked `env-ws/<ws>/` overlays).
- PostgreSQL 19 (`pgvector/pgvector:pg19` + `/var/lib/postgresql` mount).
- Local SQLite changes consolidated into schema `v7` (migrate user's live DB back to `v6` after backup, then upgrade cleanly to `v7`).
- Live in-flight sync (turns + auto-capture + activity-aware `rw` lease heartbeat) for sessions left open for days.
- TUI Workspaces switcher + unified session list + `NewForm` `Sharing` field (default shared).
- Decision 1A: `history_search` / `history_sessions` (MCP) and TUI `/` are strictly isolated to the active workspace (`W` or `Personal`) by default.
- Decision 2A: Strict-policy secret hit pauses live upload (`secret blocked` badge); user recovers via `p` (or `frag session push --redact`) by opting into per-session `redact_on_push` or downgrading the session to `private`.

### Calls Made by Planner (check while reading)
- `KeyAction::Workspace` default key = `w`; `KeyAction::Share` default key = `p` (avoids existing `S` = `SortDir`); `R` refreshes local index + syncs active remote workspace.
- TUI workspace switch is process-local only (never writes `workspaces.active` to `config.toml`); CLI gains `--workspace` / `--share` on `frag new` & `frag ls`.
- Quarantined notes live in `~/.local/share/frag/quarantine/` (`0600`, out of git), never in git-tracked `~/.config/frag/memory/`; workspace auto-captured notes stay in workspace cache (`memory_pages.workspace = W`) instead of duplicating into personal git-tracked memory.
- Resuming a local `rw` session when `remote.version > local.remote_version`: clean fast-forward (archive stale local link + pull fresh remote snapshot) if no unsynced local turns exist; divergence dialog (`Pull latest & archive local` vs `Keep local as private fork`) if unsynced local turns exist.
- Pressing `Enter` on an unpulled remote `rw` session opens a quick 2-field `Pull & Open` picker (`Agent` + `Folder`, pre-filled with defaults) before acquiring the lock.
- Debounce defaults: 20s turn push debounce (60s max lag), 30s capture debounce, 5m `rw` lock heartbeat active only within 30m of last transcript growth.
- `ro` shared sessions can be updated via `PUT` by their original `shared_by` owner (`rw`/`admin`) or `admin`, while remaining strictly read-only for everyone else.
- Verify real `claude --plugin-dir` skill behavior and `codex`/`agy` symlink overlays in isolated test homes before finishing. Update `SPEC.md` and `PROGRESS.md`.
