-- Chats inside a session: each is its own thread of messages, while the
-- people, files, tasks and activity stay shared. A message with an empty
-- `chat_id` belongs to the session's first chat ("Main"), which has no row.
ALTER TABLE chat_messages ADD COLUMN chat_id TEXT NOT NULL DEFAULT '';
CREATE INDEX IF NOT EXISTS idx_chat_messages_chat ON chat_messages(session_id, chat_id, id);

CREATE TABLE IF NOT EXISTS session_chats (
    id TEXT NOT NULL,
    session_id TEXT NOT NULL,
    -- Sealed with the session's key, like the messages.
    title TEXT NOT NULL,
    created_by TEXT NOT NULL,
    closed INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    PRIMARY KEY (session_id, id)
);
