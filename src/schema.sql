CREATE TABLE sessions (
  id          TEXT PRIMARY KEY,
  title       TEXT NOT NULL,
  cwd         TEXT NOT NULL,
  origin      TEXT NOT NULL DEFAULT 'external' CHECK (origin IN ('frag','external')),
  status      TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('active','archived','trashed')),
  created_at  INTEGER NOT NULL,
  updated_at  INTEGER NOT NULL,
  trashed_at  INTEGER,
  hidden              TEXT,
  keep                INTEGER NOT NULL DEFAULT 0,
  named               INTEGER NOT NULL DEFAULT 0,
  workspace           TEXT NOT NULL DEFAULT 'personal',
  share_mode          TEXT NOT NULL DEFAULT 'private',
  sync_status         TEXT NOT NULL DEFAULT '',
  redact_on_push      INTEGER NOT NULL DEFAULT 0,
  -- The private start (`private_starts`) this session may have come from: not shared until frag knows.
  held_by             INTEGER,
  -- The folder and start time the hold was decided by; what the session says later does not count.
  held_cwd            TEXT,
  held_since          INTEGER,
  held_destination    TEXT
);
CREATE TABLE segments (
  id               TEXT PRIMARY KEY,
  session_id       TEXT REFERENCES sessions(id) ON DELETE SET NULL,
  position         INTEGER,
  agent            TEXT NOT NULL,
  native_id        TEXT NOT NULL,
  transcript_path  TEXT NOT NULL,
  cwd              TEXT NOT NULL,
  title            TEXT,
  model            TEXT,
  effort           TEXT,
  git_branch       TEXT,
  started_at       INTEGER,
  last_activity_at INTEGER,
  dialog_chars     INTEGER NOT NULL DEFAULT 0,
  marker_chars     INTEGER NOT NULL DEFAULT 0,
  io_chars         INTEGER NOT NULL DEFAULT 0,
  turns            INTEGER NOT NULL DEFAULT 0,
  source           TEXT,
  -- The teammate who wrote it: a copy of their shared session. NULL is the user's own.
  author           TEXT,
  UNIQUE (agent, native_id)
);
CREATE INDEX segments_session ON segments(session_id, position);
CREATE TABLE items (
  id           INTEGER PRIMARY KEY AUTOINCREMENT,
  segment_id   TEXT NOT NULL REFERENCES segments(id) ON DELETE CASCADE,
  ord          INTEGER NOT NULL,
  turn         INTEGER NOT NULL,
  kind         TEXT NOT NULL,
  text         TEXT,
  tool_name    TEXT,
  tool_call_id TEXT,
  marker       TEXT,
  tool_input   TEXT,
  tool_output  TEXT,
  tool_error   INTEGER,
  chars        INTEGER NOT NULL,
  io_chars     INTEGER NOT NULL DEFAULT 0,
  ts           INTEGER,
  source_ref   TEXT NOT NULL,
  UNIQUE (segment_id, source_ref)
);
CREATE INDEX items_seg_ord ON items(segment_id, ord);
CREATE INDEX items_seg_call ON items(segment_id, tool_call_id);
CREATE TABLE ingest_state (
  path    TEXT PRIMARY KEY,
  inode   INTEGER NOT NULL,
  size    INTEGER NOT NULL,
  offset  INTEGER NOT NULL,
  mtime   INTEGER NOT NULL
);
CREATE VIRTUAL TABLE items_fts USING fts5(
  text, marker, tool_output, content='items', content_rowid='id'
);
CREATE TRIGGER items_ai AFTER INSERT ON items BEGIN
  INSERT INTO items_fts(rowid, text, marker, tool_output)
  VALUES (new.id, new.text, new.marker, substr(new.tool_output, 1, 4000));
END;
CREATE TRIGGER items_ad AFTER DELETE ON items BEGIN
  INSERT INTO items_fts(items_fts, rowid, text, marker, tool_output)
  VALUES ('delete', old.id, old.text, old.marker, substr(old.tool_output, 1, 4000));
