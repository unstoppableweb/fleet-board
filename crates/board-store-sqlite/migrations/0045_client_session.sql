-- 0045: record the caller session reported through Board-Session on events.
ALTER TABLE events ADD COLUMN client_session TEXT;
