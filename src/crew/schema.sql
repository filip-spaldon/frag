CREATE INDEX IF NOT EXISTS sessions_crew_parent ON sessions(parent_id) WHERE parent_id IS NOT NULL;
CREATE TABLE IF NOT EXISTS crews (
  session_id TEXT PRIMARY KEY NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  status TEXT NOT NULL, preset TEXT NOT NULL, roles_json TEXT NOT NULL,
  approvals TEXT NOT NULL, changes_mode TEXT NOT NULL, tracked_json TEXT NOT NULL,
  git_branch TEXT, base_ref TEXT, budget_json TEXT NOT NULL, runtime_json TEXT NOT NULL,
  created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS crew_roles (
  session_id TEXT NOT NULL REFERENCES crews(session_id) ON DELETE CASCADE,
  role TEXT NOT NULL, agent TEXT, model TEXT, effort TEXT, enabled INTEGER NOT NULL,
  role_session_id TEXT REFERENCES sessions(id) ON DELETE SET NULL, status TEXT NOT NULL,
  tokens_in INTEGER NOT NULL DEFAULT 0, tokens_out INTEGER NOT NULL DEFAULT 0,
  native_id TEXT, PRIMARY KEY (session_id, role)
);
CREATE TABLE IF NOT EXISTS crew_tasks (
  id INTEGER PRIMARY KEY, session_id TEXT NOT NULL REFERENCES crews(session_id) ON DELETE CASCADE,
  ord INTEGER NOT NULL, title TEXT NOT NULL, details_md TEXT NOT NULL, verify_md TEXT NOT NULL,
  status TEXT NOT NULL, tries INTEGER NOT NULL DEFAULT 0, before_ref TEXT, after_ref TEXT,
  diff_stat TEXT, test_json TEXT, review_json TEXT, UNIQUE(session_id, ord)
);
CREATE TABLE IF NOT EXISTS crew_events (
  id INTEGER PRIMARY KEY, session_id TEXT NOT NULL REFERENCES crews(session_id) ON DELETE CASCADE,
  ts INTEGER NOT NULL, kind TEXT NOT NULL, role TEXT, task_id INTEGER, parent_id INTEGER,
  text TEXT NOT NULL, payload_json TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS crew_event_session ON crew_events(session_id,id);
CREATE TABLE IF NOT EXISTS crew_inbox (
  id INTEGER PRIMARY KEY, session_id TEXT NOT NULL REFERENCES crews(session_id) ON DELETE CASCADE,
  role TEXT NOT NULL, turn_id TEXT NOT NULL, kind TEXT NOT NULL, payload_json TEXT NOT NULL,
  status TEXT NOT NULL, answer_json TEXT, answered_by TEXT, created_at INTEGER NOT NULL,
  answered_at INTEGER
);
CREATE INDEX IF NOT EXISTS crew_inbox_turn ON crew_inbox(session_id,turn_id,id);
CREATE TABLE IF NOT EXISTS crew_native_sessions (
  agent TEXT NOT NULL,
  native_id TEXT NOT NULL,
  crew_session_id TEXT NOT NULL,
  role TEXT NOT NULL,
  PRIMARY KEY (agent, native_id)
);
