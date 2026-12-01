-- When a chat was closed, so the most recently closed ones can be offered
-- for reopening.
ALTER TABLE session_chats ADD COLUMN closed_at TEXT;