END;
CREATE TRIGGER items_au AFTER UPDATE OF text, marker, tool_output ON items BEGIN
  INSERT INTO items_fts(items_fts, rowid, text, marker, tool_output)
  VALUES ('delete', old.id, old.text, old.marker, substr(old.tool_output, 1, 4000));
  INSERT INTO items_fts(rowid, text, marker, tool_output)
  VALUES (new.id, new.text, new.marker, substr(new.tool_output, 1, 4000));
END;

CREATE TABLE memory_pages (
  path             TEXT PRIMARY KEY,
  id               TEXT NOT NULL,
  tier             TEXT NOT NULL CHECK (tier IN ('curated','episode')),
  title            TEXT NOT NULL,
  description      TEXT NOT NULL DEFAULT '',
  kind             TEXT NOT NULL DEFAULT 'fact',
  scope            TEXT NOT NULL DEFAULT 'global',
  agent            TEXT NOT NULL DEFAULT 'any',
  status           TEXT NOT NULL DEFAULT 'active',
  pinned           INTEGER NOT NULL DEFAULT 1,
  is_index         INTEGER NOT NULL DEFAULT 0,
  salience         REAL NOT NULL DEFAULT 1.0,
  access_count     INTEGER NOT NULL DEFAULT 0,
  created_at       INTEGER NOT NULL,
  modified_at      INTEGER NOT NULL,
  expires_at       INTEGER,
  mtime            INTEGER NOT NULL,
  size             INTEGER NOT NULL,
  content_hash     TEXT NOT NULL,
  origin_session   TEXT,
  tags_text        TEXT NOT NULL DEFAULT '',
  body             TEXT NOT NULL,
  folded_text      TEXT NOT NULL,
  embedding        BLOB,
  embedding_model  TEXT,
  workspace        TEXT NOT NULL DEFAULT 'personal',
  author           TEXT NOT NULL DEFAULT '',
  confirmations    INTEGER NOT NULL DEFAULT 1,
  remote_version   INTEGER NOT NULL DEFAULT 0,
  verified_at      INTEGER
);
CREATE INDEX memory_pages_id ON memory_pages(id);
CREATE INDEX memory_pages_scope ON memory_pages(scope, status);
CREATE TABLE memory_file_hashes (
  page_path TEXT PRIMARY KEY REFERENCES memory_pages(path) ON DELETE CASCADE,
  file_hash TEXT NOT NULL
);
CREATE TABLE memory_tags (
  page_path TEXT NOT NULL REFERENCES memory_pages(path) ON DELETE CASCADE,
  tag       TEXT NOT NULL,
  PRIMARY KEY (page_path, tag)
);
CREATE INDEX memory_tags_tag ON memory_tags(tag);
CREATE TABLE memory_projects (
  page_path   TEXT NOT NULL REFERENCES memory_pages(path) ON DELETE CASCADE,
  project_key TEXT NOT NULL,
  PRIMARY KEY (page_path, project_key)
);
CREATE INDEX memory_projects_key ON memory_projects(project_key);
CREATE TABLE memory_links (
  from_path TEXT NOT NULL REFERENCES memory_pages(path) ON DELETE CASCADE,
  to_target TEXT NOT NULL,
  to_path   TEXT,
  PRIMARY KEY (from_path, to_target)
);
CREATE INDEX memory_links_to ON memory_links(to_path);
CREATE TABLE memory_access_log (
  id        INTEGER PRIMARY KEY,
  page_path TEXT NOT NULL REFERENCES memory_pages(path) ON DELETE CASCADE,
  ts        INTEGER NOT NULL,
  signal    TEXT NOT NULL CHECK (signal IN ('query_hit','read','helpful','not_helpful','link_hop'))
);
CREATE INDEX memory_access_log_page_ts ON memory_access_log(page_path, ts);
CREATE TABLE memory_capture (
  session_id       TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,
  last_item_id     INTEGER NOT NULL DEFAULT 0,
  last_turns       INTEGER NOT NULL DEFAULT 0,
  llm_last_item_id INTEGER NOT NULL DEFAULT 0,
  llm_last_turns   INTEGER NOT NULL DEFAULT 0,
  method           TEXT NOT NULL CHECK (method IN ('zero_llm','llm')),
  episode_path     TEXT
);
CREATE VIRTUAL TABLE memory_fts USING fts5(
  title, description, tags_text, folded_text,
  content='memory_pages', content_rowid='rowid',
  tokenize='porter unicode61'
);
CREATE TRIGGER memory_ai AFTER INSERT ON memory_pages BEGIN
  INSERT INTO memory_fts(rowid, title, description, tags_text, folded_text)
  VALUES (new.rowid, new.title, new.description, new.tags_text, new.folded_text);
