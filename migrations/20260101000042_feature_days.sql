-- What people do in the app, by name: how many times a day each person used
-- a named part of it (asked their AI, opened a terminal, shared files). The
-- app sends names and counts with its usage beat; never what was typed,
-- opened or said.
CREATE TABLE IF NOT EXISTS feature_days (
    user_id TEXT NOT NULL,
    day TEXT NOT NULL,
    feature TEXT NOT NULL,
    count INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (user_id, day, feature)
);
