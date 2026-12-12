-- A download through a session's invite: which session it was for, so the
-- owner sees whose invite brought someone in even before they sign in.
ALTER TABLE downloads ADD COLUMN session_id TEXT;

-- How often GitHub says each installer was fetched, counted from the first
-- look on. GitHub keeps one running count per file; `fetched` adds up what it
-- grew by between looks, so a new release (whose count starts again) doesn't
-- lose what came before. Set beside the downloads that went through the site,
-- it shows how many were fetched by the file's own address, with no sign-in.
CREATE TABLE IF NOT EXISTS github_fetches (
    platform TEXT PRIMARY KEY NOT NULL,
    since TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now')),
    latest_count INTEGER NOT NULL,
    fetched INTEGER NOT NULL DEFAULT 0
);