END;
CREATE TRIGGER memory_ad AFTER DELETE ON memory_pages BEGIN
  INSERT INTO memory_fts(memory_fts, rowid, title, description, tags_text, folded_text)
  VALUES ('delete', old.rowid, old.title, old.description, old.tags_text, old.folded_text);
END;
CREATE TRIGGER memory_au AFTER UPDATE OF title, description, tags_text, folded_text ON memory_pages BEGIN
  INSERT INTO memory_fts(memory_fts, rowid, title, description, tags_text, folded_text)
  VALUES ('delete', old.rowid, old.title, old.description, old.tags_text, old.folded_text);
  INSERT INTO memory_fts(rowid, title, description, tags_text, folded_text)
  VALUES (new.rowid, new.title, new.description, new.tags_text, new.folded_text);
END;

CREATE INDEX idx_sessions_workspace ON sessions(workspace, updated_at DESC);
CREATE INDEX idx_memory_pages_workspace ON memory_pages(workspace, status);
CREATE TABLE memory_topics (
  page_path TEXT NOT NULL REFERENCES memory_pages(path) ON DELETE CASCADE,
  topic     TEXT NOT NULL,
  PRIMARY KEY (page_path, topic)
);
CREATE INDEX idx_memory_topics_topic ON memory_topics(topic);
CREATE TABLE shared_sessions_cache (
  id              TEXT PRIMARY KEY,
  workspace       TEXT NOT NULL,
  title           TEXT NOT NULL,
  summary         TEXT NOT NULL DEFAULT '',
  topics_json     TEXT NOT NULL DEFAULT '[]',
  shared_by       TEXT NOT NULL DEFAULT '',
  agent           TEXT NOT NULL DEFAULT '',
  version         INTEGER NOT NULL DEFAULT 1,
  turns_json      TEXT NOT NULL DEFAULT '[]',
  tools_included  INTEGER NOT NULL DEFAULT 0,
  updated_at      INTEGER NOT NULL
);
CREATE INDEX idx_shared_sessions_cache_ws ON shared_sessions_cache(workspace, updated_at DESC);

CREATE TABLE side_questions (
  id         TEXT PRIMARY KEY,
  segment_id TEXT NOT NULL,
  agent      TEXT NOT NULL,
  asked_at   INTEGER,
  question   TEXT NOT NULL,
  answer     TEXT,
  source_mtime INTEGER
);
CREATE TABLE purged_side_parents (segment_id TEXT PRIMARY KEY);
CREATE INDEX side_questions_segment ON side_questions(segment_id, asked_at);
CREATE VIRTUAL TABLE side_fts USING fts5(
  question, answer, content='side_questions', content_rowid='rowid'
);
CREATE TRIGGER side_ai AFTER INSERT ON side_questions BEGIN
  INSERT INTO side_fts(rowid, question, answer) VALUES (new.rowid, new.question, new.answer);
