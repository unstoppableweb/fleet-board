-- Project milestones catalog and task milestone assignment.
CREATE TABLE project_milestones (
 id TEXT PRIMARY KEY, project_id TEXT NOT NULL REFERENCES items(id) ON DELETE CASCADE,
 name TEXT NOT NULL, name_fold TEXT NOT NULL, position INTEGER NOT NULL CHECK(position >= 0),
 UNIQUE(project_id, name_fold), UNIQUE(project_id, position)) WITHOUT ROWID;
CREATE INDEX project_milestones_order ON project_milestones(project_id, position, id);
ALTER TABLE items ADD COLUMN milestone_id TEXT REFERENCES project_milestones(id) ON DELETE RESTRICT;
CREATE INDEX items_milestone ON items(milestone_id) WHERE milestone_id IS NOT NULL;
CREATE INDEX items_project_milestone_status ON items(project_id, milestone_id, status_id) WHERE kind = 'task' AND project_id IS NOT NULL;

CREATE TRIGGER items_milestone_guard_insert BEFORE INSERT ON items FOR EACH ROW
WHEN NEW.milestone_id IS NOT NULL AND (NEW.kind <> 'task' OR NEW.project_id IS NULL OR NOT EXISTS (SELECT 1 FROM project_milestones WHERE id = NEW.milestone_id AND project_id = NEW.project_id))
BEGIN SELECT RAISE(ABORT, 'milestone_project_mismatch'); END;
CREATE TRIGGER items_milestone_guard_update BEFORE UPDATE OF kind, project_id, milestone_id ON items FOR EACH ROW
WHEN (NEW.milestone_id IS NOT NULL AND (NEW.kind <> 'task' OR NEW.project_id IS NULL OR NOT EXISTS (SELECT 1 FROM project_milestones WHERE id = NEW.milestone_id AND project_id = NEW.project_id)))
  OR (NEW.kind <> OLD.kind AND NEW.kind <> 'project' AND EXISTS (SELECT 1 FROM project_milestones WHERE project_id = OLD.id))
BEGIN SELECT RAISE(ABORT, 'milestone_project_mismatch'); END;
CREATE TRIGGER project_milestones_project_insert BEFORE INSERT ON project_milestones FOR EACH ROW
WHEN NOT EXISTS (SELECT 1 FROM items WHERE id = NEW.project_id AND kind = 'project')
BEGIN SELECT RAISE(ABORT, 'milestone_requires_project'); END;
CREATE TRIGGER project_milestones_project_update BEFORE UPDATE OF project_id ON project_milestones FOR EACH ROW
WHEN NEW.project_id <> OLD.project_id
BEGIN SELECT RAISE(ABORT, 'milestone_project_immutable'); END;
