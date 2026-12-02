-- When its owner ended the session for everyone. Nobody connects to or
-- joins an ended session again; what it stored stays as it was.
ALTER TABLE sessions ADD COLUMN ended_at TEXT;