END;
CREATE TRIGGER side_ad AFTER DELETE ON side_questions BEGIN
  INSERT INTO side_fts(side_fts, rowid, question, answer) VALUES ('delete', old.rowid, old.question, old.answer);
END;
CREATE TRIGGER side_au AFTER UPDATE OF question, answer ON side_questions BEGIN
  INSERT INTO side_fts(side_fts, rowid, question, answer) VALUES ('delete', old.rowid, old.question, old.answer);
  INSERT INTO side_fts(rowid, question, answer) VALUES (new.rowid, new.question, new.answer);
END;
CREATE TRIGGER segment_side_ad AFTER DELETE ON segments BEGIN
  INSERT OR IGNORE INTO purged_side_parents(segment_id) VALUES (old.id);
  DELETE FROM side_questions WHERE segment_id=old.id;
END;

CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE agent_links (
  link TEXT PRIMARY KEY,
  session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  agent TEXT NOT NULL, native_id TEXT,
  since_item INTEGER NOT NULL DEFAULT 0,
  -- The receiving agent's last turn at the start; items with a time are compared with it.
  since_ts INTEGER,
  -- The native session was attached once; where the user moves it later, it stays.
  applied INTEGER NOT NULL DEFAULT 0,
  created_at INTEGER NOT NULL
);
-- One start of an agent, kept while its host or herdr pane is there. `id` is the host's or the pane's.
CREATE TABLE starts (
  id TEXT PRIMARY KEY,
  session_id TEXT,
  agent TEXT NOT NULL, native_id TEXT,
  cwd TEXT NOT NULL,
  tab TEXT,
  -- Native sessions of the agent in that folder before the start (JSON).
  before TEXT NOT NULL DEFAULT '[]',
  workspace TEXT NOT NULL DEFAULT 'personal',
  started_at INTEGER NOT NULL,
  recorded_at INTEGER NOT NULL,
  -- The process of its host: the record stays while it lives.
  pid INTEGER, start_ticks INTEGER
);
-- A start of a new session the user wanted private. Kept, as its session may be indexed much later.
CREATE TABLE private_starts (
  id INTEGER PRIMARY KEY,
  agent TEXT NOT NULL, native_id TEXT,
  cwd TEXT NOT NULL,
  before TEXT NOT NULL DEFAULT '[]',
  started_at INTEGER NOT NULL,
  -- The row of `starts` while the agent runs, and when it was seen to be gone.
  start TEXT, ended_at INTEGER
);
-- What each place that may have a copy of a session (`key`) should hold: the server by the id it gives itself, and the
-- account there. `url` is only where that server was last.
CREATE TABLE outbox (
  workspace TEXT NOT NULL, server TEXT NOT NULL, actor TEXT NOT NULL, url TEXT NOT NULL, key TEXT NOT NULL,
  want TEXT NOT NULL CHECK (want IN ('shared','removed')), rev INTEGER NOT NULL,
  sent_json TEXT NOT NULL DEFAULT '{}',
  next_at INTEGER NOT NULL DEFAULT 0, tries INTEGER NOT NULL DEFAULT 0, last_error TEXT,
  PRIMARY KEY (workspace, server, actor, key)
);
CREATE INDEX outbox_key ON outbox(key);
-- The one of them each workspace is joined to now, after `workspaces-state.json`.
CREATE TABLE team_accounts (workspace TEXT PRIMARY KEY, server TEXT NOT NULL, actor TEXT NOT NULL, url TEXT NOT NULL);
CREATE VIEW shared_here AS
  SELECT workspace, key, json_extract(sent_json, '$.snapshot') AS snapshot
  FROM outbox JOIN team_accounts USING (workspace, server, actor) WHERE want='shared';
