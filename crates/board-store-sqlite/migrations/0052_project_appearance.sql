CREATE TEMP TABLE project_appearance_guard (
    ok INTEGER NOT NULL CONSTRAINT "expected item JSON without icon or color" CHECK (ok = 1)
);
INSERT INTO project_appearance_guard SELECT NOT EXISTS (
    SELECT 1 FROM items
    WHERE json_type(card) IS NOT 'object' OR json_type(data) IS NOT 'object'
       OR json_type(card, '$.icon') IS NOT NULL OR json_type(card, '$.color') IS NOT NULL
       OR json_type(data, '$.icon') IS NOT NULL OR json_type(data, '$.color') IS NOT NULL
);
DROP TABLE project_appearance_guard;
