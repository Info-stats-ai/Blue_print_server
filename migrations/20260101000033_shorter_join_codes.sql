-- Join codes are six characters now. Old ten-character ones are dropped;
-- each session gets a new short one the next time its code is asked for.
-- Invite links are not affected.
UPDATE sessions SET join_code = NULL WHERE join_code IS NOT NULL AND length(join_code) <> 6;
