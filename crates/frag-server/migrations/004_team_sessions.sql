-- Team sessions: idempotent upload by source, tombstones, and turn-level text search chunks.

ALTER TABLE shared_sessions
    ADD COLUMN IF NOT EXISTS source_id TEXT,
    ADD COLUMN IF NOT EXISTS agent TEXT NOT NULL DEFAULT '',
    ADD COLUMN IF NOT EXISTS projects TEXT[] NOT NULL DEFAULT '{}',
    ADD COLUMN IF NOT EXISTS rev BIGINT NOT NULL DEFAULT 0;

CREATE UNIQUE INDEX IF NOT EXISTS idx_shared_sessions_ws_actor_source
    ON shared_sessions(workspace_id, shared_by, source_id)
    WHERE source_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_shared_sessions_projects
    ON shared_sessions USING gin (projects);

CREATE TABLE IF NOT EXISTS session_tombstones (
    workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    actor        TEXT NOT NULL,
    source_id    TEXT NOT NULL,
    rev          BIGINT NOT NULL,
    deleted_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (workspace_id, actor, source_id)
);

CREATE TABLE IF NOT EXISTS session_chunks (
    session_id TEXT NOT NULL REFERENCES shared_sessions(id) ON DELETE CASCADE,
    ord        INTEGER NOT NULL,
    turn       INTEGER NOT NULL,
    text       TEXT NOT NULL,
    tsv        TSVECTOR GENERATED ALWAYS AS (
        to_tsvector('simple', coalesce(text, ''))
    ) STORED,
    PRIMARY KEY (session_id, ord)
);

CREATE INDEX IF NOT EXISTS idx_session_chunks_tsv
    ON session_chunks USING gin (tsv);

CREATE INDEX IF NOT EXISTS idx_session_chunks_session_turn
    ON session_chunks (session_id, turn);
