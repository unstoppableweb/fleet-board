-- IDs use their canonical prefixed TEXT encoding. JSON projections preserve
-- domain types; indexed scalar columns drive all selection and pagination.
CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS projects (
 id TEXT PRIMARY KEY, slug TEXT NOT NULL COLLATE NOCASE UNIQUE,
 name TEXT NOT NULL, description TEXT NOT NULL, version INTEGER NOT NULL,
 created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL,
 next_number INTEGER NOT NULL DEFAULT 1, data TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS projects_slug_order ON projects(slug COLLATE BINARY);
CREATE TABLE IF NOT EXISTS statuses (
 id TEXT PRIMARY KEY, project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
 name TEXT NOT NULL COLLATE NOCASE, category TEXT NOT NULL, position INTEGER NOT NULL,
 color TEXT, data TEXT NOT NULL, UNIQUE(project_id,name));
CREATE INDEX IF NOT EXISTS statuses_order ON statuses(project_id,position,id);
CREATE TABLE IF NOT EXISTS tasks (
 id TEXT PRIMARY KEY, project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
 status_id TEXT NOT NULL REFERENCES statuses(id), number INTEGER NOT NULL,
 key TEXT, key_fingerprint TEXT, title TEXT NOT NULL, description TEXT NOT NULL,
 assignee TEXT, priority INTEGER NOT NULL, rank TEXT NOT NULL COLLATE BINARY,
 parent_id TEXT REFERENCES tasks(id), version INTEGER NOT NULL,
 comment_count INTEGER NOT NULL, child_count INTEGER NOT NULL,
 created_by TEXT NOT NULL REFERENCES agents(id), created_by_name TEXT NOT NULL, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL,
 status_changed_at INTEGER NOT NULL, claimed_at INTEGER, completed_at INTEGER,
 card TEXT NOT NULL, data TEXT NOT NULL, UNIQUE(project_id,number));
-- Status ids are globally unique, so column order is keyed on status_id
-- alone: every per-column lookup (neighbours, paging, re-spacing, counts)
-- filters by status_id and must not scan the table.
CREATE INDEX IF NOT EXISTS tasks_column ON tasks(status_id,rank,id);
CREATE INDEX IF NOT EXISTS tasks_claim_next ON tasks(project_id,status_id,priority DESC,rank,id) WHERE assignee IS NULL;
CREATE UNIQUE INDEX IF NOT EXISTS tasks_key ON tasks(project_id,key) WHERE key IS NOT NULL;
CREATE INDEX IF NOT EXISTS tasks_parent ON tasks(parent_id);
CREATE TABLE IF NOT EXISTS task_labels (task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,label TEXT NOT NULL,PRIMARY KEY(task_id,label));
CREATE INDEX IF NOT EXISTS labels_task ON task_labels(label,task_id);
CREATE TABLE IF NOT EXISTS task_links (task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,position INTEGER NOT NULL,data TEXT NOT NULL,PRIMARY KEY(task_id,position));
CREATE TABLE IF NOT EXISTS comments (id TEXT PRIMARY KEY,task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,created_at INTEGER NOT NULL,author TEXT NOT NULL REFERENCES agents(id),author_name TEXT NOT NULL,data TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS comments_task ON comments(task_id,created_at,id);
CREATE TABLE IF NOT EXISTS events (seq INTEGER PRIMARY KEY AUTOINCREMENT,tag INTEGER NOT NULL,at INTEGER NOT NULL,project_id TEXT,task_id TEXT,actor TEXT REFERENCES agents(id),actor_name TEXT NOT NULL,kind TEXT NOT NULL,data TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS events_task ON events(task_id,seq);
CREATE INDEX IF NOT EXISTS events_project ON events(project_id,seq);
CREATE TABLE IF NOT EXISTS idempotency (agent TEXT NOT NULL REFERENCES agents(id),key TEXT NOT NULL,method TEXT NOT NULL,fingerprint TEXT NOT NULL,result TEXT NOT NULL,cursor TEXT NOT NULL,created_at INTEGER NOT NULL,PRIMARY KEY(agent,key));

CREATE INDEX IF NOT EXISTS idempotency_age ON idempotency(created_at);

CREATE TABLE agents (
 id TEXT PRIMARY KEY, name TEXT NOT NULL COLLATE NOCASE UNIQUE,
 token_sha256 BLOB NOT NULL UNIQUE CHECK(length(token_sha256)=32),
 kind TEXT NOT NULL, display_name TEXT, harness TEXT, harness_ref TEXT,
 state TEXT NOT NULL, created_at INTEGER NOT NULL, last_seen_at INTEGER,
 data TEXT NOT NULL);
