ALTER TABLE shared_sessions ADD COLUMN IF NOT EXISTS crew JSONB
    CHECK (crew IS NULL OR (jsonb_typeof(crew) = 'object' AND access_mode = 'ro'));
