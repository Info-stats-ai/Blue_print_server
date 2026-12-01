-- A short code people can read out or type to join a session, in place of
-- the long invite. It stands for the same invite: the owner still lets each
-- person in.
ALTER TABLE sessions ADD COLUMN join_code TEXT;
CREATE UNIQUE INDEX IF NOT EXISTS sessions_join_code ON sessions (join_code) WHERE join_code IS NOT NULL;
