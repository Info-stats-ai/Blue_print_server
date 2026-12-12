-- Sign-in now comes before the download, so each download has a name on it.
-- `via` says how it was fetched: the site's button ("site"), the person's own
-- install line ("line"), or a session's invite line ("invite": that person
-- signs in inside the app, so `user_id` is empty here).
CREATE TABLE IF NOT EXISTS downloads (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    user_id TEXT,
    platform TEXT NOT NULL,
    via TEXT NOT NULL,
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))
);
CREATE INDEX IF NOT EXISTS downloads_by_time ON downloads (created_at);

-- The key in a signed-in person's install line: it stands for them when the
-- line fetches the installer from a terminal, where there is no browser to
-- be signed in.
CREATE TABLE IF NOT EXISTS install_keys (
    key TEXT PRIMARY KEY NOT NULL,
    user_id TEXT NOT NULL UNIQUE,
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))
);
