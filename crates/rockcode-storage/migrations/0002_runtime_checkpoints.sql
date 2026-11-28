ALTER TABLE runs ADD COLUMN checkpoint_json TEXT;
ALTER TABLE runs ADD COLUMN checkpoint_version INTEGER;

CREATE TABLE IF NOT EXISTS app_metadata (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
ALTER TABLE runs ADD COLUMN checkpoint_state TEXT NOT NULL DEFAULT 'ready'
    CHECK(checkpoint_state IN ('ready', 'claimed'));
