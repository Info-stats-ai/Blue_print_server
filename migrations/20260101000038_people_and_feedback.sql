-- What the owner knows about an account besides its email: how the person
-- signs in and when the app last checked in.
ALTER TABLE users ADD COLUMN signed_in_with TEXT NOT NULL DEFAULT '';  -- github, google or email
ALTER TABLE users ADD COLUMN last_seen_at TEXT;                        -- UTC

-- What people tell us: from the website's feedback page, which the app's
-- Help menu opens. `user_id` is set when the sender was signed in.
CREATE TABLE IF NOT EXISTS feedback (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    created_at TEXT NOT NULL,                   -- UTC
    user_id TEXT,
    email TEXT NOT NULL DEFAULT '',             -- where to answer, if they gave one
    kind TEXT NOT NULL DEFAULT '',              -- problem, idea or other
    text TEXT NOT NULL,
    app_version TEXT NOT NULL DEFAULT '',
    os TEXT NOT NULL DEFAULT ''
);
