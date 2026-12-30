//! Checks the privileges in a new PostgreSQL workspace after the grant script runs.

use std::collections::BTreeSet;

use board_store_postgres::{migrate, runtime_grants_sql};
use postgres::NoTls;

use crate::{
    fixture::Workspace,
    harness::{TestResult, safe},
};

// Each line gives the exact runtime grants on one object.
const EXPECTED: &str = "\
schema USAGE
default-sequence SELECT USAGE
sequence:deliveries_seq_seq SELECT USAGE
sequence:messages_seq_seq SELECT USAGE
table:agent_board_order SELECT INSERT UPDATE
table:agents SELECT INSERT UPDATE
table:attachments SELECT INSERT UPDATE DELETE
table:blob_erasure_sources SELECT INSERT
table:blob_erasures SELECT INSERT UPDATE DELETE
table:blob_states SELECT INSERT UPDATE
table:board_aliases SELECT INSERT DELETE
table:board_members SELECT INSERT UPDATE DELETE
table:board_watches SELECT INSERT UPDATE DELETE
table:boards SELECT INSERT UPDATE DELETE
table:comment_reaction_notices SELECT INSERT DELETE
table:comment_reactions SELECT INSERT DELETE
table:comment_revisions SELECT INSERT DELETE
table:comment_thread_participants SELECT INSERT DELETE
table:comments SELECT INSERT UPDATE
table:deliveries SELECT INSERT DELETE
table:delivery_channels SELECT INSERT UPDATE DELETE
table:event_scope_boards SELECT INSERT
table:events SELECT INSERT
table:favorites SELECT INSERT DELETE
table:hook_cursors SELECT INSERT UPDATE
table:idempotency SELECT INSERT DELETE
table:inbox_events SELECT INSERT DELETE
table:inbox_overflow_items SELECT INSERT UPDATE DELETE
table:inbox_overflow_topics SELECT INSERT UPDATE DELETE
table:instruction_revisions SELECT INSERT DELETE
table:item_aliases SELECT INSERT
table:item_description_revisions SELECT INSERT DELETE
table:item_fields SELECT INSERT DELETE
table:item_key_aliases SELECT INSERT
table:item_labels SELECT INSERT DELETE
table:item_links SELECT INSERT DELETE
table:item_pull_requests SELECT INSERT DELETE
table:item_relations SELECT INSERT UPDATE DELETE
table:item_subscribers SELECT INSERT UPDATE DELETE
table:item_waits SELECT INSERT UPDATE
table:items SELECT INSERT UPDATE DELETE
table:labels SELECT INSERT UPDATE DELETE
table:mention_events SELECT INSERT UPDATE
table:mention_sources SELECT INSERT UPDATE
table:mentions SELECT INSERT DELETE
table:messages SELECT INSERT UPDATE DELETE
table:meta SELECT
table:project_milestones SELECT INSERT UPDATE DELETE
table:settings SELECT INSERT UPDATE
table:statuses SELECT INSERT UPDATE DELETE
table:task_deps SELECT INSERT DELETE
table:wiki_pages SELECT INSERT UPDATE
table:wiki_revisions SELECT INSERT DELETE
table:wiki_vault_usage SELECT INSERT UPDATE
column:deliveries.attempt UPDATE
column:deliveries.batch_data UPDATE
column:deliveries.batch_key UPDATE
column:deliveries.created_at UPDATE
column:deliveries.failing_ms UPDATE
column:deliveries.finished_at UPDATE
column:deliveries.interval_at UPDATE
column:deliveries.lane UPDATE
column:deliveries.next_at UPDATE
column:deliveries.started_at UPDATE
column:deliveries.state UPDATE
column:deliveries.waits UPDATE
column:events.data UPDATE
column:events.redacted UPDATE
column:idempotency.result UPDATE
column:inbox_events.data UPDATE";

