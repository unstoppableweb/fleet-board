ALTER TABLE events ADD COLUMN via TEXT CHECK(via IS NULL OR via='local_admin');
