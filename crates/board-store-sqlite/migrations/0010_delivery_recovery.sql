ALTER TABLE delivery_channels ADD COLUMN next_probe_at INTEGER;
CREATE INDEX delivery_channels_probe_due
    ON delivery_channels(next_probe_at)
    WHERE state='degraded' AND active=1;
UPDATE delivery_channels SET next_probe_at=0 WHERE state='degraded';

ALTER TABLE deliveries ADD COLUMN failing_ms INTEGER NOT NULL DEFAULT 0;
ALTER TABLE deliveries ADD COLUMN interval_at INTEGER;
ALTER TABLE deliveries ADD COLUMN waits INTEGER NOT NULL DEFAULT 0;