// Read ACLs to keep direct column grants separate from table grants. Include
// grants to PUBLIC and other roles, plus the owner's default ACLs.
// Report direct role memberships too.
const PRIVILEGES: &str = "
    WITH workspace AS (
        SELECT oid, nspowner, nspacl FROM pg_namespace WHERE nspname = $1
    ), runtime AS (
        SELECT oid FROM pg_roles WHERE rolname = $2
    ), relations AS (
        SELECT c.oid, c.relname, c.relkind, c.relacl
        FROM pg_class c JOIN workspace w ON c.relnamespace = w.oid
        WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f', 'S')
    ), objects (name, acl) AS (
        SELECT 'schema', nspacl FROM workspace
        UNION ALL
        SELECT CASE WHEN relkind = 'S' THEN 'sequence:' ELSE 'table:' END || relname, relacl
        FROM relations
        UNION ALL
        SELECT 'column:' || r.relname || '.' || a.attname, a.attacl
        FROM relations r JOIN pg_attribute a ON a.attrelid = r.oid
        WHERE NOT a.attisdropped
        UNION ALL
        SELECT 'routine:' || p.proname || '(' || pg_get_function_identity_arguments(p.oid) || ')',
               coalesce(p.proacl, acldefault('f', p.proowner))
        FROM pg_proc p JOIN workspace w ON p.pronamespace = w.oid
        UNION ALL
        SELECT CASE WHEN d.defaclnamespace = 0 THEN 'global-' ELSE '' END ||
               CASE d.defaclobjtype WHEN 'S' THEN 'default-sequence'
                   ELSE 'default-object:' || d.defaclobjtype::text END, d.defaclacl
        FROM pg_default_acl d JOIN workspace w ON d.defaclrole = w.nspowner
        WHERE d.defaclnamespace IN (0, w.oid)
    )
    SELECT CASE
               WHEN a.grantee = 0 THEN 'PUBLIC/'
               WHEN a.grantee = (SELECT oid FROM runtime) THEN ''
               ELSE pg_get_userbyid(a.grantee) || '/'
           END || o.name || ' ' ||
           a.privilege_type || CASE WHEN a.is_grantable THEN '*' ELSE '' END
    FROM objects o CROSS JOIN LATERAL aclexplode(o.acl) a
    WHERE a.grantee <> (SELECT nspowner FROM workspace)
    UNION ALL
    SELECT 'membership:' || r.rolname || ' MEMBER'
    FROM pg_auth_members m JOIN pg_roles r ON r.oid = m.roleid
    WHERE m.member = (SELECT oid FROM runtime)";

#[test]
fn runtime_privileges_match_the_expected_list() -> TestResult {
    let workspace = Workspace::new()?;
    let schema = &workspace.schema;
    let runtime = workspace.runtime_config();
    let role = runtime.get_user().ok_or("missing workspace runtime role")?;
    migrate(&workspace.migrator_config(), NoTls, schema)?;
    workspace
        .migrator()?
        .batch_execute(&runtime_grants_sql(schema, role)?)
        .map_err(safe("apply the printed runtime grants"))?;

    let actual: BTreeSet<String> = workspace
        .admin()?
        .query(PRIVILEGES, &[schema, &role])
        .map_err(safe("read workspace privileges"))?
        .iter()
        .map(|row| row.try_get(0).map_err(safe("read a workspace privilege")))
        .collect::<Result<_, _>>()?;
    let expected: BTreeSet<_> = EXPECTED
        .lines()
        .flat_map(|line| {
            let (object, privileges) = line.split_once(' ').expect("object and privileges");
            privileges
                .split_whitespace()
                .map(move |name| format!("{object} {name}"))
        })
        .collect();
    let added: Vec<_> = actual.difference(&expected).collect();
    let missing: Vec<_> = expected.difference(&actual).collect();
    assert!(
        added.is_empty() && missing.is_empty(),
        "extra privileges {added:?}, missing privileges {missing:?}"
    );
    Ok(())
}
