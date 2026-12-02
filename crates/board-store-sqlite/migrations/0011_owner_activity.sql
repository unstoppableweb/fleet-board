ALTER TABLE items ADD COLUMN owner_active_at INTEGER;

UPDATE items
SET owner_active_at = max(coalesce(claimed_at, updated_at), updated_at),
    card = json_set(
        card,
        '$.owner_active_at',
        max(coalesce(claimed_at, updated_at), updated_at)
    ),
    data = json_set(
        data,
        '$.owner_active_at',
        max(coalesce(claimed_at, updated_at), updated_at)
    )
WHERE owner IS NOT NULL;

CREATE INDEX items_owner_activity
    ON items(owner, owner_active_at)
    WHERE owner IS NOT NULL;

CREATE INDEX items_board_kind_activity
    ON items(
        board_id,
        kind,
        (owner_active_at IS NULL),
        COALESCE(owner_active_at, 9223372036854775807),
        id
    );

CREATE INDEX items_activity
    ON items(
        (owner_active_at IS NULL),
        COALESCE(owner_active_at, 9223372036854775807),
        id
    );
