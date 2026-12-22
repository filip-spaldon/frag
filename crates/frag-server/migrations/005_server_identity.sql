-- The server's own identity, made once: clients check it before they send anything, so an address that leads to
-- another server is noticed.

CREATE TABLE IF NOT EXISTS server_identity (
    only_row BOOLEAN PRIMARY KEY DEFAULT TRUE CHECK (only_row),
    id       TEXT NOT NULL
);

INSERT INTO server_identity (id) VALUES (gen_random_uuid()::text) ON CONFLICT DO NOTHING;
