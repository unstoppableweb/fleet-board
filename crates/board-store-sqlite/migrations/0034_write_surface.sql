ALTER TABLE events ADD COLUMN surface TEXT CHECK(surface IS NULL OR surface IN ('cli','web','mcp','hook','api'));
