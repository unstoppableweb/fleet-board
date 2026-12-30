use crate::migrate::valid_schema_name;

/// An invalid name in a request for runtime grants.
#[derive(Debug, thiserror::Error)]
pub enum GrantsError {
    /// The workspace schema name is invalid.
    #[error("the workspace schema name is not valid")]
    SchemaName,
    /// The runtime role name is invalid.
    #[error("the runtime role name is not valid")]
    RuntimeRole,
}

/// Returns the table grants for a migrated workspace.
///
/// # Errors
///
/// The schema and role must be lowercase identifiers. PostgreSQL treats
/// `public` as all roles, even in double quotes.
pub fn runtime_grants_sql(schema: &str, role: &str) -> Result<String, GrantsError> {
    if !valid_schema_name(schema) {
        return Err(GrantsError::SchemaName);
    }
    if !valid_schema_name(role) || role == "public" {
        return Err(GrantsError::RuntimeRole);
    }
    Ok(format!(
        r#"GRANT SELECT, INSERT, UPDATE, DELETE ON
    "{schema}".attachments, "{schema}".blob_erasures, "{schema}".item_relations,
    "{schema}".item_subscribers, "{schema}".items, "{schema}".project_milestones TO "{role}";
GRANT SELECT, INSERT, UPDATE ON
    "{schema}".agent_board_order,
    "{schema}".blob_states, "{schema}".comments, "{schema}".item_waits,
    "{schema}".mention_events, "{schema}".mention_sources, "{schema}".wiki_pages,
    "{schema}".wiki_vault_usage TO "{role}";
GRANT SELECT, INSERT, DELETE ON
    "{schema}".favorites,
    "{schema}".comment_reaction_notices, "{schema}".comment_reactions,
    "{schema}".comment_revisions, "{schema}".comment_thread_participants,
    "{schema}".item_description_revisions, "{schema}".item_fields, "{schema}".item_labels,
    "{schema}".item_links, "{schema}".item_pull_requests, "{schema}".mentions,
    "{schema}".task_deps, "{schema}".wiki_revisions TO "{role}";
GRANT SELECT, INSERT ON
    "{schema}".blob_erasure_sources, "{schema}".event_scope_boards,
    "{schema}".item_aliases, "{schema}".item_key_aliases TO "{role}";
GRANT SELECT ON "{schema}".agents, "{schema}".board_aliases, "{schema}".board_members,
    "{schema}".board_watches, "{schema}".boards, "{schema}".deliveries,
    "{schema}".delivery_channels, "{schema}".events, "{schema}".hook_cursors,
    "{schema}".idempotency, "{schema}".inbox_events, "{schema}".inbox_overflow_items,
    "{schema}".inbox_overflow_topics, "{schema}".instruction_revisions, "{schema}".labels,
    "{schema}".messages, "{schema}".meta, "{schema}".settings, "{schema}".statuses TO "{role}";
GRANT INSERT ON "{schema}".events, "{schema}".inbox_events,
    "{schema}".instruction_revisions TO "{role}";
GRANT UPDATE (data, redacted) ON "{schema}".events TO "{role}";
GRANT UPDATE (result) ON "{schema}".idempotency TO "{role}";
GRANT UPDATE (data) ON "{schema}".inbox_events TO "{role}";
GRANT UPDATE (state, created_at, next_at, batch_key, batch_data, attempt,
    started_at, finished_at, failing_ms, interval_at, waits, lane)
    ON "{schema}".deliveries TO "{role}";
GRANT INSERT, UPDATE ON "{schema}".agents, "{schema}".boards, "{schema}".settings,
    "{schema}".messages, "{schema}".hook_cursors, "{schema}".inbox_overflow_topics,
    "{schema}".inbox_overflow_items TO "{role}";
GRANT DELETE ON "{schema}".boards, "{schema}".messages, "{schema}".inbox_events,
    "{schema}".inbox_overflow_topics,
    "{schema}".inbox_overflow_items,
    "{schema}".instruction_revisions TO "{role}";
GRANT INSERT, DELETE ON "{schema}".board_aliases, "{schema}".idempotency TO "{role}";
GRANT INSERT, UPDATE, DELETE ON "{schema}".board_members, "{schema}".statuses,
    "{schema}".board_watches, "{schema}".labels TO "{role}";
GRANT INSERT, UPDATE, DELETE ON "{schema}".delivery_channels TO "{role}";
GRANT INSERT, DELETE ON "{schema}".deliveries TO "{role}";
"#
    ))
}
