-- Documents and pictures the team shares whole (files that aren't text),
-- newest version only, sealed with the session's key like its other content.
CREATE TABLE IF NOT EXISTS session_blobs (
    session_id TEXT NOT NULL,
    lane TEXT NOT NULL DEFAULT '',
    path TEXT NOT NULL,
    content TEXT NOT NULL,
    hash TEXT NOT NULL,
    size INTEGER NOT NULL,
    user_id TEXT NOT NULL,
    updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    PRIMARY KEY (session_id, lane, path)
);
