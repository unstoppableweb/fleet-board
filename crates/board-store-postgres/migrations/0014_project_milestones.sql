-- PostgreSQL migration 0014: SQLite 51 project_milestones and items.milestone_id.
SELECT "__workspace__".acquire_workspace_write_lock();
CREATE TABLE "__workspace__".project_milestones (
 id pg_catalog.text COLLATE pg_catalog."C" PRIMARY KEY,
 project_id pg_catalog.text COLLATE pg_catalog."C" NOT NULL REFERENCES "__workspace__".items (id) ON DELETE CASCADE,
 name pg_catalog.text COLLATE pg_catalog."C" NOT NULL, name_fold pg_catalog.text COLLATE pg_catalog."C" NOT NULL,
 position pg_catalog.int8 NOT NULL CHECK (position OPERATOR(pg_catalog.>=) 0::pg_catalog.int8),
 UNIQUE (project_id, name_fold), UNIQUE (project_id, position));
CREATE INDEX project_milestones_order ON "__workspace__".project_milestones (project_id, position, id);
ALTER TABLE "__workspace__".items ADD COLUMN milestone_id pg_catalog.text COLLATE pg_catalog."C"
 REFERENCES "__workspace__".project_milestones (id) ON DELETE RESTRICT;
CREATE INDEX items_milestone ON "__workspace__".items (milestone_id NULLS FIRST) WHERE milestone_id IS NOT NULL;
CREATE INDEX items_project_milestone_status ON "__workspace__".items (project_id NULLS FIRST, milestone_id NULLS FIRST, status_id)
 WHERE kind OPERATOR(pg_catalog.=) 'task' AND project_id IS NOT NULL;

CREATE FUNCTION "__workspace__".guard_milestone() RETURNS pg_catalog.trigger LANGUAGE plpgsql VOLATILE SET search_path TO '' AS $milestone$
BEGIN
 IF TG_TABLE_NAME OPERATOR(pg_catalog.=) 'items' THEN
  IF NEW.milestone_id IS NOT NULL AND (NEW.kind OPERATOR(pg_catalog.<>) 'task' OR NEW.project_id IS NULL OR NOT EXISTS (
   SELECT 1 FROM "__workspace__".project_milestones WHERE id OPERATOR(pg_catalog.=) NEW.milestone_id AND project_id OPERATOR(pg_catalog.=) NEW.project_id)) THEN
   RAISE EXCEPTION USING ERRCODE = '23514', MESSAGE = 'milestone_project_mismatch';
  END IF;
  IF TG_OP OPERATOR(pg_catalog.=) 'UPDATE' AND NEW.kind OPERATOR(pg_catalog.<>) OLD.kind AND NEW.kind OPERATOR(pg_catalog.<>) 'project' AND EXISTS (
   SELECT 1 FROM "__workspace__".project_milestones WHERE project_id OPERATOR(pg_catalog.=) OLD.id) THEN
   RAISE EXCEPTION USING ERRCODE = '23514', MESSAGE = 'milestone_requires_project';
  END IF;
  RETURN NEW;
 END IF;
 IF TG_OP OPERATOR(pg_catalog.=) 'UPDATE' AND NEW.project_id OPERATOR(pg_catalog.<>) OLD.project_id THEN
  RAISE EXCEPTION USING ERRCODE = '23514', MESSAGE = 'milestone_project_immutable';
 END IF;
 IF NOT EXISTS (SELECT 1 FROM "__workspace__".items WHERE id OPERATOR(pg_catalog.=) NEW.project_id AND kind OPERATOR(pg_catalog.=) 'project') THEN
  RAISE EXCEPTION USING ERRCODE = '23514', MESSAGE = 'milestone_requires_project';
 END IF; RETURN NEW;
END;
$milestone$;
CREATE TRIGGER items_milestone_guard_insert BEFORE INSERT ON "__workspace__".items FOR EACH ROW EXECUTE FUNCTION "__workspace__".guard_milestone();
CREATE TRIGGER items_milestone_guard_update BEFORE UPDATE OF kind, project_id, milestone_id ON "__workspace__".items FOR EACH ROW EXECUTE FUNCTION "__workspace__".guard_milestone();
CREATE TRIGGER project_milestones_project_insert BEFORE INSERT ON "__workspace__".project_milestones FOR EACH ROW EXECUTE FUNCTION "__workspace__".guard_milestone();
CREATE TRIGGER project_milestones_project_update BEFORE UPDATE OF project_id ON "__workspace__".project_milestones FOR EACH ROW EXECUTE FUNCTION "__workspace__".guard_milestone();
REVOKE EXECUTE ON FUNCTION "__workspace__".guard_milestone() FROM PUBLIC CASCADE;
DO $$ DECLARE g pg_catalog.name; BEGIN
 FOR g IN SELECT DISTINCT r.rolname FROM pg_catalog.pg_proc p
  CROSS JOIN LATERAL pg_catalog.aclexplode(p.proacl) acl
  JOIN pg_catalog.pg_roles r ON r.oid OPERATOR(pg_catalog.=) acl.grantee
  WHERE p.oid OPERATOR(pg_catalog.=) '"__workspace__".guard_milestone()'::pg_catalog.regprocedure
   AND acl.grantee OPERATOR(pg_catalog.<>) p.proowner
 LOOP EXECUTE pg_catalog.format('REVOKE EXECUTE ON FUNCTION "__workspace__".guard_milestone() FROM %I CASCADE', g); END LOOP;
END $$;
UPDATE "__workspace__".meta SET value = '51' WHERE key OPERATOR(pg_catalog.=) 'sqlite_schema';
