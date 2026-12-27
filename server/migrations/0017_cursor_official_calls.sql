-- Always-on summaries of Cursor official upstream runs. The table stores timing,
-- status, sizes and errors without request bodies, response chunks or trace artifacts.
CREATE TABLE cursor_official_calls (
    request_id TEXT NOT NULL PRIMARY KEY,
    attempt_id INTEGER NOT NULL CHECK (attempt_id >= 0),
    conversation_id TEXT,
    model_id TEXT,
    status TEXT NOT NULL DEFAULT 'running'
        CHECK (status IN ('running', 'completed', 'error', 'interrupted')),
    request_bytes INTEGER NOT NULL DEFAULT 0 CHECK (request_bytes >= 0),
    response_bytes INTEGER NOT NULL DEFAULT 0 CHECK (response_bytes >= 0),
    response_event_count INTEGER NOT NULL DEFAULT 0 CHECK (response_event_count >= 0),
    http_status INTEGER CHECK (http_status IS NULL OR (http_status >= 100 AND http_status <= 999)),
    received_at_ms INTEGER NOT NULL,
    first_response_at_ms INTEGER,
    finished_at_ms INTEGER,
    error_message TEXT
);

CREATE INDEX cursor_official_calls_received
ON cursor_official_calls(received_at_ms DESC);

CREATE INDEX cursor_official_calls_conversation
ON cursor_official_calls(conversation_id);
