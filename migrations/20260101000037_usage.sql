-- Who uses I and how much: what the owner shows when asked for numbers.
-- Nothing of anyone's work is in here: no code, file names or messages,
-- and no network addresses.

-- One row per account per day the app was open.
CREATE TABLE IF NOT EXISTS usage_days (
    user_id TEXT NOT NULL,
    day TEXT NOT NULL,                          -- YYYY-MM-DD, UTC
    opens INTEGER NOT NULL DEFAULT 0,           -- times the app was started
    solo_minutes INTEGER NOT NULL DEFAULT 0,    -- working alone, as the app reports it
    app_version TEXT NOT NULL DEFAULT '',
    os TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (user_id, day)
);

-- One row per stay in a session: each connection this server carried.
CREATE TABLE IF NOT EXISTS session_stays (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id TEXT NOT NULL,
    user_id TEXT NOT NULL,
    joined_at TEXT NOT NULL,                    -- UTC
    left_at TEXT,                               -- NULL while they are in
    region TEXT NOT NULL DEFAULT ''             -- where the server that carried it runs
);
CREATE INDEX IF NOT EXISTS session_stays_joined ON session_stays (joined_at);

-- Installers handed out, per day and platform.
CREATE TABLE IF NOT EXISTS download_days (
    day TEXT NOT NULL,
    platform TEXT NOT NULL,
    count INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (day, platform)
);

-- Pages of the website shown, per day.
CREATE TABLE IF NOT EXISTS page_view_days (
    day TEXT NOT NULL,
    path TEXT NOT NULL,
    count INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (day, path)
);

-- One row per visitor per day. `visitor` is a one-way mark that changes
-- every day, so a person can't be followed from one day to the next and
-- their address can't be read back out of it.
CREATE TABLE IF NOT EXISTS visitor_days (
    day TEXT NOT NULL,
    visitor TEXT NOT NULL,
    PRIMARY KEY (day, visitor)
);

-- The other sites visitors came from, per day.
CREATE TABLE IF NOT EXISTS referrer_days (
    day TEXT NOT NULL,
    host TEXT NOT NULL,
    count INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (day, host)
);
