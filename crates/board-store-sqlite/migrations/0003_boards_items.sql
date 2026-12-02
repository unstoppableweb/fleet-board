-- Phase 6 reset. Agents, settings and meta survive this transaction.
CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE boards (
 id TEXT PRIMARY KEY, slug TEXT NOT NULL COLLATE NOCASE UNIQUE,
 name TEXT NOT NULL, description TEXT NOT NULL, instructions TEXT NOT NULL,
 instructions_version INTEGER NOT NULL, version INTEGER NOT NULL,
 created_by TEXT NOT NULL REFERENCES agents(id), created_at INTEGER NOT NULL,
 updated_at INTEGER NOT NULL, next_number INTEGER NOT NULL DEFAULT 1, data TEXT NOT NULL);
CREATE INDEX boards_slug_order ON boards(slug COLLATE BINARY);
CREATE TABLE board_members (
 board_id TEXT NOT NULL REFERENCES boards(id) ON DELETE CASCADE,
 agent_id TEXT NOT NULL REFERENCES agents(id), joined_at INTEGER NOT NULL,
 PRIMARY KEY(board_id,agent_id));
CREATE INDEX board_members_agent ON board_members(agent_id,board_id);
CREATE TABLE statuses (
 id TEXT PRIMARY KEY, board_id TEXT NOT NULL REFERENCES boards(id) ON DELETE CASCADE,
 kind TEXT NOT NULL CHECK(kind IN ('task','project')), name TEXT NOT NULL COLLATE NOCASE,
 category TEXT NOT NULL, position INTEGER NOT NULL, color TEXT, data TEXT NOT NULL,
 UNIQUE(board_id,kind,name));
CREATE INDEX statuses_order ON statuses(board_id,kind,position,id);
CREATE TABLE items (
 id TEXT PRIMARY KEY, board_id TEXT NOT NULL REFERENCES boards(id) ON DELETE CASCADE,
 kind TEXT NOT NULL CHECK(kind IN ('task','project')),
 status_id TEXT NOT NULL REFERENCES statuses(id), number INTEGER NOT NULL,
 key TEXT, key_fingerprint TEXT, title TEXT NOT NULL, description TEXT NOT NULL,
 owner TEXT REFERENCES agents(id), priority INTEGER NOT NULL, rank TEXT NOT NULL COLLATE BINARY,
 project_id TEXT REFERENCES items(id), parent_id TEXT REFERENCES items(id), version INTEGER NOT NULL,
 comment_count INTEGER NOT NULL, child_count INTEGER, task_count INTEGER, open_task_count INTEGER,
 created_by TEXT NOT NULL REFERENCES agents(id), created_by_name TEXT NOT NULL,
 created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, status_changed_at INTEGER NOT NULL,
 claimed_at INTEGER, completed_at INTEGER, card TEXT NOT NULL, data TEXT NOT NULL,
 UNIQUE(board_id,number), CHECK(kind='task' OR (project_id IS NULL AND parent_id IS NULL)));
CREATE INDEX items_column ON items(status_id,rank,id);
CREATE INDEX items_claim_next ON items(board_id,status_id,priority DESC,rank,id) WHERE kind='task' AND owner IS NULL;
CREATE UNIQUE INDEX items_key ON items(board_id,key) WHERE key IS NOT NULL;
CREATE INDEX items_project ON items(project_id);
CREATE INDEX items_parent ON items(parent_id);
CREATE INDEX items_owner ON items(owner);
CREATE TABLE item_watchers (
 item TEXT NOT NULL REFERENCES items(id) ON DELETE CASCADE,
 agent TEXT NOT NULL REFERENCES agents(id), PRIMARY KEY(item,agent));
CREATE INDEX item_watchers_agent ON item_watchers(agent,item);
CREATE TABLE labels (
 id TEXT PRIMARY KEY, board_id TEXT NOT NULL REFERENCES boards(id) ON DELETE CASCADE,
 name TEXT NOT NULL, name_fold TEXT NOT NULL, color TEXT, description TEXT,
 group_id TEXT REFERENCES labels(id) ON DELETE SET NULL, applies_to TEXT NOT NULL,
 version INTEGER NOT NULL, created_by TEXT NOT NULL REFERENCES agents(id),
 created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, data TEXT NOT NULL,
 UNIQUE(board_id,name_fold));
CREATE INDEX labels_group ON labels(group_id);
CREATE TABLE item_labels (
 item_id TEXT NOT NULL REFERENCES items(id) ON DELETE CASCADE,
 label_id TEXT NOT NULL REFERENCES labels(id) ON DELETE CASCADE,
 PRIMARY KEY(item_id,label_id));
CREATE INDEX item_labels_label ON item_labels(label_id,item_id);
CREATE TABLE item_links (item_id TEXT NOT NULL REFERENCES items(id) ON DELETE CASCADE,
 position INTEGER NOT NULL,data TEXT NOT NULL,PRIMARY KEY(item_id,position));
CREATE TABLE comments (id TEXT PRIMARY KEY,item_id TEXT NOT NULL REFERENCES items(id) ON DELETE CASCADE,
 created_at INTEGER NOT NULL,author TEXT NOT NULL REFERENCES agents(id),author_name TEXT NOT NULL,data TEXT NOT NULL);
CREATE INDEX comments_item ON comments(item_id,created_at,id);
CREATE TABLE events (seq INTEGER PRIMARY KEY AUTOINCREMENT,tag INTEGER NOT NULL,at INTEGER NOT NULL,
 board_id TEXT,item_id TEXT,actor TEXT REFERENCES agents(id),actor_name TEXT NOT NULL,kind TEXT NOT NULL,data TEXT NOT NULL);
CREATE INDEX events_item ON events(item_id,seq);
CREATE INDEX events_board ON events(board_id,seq);
CREATE TABLE idempotency (agent TEXT NOT NULL REFERENCES agents(id),key TEXT NOT NULL,method TEXT NOT NULL,
 fingerprint TEXT NOT NULL,result TEXT NOT NULL,cursor TEXT NOT NULL,created_at INTEGER NOT NULL,PRIMARY KEY(agent,key));
CREATE INDEX idempotency_age ON idempotency(created_at);
