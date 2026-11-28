CREATE TABLE IF NOT EXISTS schema_migrations (
    version INTEGER PRIMARY KEY,
    name TEXT NOT NULL,
    applied_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS sessions (
    session_id TEXT PRIMARY KEY,
    workspace_id TEXT NOT NULL,
    title TEXT NOT NULL CHECK(length(title) BETWEEN 1 AND 240),
    status TEXT NOT NULL CHECK(status IN (
        'created', 'idle', 'running', 'waiting_approval', 'waiting_input',
        'waiting_child', 'queued', 'disconnected', 'recovering',
        'completed', 'failed', 'cancelled', 'archived'
    )),
    owner_id TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    current_run_id TEXT,
    version INTEGER NOT NULL DEFAULT 1 CHECK(version >= 1),
    last_event_seq INTEGER NOT NULL DEFAULT 0 CHECK(last_event_seq >= 0),
    archived_at TEXT
);

CREATE TABLE IF NOT EXISTS runs (
    run_id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL REFERENCES sessions(session_id) ON DELETE RESTRICT,
    status TEXT NOT NULL CHECK(status IN (
        'queued', 'starting', 'running', 'waiting_approval', 'waiting_input',
        'waiting_child', 'cancelling', 'recovering', 'completed', 'failed',
        'cancelled', 'lost'
    )),
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    completed_at TEXT
);

CREATE INDEX IF NOT EXISTS idx_runs_session_created
    ON runs(session_id, created_at DESC);

CREATE TABLE IF NOT EXISTS session_events (
    event_id TEXT PRIMARY KEY,
    aggregate_type TEXT NOT NULL CHECK(aggregate_type IN (
        'session', 'workspace', 'task', 'executor', 'organization'
    )),
    aggregate_id TEXT NOT NULL,
    seq INTEGER NOT NULL CHECK(seq >= 1),
    schema_version INTEGER NOT NULL CHECK(schema_version >= 1),
    event_type TEXT NOT NULL CHECK(length(event_type) BETWEEN 3 AND 160),
    occurred_at TEXT NOT NULL,
    correlation_id TEXT NOT NULL,
    causation_id TEXT,
    payload_json TEXT NOT NULL,
    UNIQUE(aggregate_type, aggregate_id, seq)
);

CREATE INDEX IF NOT EXISTS idx_session_events_replay
    ON session_events(aggregate_type, aggregate_id, seq);

CREATE TABLE IF NOT EXISTS approvals (
    approval_id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL REFERENCES sessions(session_id) ON DELETE RESTRICT,
    run_id TEXT NOT NULL REFERENCES runs(run_id) ON DELETE RESTRICT,
    tool_call_id TEXT NOT NULL,
    status TEXT NOT NULL CHECK(status IN (
        'pending', 'approved', 'denied', 'expired', 'revoked', 'cancelled'
    )),
    request_json TEXT NOT NULL,
    decision TEXT CHECK(decision IN (
        'approve_once', 'approve_for_session', 'deny'
    )),
    actor_id TEXT,
    justification TEXT,
    requested_at TEXT NOT NULL,
    decided_at TEXT,
    expires_at TEXT,
    UNIQUE(run_id, tool_call_id)
);

CREATE INDEX IF NOT EXISTS idx_approvals_pending_session
    ON approvals(session_id, status, requested_at);
