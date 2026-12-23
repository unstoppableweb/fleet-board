-- Reserve icon and color in boards.data. Keep old board JSON unchanged.
CREATE TEMP TABLE board_appearance_guard (
    ok INTEGER NOT NULL CONSTRAINT "expected board JSON without icon or color" CHECK (ok = 1)
);
INSERT INTO board_appearance_guard SELECT NOT EXISTS (
    SELECT 1 FROM boards
    WHERE json_type(data) IS NOT 'object'
       OR json_type(data, '$.icon') IS NOT NULL
       OR json_type(data, '$.color') IS NOT NULL
);
DROP TABLE board_appearance_guard;
