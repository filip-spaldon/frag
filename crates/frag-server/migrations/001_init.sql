-- frag-server PostgreSQL 17 + pgvector initial schema

CREATE TABLE IF NOT EXISTS admin_users (
    username      TEXT PRIMARY KEY,
    password_hash TEXT NOT NULL,
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS workspaces (
    id             TEXT PRIMARY KEY,
    name           TEXT NOT NULL,
    secret_policy  TEXT NOT NULL DEFAULT 'strict' CHECK (secret_policy IN ('strict', 'redact')),
    auto_publish   TEXT NOT NULL DEFAULT 'live' CHECK (auto_publish IN ('live', 'review', 'manual')),
    extra_patterns JSONB NOT NULL DEFAULT '[]'::jsonb,
    embed_model    TEXT NOT NULL DEFAULT '',
    created_at     TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at     TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS tokens (
    id           TEXT PRIMARY KEY,
    workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    actor        TEXT NOT NULL,
    role         TEXT NOT NULL CHECK (role IN ('ro', 'rw', 'admin')),
    prefix       TEXT NOT NULL,
    token_hash   TEXT NOT NULL UNIQUE,
    expires_at   TIMESTAMPTZ,
    revoked_at   TIMESTAMPTZ,
    last_used_at TIMESTAMPTZ,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS idx_tokens_workspace ON tokens(workspace_id, created_at DESC);
CREATE INDEX IF NOT EXISTS idx_tokens_hash ON tokens(token_hash);

CREATE TABLE IF NOT EXISTS web_sessions (
    session_hash TEXT PRIMARY KEY,
    username     TEXT NOT NULL,
    role         TEXT NOT NULL CHECK (role IN ('ro', 'rw', 'admin')),
    workspace_id TEXT REFERENCES workspaces(id) ON DELETE CASCADE,
    token_id     TEXT REFERENCES tokens(id) ON DELETE CASCADE,
    expires_at   TIMESTAMPTZ NOT NULL,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS idx_web_sessions_expires ON web_sessions(expires_at);
CREATE INDEX IF NOT EXISTS idx_web_sessions_token ON web_sessions(token_id);

CREATE TABLE IF NOT EXISTS notes (
    id              TEXT PRIMARY KEY,
    workspace_id    TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    title           TEXT NOT NULL,
    description     TEXT NOT NULL DEFAULT '',
    body            TEXT NOT NULL,
    kind            TEXT NOT NULL DEFAULT 'fact',
    topics          TEXT[] NOT NULL DEFAULT '{}',
    tags            TEXT[] NOT NULL DEFAULT '{}',
    projects        TEXT[] NOT NULL DEFAULT '{}',
    status          TEXT NOT NULL DEFAULT 'active'
                    CHECK (status IN ('active', 'pending_review', 'superseded', 'archived')),
    author          TEXT NOT NULL,
    confirmations   INTEGER NOT NULL DEFAULT 1,
    version         BIGINT NOT NULL DEFAULT 1,
    supersedes      TEXT[] NOT NULL DEFAULT '{}',
    verified_at     TIMESTAMPTZ,
    embedding_raw   REAL[],
    embedding_model TEXT,
    search_tsv      TSVECTOR GENERATED ALWAYS AS (
        setweight(to_tsvector('simple', coalesce(title, '')), 'A') ||
        setweight(to_tsvector('simple', coalesce(description, '')), 'B') ||
        setweight(to_tsvector('simple', coalesce(body, '')), 'C')
    ) STORED,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS idx_notes_workspace_status ON notes(workspace_id, status, updated_at DESC);
CREATE INDEX IF NOT EXISTS idx_notes_topics ON notes USING gin (topics);
CREATE INDEX IF NOT EXISTS idx_notes_projects ON notes USING gin (projects);
CREATE INDEX IF NOT EXISTS idx_notes_search_tsv ON notes USING gin (search_tsv);

-- Enable pgvector + HNSW cosine index when the extension is available on the PostgreSQL server.
DO $$
BEGIN
    CREATE EXTENSION IF NOT EXISTS vector;
    ALTER TABLE notes ADD COLUMN IF NOT EXISTS embedding vector(1024);
    CREATE INDEX IF NOT EXISTS idx_notes_embedding_hnsw
        ON notes USING hnsw (embedding vector_cosine_ops);
EXCEPTION
    WHEN undefined_file OR feature_not_supported OR insufficient_privilege THEN
        NULL;
END
$$;

CREATE TABLE IF NOT EXISTS shared_sessions (
    id              TEXT PRIMARY KEY,
    workspace_id    TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    title           TEXT NOT NULL,
    summary         TEXT NOT NULL DEFAULT '',
    topics          TEXT[] NOT NULL DEFAULT '{}',
    shared_by       TEXT NOT NULL,
    access_mode     TEXT NOT NULL DEFAULT 'ro' CHECK (access_mode IN ('ro', 'rw')),
    locked_by       TEXT,
    lock_token      TEXT,
    lock_expires_at TIMESTAMPTZ,
    version         BIGINT NOT NULL DEFAULT 1,
    turns           JSONB NOT NULL DEFAULT '[]'::jsonb,
    tools_included  BOOLEAN NOT NULL DEFAULT FALSE,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS idx_shared_sessions_ws ON shared_sessions(workspace_id, updated_at DESC);
CREATE INDEX IF NOT EXISTS idx_shared_sessions_topics ON shared_sessions USING gin (topics);

CREATE TABLE IF NOT EXISTS audit_events (
    id           BIGSERIAL PRIMARY KEY,
    workspace_id TEXT REFERENCES workspaces(id) ON DELETE CASCADE,
    actor        TEXT NOT NULL,
    action       TEXT NOT NULL,
    target_id    TEXT,
    detail       JSONB NOT NULL DEFAULT '{}'::jsonb,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS idx_audit_ws_created ON audit_events(workspace_id, created_at DESC);
CREATE INDEX IF NOT EXISTS idx_audit_ws_action ON audit_events(workspace_id, action, created_at DESC);