CREATE TABLE crews (
  session_id TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,
  name TEXT NOT NULL, def_json TEXT NOT NULL, mode TEXT NOT NULL, status TEXT NOT NULL,
  flow_json TEXT NOT NULL, recorder_json TEXT NOT NULL, runtime_json TEXT NOT NULL DEFAULT '{}',
  -- The frozen, filtered dialog and title of the session at conversion.
  before_dialog TEXT NOT NULL DEFAULT '[]', before_title TEXT NOT NULL DEFAULT '',
  created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL
);
CREATE TABLE crew_roles (
  session_id TEXT NOT NULL REFERENCES crews(session_id) ON DELETE CASCADE, role TEXT NOT NULL,
  native_id TEXT, tokens_new INTEGER NOT NULL DEFAULT 0, tokens_cached INTEGER NOT NULL DEFAULT 0,
  tokens_out INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (session_id, role)
);
CREATE TABLE crew_jobs (
  id INTEGER PRIMARY KEY, session_id TEXT NOT NULL REFERENCES crews(session_id) ON DELETE CASCADE,
  ord INTEGER NOT NULL, round INTEGER NOT NULL, role TEXT NOT NULL, instruction TEXT NOT NULL,
  files_json TEXT NOT NULL, status TEXT NOT NULL, report_json TEXT, facts_json TEXT,
  dismissed INTEGER NOT NULL DEFAULT 0, started_at INTEGER, ended_at INTEGER, UNIQUE (session_id, ord)
);
CREATE TABLE crew_events (
  id INTEGER PRIMARY KEY, session_id TEXT NOT NULL REFERENCES crews(session_id) ON DELETE CASCADE,
  ts INTEGER NOT NULL, kind TEXT NOT NULL, role TEXT, task_id INTEGER, parent_id INTEGER,
  text TEXT NOT NULL, payload_json TEXT NOT NULL
);
CREATE INDEX crew_event_session ON crew_events(session_id,id);
CREATE TABLE crew_inbox (
  id INTEGER PRIMARY KEY, session_id TEXT NOT NULL REFERENCES crews(session_id) ON DELETE CASCADE,
  role TEXT NOT NULL, turn_id TEXT NOT NULL, kind TEXT NOT NULL, payload_json TEXT NOT NULL,
  status TEXT NOT NULL, answer_json TEXT, answered_by TEXT, created_at INTEGER NOT NULL,
  answered_at INTEGER
);
CREATE INDEX crew_inbox_turn ON crew_inbox(session_id,turn_id,id);
CREATE TABLE crew_native_sessions (
  agent TEXT NOT NULL,
  native_id TEXT NOT NULL,
  crew_session_id TEXT NOT NULL,
  role TEXT NOT NULL,
  PRIMARY KEY (agent, native_id)
);

-- BEGIN btw
CREATE TABLE IF NOT EXISTS asides (
  id INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  agent TEXT NOT NULL, model TEXT NOT NULL, effort TEXT NOT NULL, native_id TEXT,
  seen_event INTEGER NOT NULL DEFAULT 0, created_at INTEGER NOT NULL, UNIQUE(agent,native_id)
);
CREATE INDEX IF NOT EXISTS asides_session ON asides(session_id,id);
CREATE TABLE IF NOT EXISTS aside_messages (
  id INTEGER PRIMARY KEY, aside_id INTEGER NOT NULL REFERENCES asides(id) ON DELETE CASCADE,
  kind TEXT NOT NULL CHECK(kind IN ('question','answer')), text TEXT NOT NULL, at INTEGER NOT NULL,
  state TEXT NOT NULL CHECK(state IN ('waiting','running','done','failed')), error TEXT NOT NULL DEFAULT '', tokens INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS aside_history ON aside_messages(aside_id,id);
-- An agent can keep the transcript after deletion. Keep only the same exclusion as for a retired role.
CREATE TRIGGER IF NOT EXISTS aside_retired AFTER DELETE ON asides WHEN old.native_id IS NOT NULL BEGIN
  INSERT OR IGNORE INTO crew_native_sessions(agent,native_id,crew_session_id,role)
  VALUES(old.agent,old.native_id,old.session_id,'btw');
END;
-- END btw
