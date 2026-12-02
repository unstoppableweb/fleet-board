ALTER TABLE agents ADD COLUMN parent TEXT REFERENCES agents(id);
ALTER TABLE agents ADD COLUMN expires_at INTEGER;
CREATE INDEX agents_parent_name ON agents(parent,name,id);
CREATE INDEX agents_expiry_due ON agents(expires_at,id)
    WHERE state='active' AND expires_at IS NOT NULL;

ALTER TABLE events ADD COLUMN actor_parent TEXT REFERENCES agents(id);

ALTER TABLE delivery_channels ADD COLUMN pending_session TEXT;
ALTER TABLE delivery_channels ADD COLUMN repoint_refused TEXT;
