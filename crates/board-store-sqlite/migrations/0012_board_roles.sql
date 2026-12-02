ALTER TABLE board_members
ADD COLUMN role TEXT NOT NULL DEFAULT 'member'
CHECK(role IN ('admin','member'));

UPDATE boards
SET data=json_set(data,'$.move_policy','any');

UPDATE board_members
SET role='admin'
WHERE agent_id=(
    SELECT m.agent_id
    FROM board_members m
    JOIN agents a ON a.id=m.agent_id
    JOIN boards b ON b.id=m.board_id
    WHERE m.board_id=board_members.board_id
      AND a.state='active'
    ORDER BY CASE WHEN m.agent_id=b.created_by THEN 0 ELSE 1 END,
             m.joined_at,
             m.agent_id
    LIMIT 1
);
