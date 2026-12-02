-- A file removed for everyone (an undone AI run, a deleted file). Its
-- versions stay readable; the project as of a later moment no longer has it.
CREATE TABLE IF NOT EXISTS file_removals (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id TEXT NOT NULL,
    branch TEXT NOT NULL DEFAULT '',
    path TEXT NOT NULL,
    -- The newest version of any file in the session when it was removed.
    after_version INTEGER NOT NULL,
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);
CREATE INDEX IF NOT EXISTS file_removals_by_path ON file_removals (session_id, branch, path);
