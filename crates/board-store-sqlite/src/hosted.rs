use crate::{Result, db, queries};
use board_core::{
    AgentId, Attachment, BoardId, BoardRef, CommentId, ConflictReason, DELETED_COMMENT_TEXT,
    ItemCard, ItemId, ItemRef, RelatedItem,
};
use board_store::{
    ErasureSource, StoreError, StoredResult, WriteCtx,
    write_scope::{Scope, Target},
};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;

pub(crate) struct HostedGate<'a> {
    conn: &'a Connection,
    member: AgentId,
}

#[derive(Default, Deserialize, Serialize)]
pub(crate) struct Proof {
    boards: Vec<(BoardId, bool)>,
    named: Vec<BoardId>,
    items: Vec<ItemId>,
}

#[derive(Deserialize, Serialize)]
struct Ledger {
    hosted_scope: Proof,
    payload: Value,
}

/// Whether a stored result is a hosted ledger (its payload and its proof).
pub(crate) fn is_ledger(result: &Value) -> bool {
    result.get("hosted_scope").is_some() && result.get("payload").is_some()
}

pub(crate) fn payload(result: &mut Value) -> &mut Value {
    if is_ledger(result) {
        return &mut result["payload"];
    }
    result
}

fn item_missing() -> StoreError {
    StoreError::NotFound { what: "item" }
}

fn invalid_reply() -> StoreError {
    StoreError::Internal("unrecognized hosted result".into())
}

impl<'a> HostedGate<'a> {
    pub(crate) fn new(conn: &'a Connection, member: AgentId) -> Self {
        Self { conn, member }
    }

    pub(crate) fn board(&self, board: BoardId) -> Result<()> {
        db::require_board_member(self.conn, board, self.member)
    }

    pub(crate) fn item(&self, item: &ItemRef) -> Result<ItemId> {
        let item = queries::item_for_member(self.conn, item, self.member)
            .map_err(|error| queries::hosted_target_error(error, "item"))?;
        let board = self.item_board(item)?;
        self.board(board)
            .map_err(|error| queries::hosted_target_error(error, "item"))?;
        Ok(item)
    }

    pub(crate) fn item_board(&self, item: ItemId) -> Result<BoardId> {
        let board: String = self
            .conn
            .query_row(
                "SELECT board_id FROM items WHERE id=?",
                [item.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(db::error)?
            .ok_or_else(item_missing)?;
        board.parse().map_err(db::invalid)
    }

    fn related_visible(&self, item: &RelatedItem) -> Result<bool> {
        Ok(db::is_board_member(self.conn, item.board_id, self.member)? && self.visible(item.id)?)
    }

    fn visible(&self, item: ItemId) -> Result<bool> {
        match self.item(&ItemRef::Id(item)) {
            Ok(_) => Ok(true),
            Err(StoreError::NotFound { .. }) => Ok(false),
            Err(error) => Err(error),
        }
    }

    pub(crate) fn authorize(&self, scope: &Scope) -> Result<Proof> {
        let mut proof = Proof::default();
        match &scope.target {
            Target::Global => {}
            Target::Board(board) => self.bind_board(board, false, &mut proof)?,
            Target::AdminBoard(board) => self.bind_board(board, true, &mut proof)?,
            Target::Item(item, comment) => self.bind_item(item, *comment, &mut proof)?,
            Target::Relation(item, other) => {
                self.bind_item(item, None, &mut proof)?;
                self.bind_item(other, None, &mut proof)?;
            }
            Target::Move(item, board) => {
                self.bind_item(item, None, &mut proof)?;
                self.bind_board(board, false, &mut proof)?;
            }
            Target::Comment(comment, secondary) => {
                self.bind_item(
                    &ItemRef::Id(self.parent("comments", comment.to_string())?),
                    *secondary,
                    &mut proof,
                )?;
            }
            Target::Attachment(attachment) => {
                self.bind_item(
                    &ItemRef::Id(self.parent("attachments", attachment.to_string())?),
                    None,
                    &mut proof,
                )?;
            }
        }
        self.bind_references(scope, None, &mut proof)?;
        Ok(proof)
    }

    fn bind_references(
        &self,
        scope: &Scope,
        deleted_project_saved: Option<&Proof>,
        proof: &mut Proof,
    ) -> Result<()> {
        let refs = scope.references();
        for (reference, board) in refs.boards {
            if queries::hosted_board(self.conn, &reference, self.member)? != board {
                return Err(StoreError::NotFound { what: "board" });
            }
            proof.boards.push((board, false));
        }
        for (reference, item) in refs.items {
            match self.item(&reference) {
                Ok(found) if found == item => self.bind_item(&reference, None, proof)?,
                Ok(_) => return Err(item_missing()),
                Err(StoreError::NotFound { .. })
                    if deleted_project_saved.is_some_and(|saved| {
                        matches!(item, ItemId::Project(_)) && saved.items.contains(&item)
                    }) && !self.exists("items", &item.to_string())? =>
                {
                    if let ItemRef::Number(board, _) | ItemRef::Key(board, _) = &reference {
                        self.bind_board(board, false, proof)
                            .map_err(|error| queries::hosted_target_error(error, "item"))?;
                    }
                }
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    fn authorize_milestone_replay(&self, scope: &Scope, saved: &Proof) -> Result<Proof> {
        let Target::Relation(task, project) = &scope.target else {
            return self.authorize(scope);
        };
        let mut proof = Proof::default();
        self.bind_item(task, None, &mut proof)?;
        match self.bind_item(project, None, &mut proof) {
            Ok(()) => {}
            Err(StoreError::NotFound { .. }) => {
                let deleted = match project {
                    ItemRef::Id(id @ ItemId::Project(_)) => {
                        saved.items.contains(id) && !self.exists("items", &id.to_string())?
                    }
                    ItemRef::Number(board, _) | ItemRef::Key(board, _) => {
                        self.bind_board(board, false, &mut proof)
                            .map_err(|error| queries::hosted_target_error(error, "item"))?;
                        let proj = saved
                            .items
                            .iter()
                            .find(|id| matches!(id, ItemId::Project(_)));
                        match proj {
                            Some(id) => !self.exists("items", &id.to_string())?,
                            None => false,
                        }
                    }
                    ItemRef::Id(ItemId::Task(_)) => false,
                };
                if !deleted {
                    return Err(item_missing());
                }
            }
            Err(error) => return Err(error),
        }
        self.bind_references(scope, Some(saved), &mut proof)?;
        Ok(proof)
    }

    fn bind_board(&self, board: &BoardRef, admin: bool, proof: &mut Proof) -> Result<()> {
        let board = queries::hosted_board(self.conn, board, self.member)?;
        if admin {
            db::require_board_admin(self.conn, board, self.member)?;
        }
        proof.boards.push((board, admin));
        proof.named.push(board);
        Ok(())
    }

    fn bind_item(
        &self,
        item: &ItemRef,
        comment: Option<CommentId>,
        proof: &mut Proof,
    ) -> Result<()> {
        let id = self.item(item)?;
        if let Some(comment) = comment
            && self.parent("comments", comment.to_string())? != id
        {
            return Err(item_missing());
        }
        if let ItemRef::Number(board, _) | ItemRef::Key(board, _) = item {
            self.bind_board(board, false, proof)?;
        }
        proof.boards.push((self.item_board(id)?, false));
        if !proof.items.contains(&id) {
            proof.items.push(id);
        }
        Ok(())
    }

    fn parent(&self, table: &str, id: String) -> Result<ItemId> {
        let item: String = self
            .conn
            .query_row(
                &format!("SELECT item_id FROM {table} WHERE id=?"),
                [id],
                |row| row.get(0),
            )
            .optional()
            .map_err(db::error)?
            .ok_or_else(item_missing)?;
        item.parse().map_err(db::invalid)
    }

    pub(crate) fn remember(
        mut proof: Proof,
        admin_boards: Vec<BoardId>,
        value: Value,
    ) -> Result<Value> {
        for board in admin_boards {
            proof.boards.push((board, true));
        }
        serde_json::to_value(Ledger {
            hosted_scope: proof,
            payload: value,
        })
        .map_err(db::json_error)
    }

    pub(crate) fn replay(&self, ctx: &WriteCtx, scope: &Scope) -> Result<Option<StoredResult>> {
        let Some(identity) = &ctx.idempotency else {
            return Ok(None);
        };
        let row = self.conn.query_row(
            "SELECT method,fingerprint,result,cursor,inbox_cursor,created_at FROM idempotency WHERE agent=? AND key=? AND created_at>=?",
            params![self.member.to_string(), identity.key.as_str(), ctx.now.0.saturating_sub(board_core::limits::IDEMPOTENCY_KEY_RETENTION_MS)],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?, row.get::<_, String>(3)?, row.get::<_, Option<String>>(4)?, row.get::<_, i64>(5)?)),
        ).optional().map_err(db::error)?;
        let Some((method, fingerprint, raw, cursor, inbox_cursor, created_at)) = row else {
            return Ok(None);
        };
        let matched = method == scope.method && fingerprint == identity.fingerprint.to_string();
        // A matched retry of a write that removes its own target (a deleted
        // comment, item, attachment or board, a released alias) checks the
        // saved proof and does not resolve the target again.
        let removed_target = matches!(
            method.as_str(),
            "delete_comment"
                | "delete_item"
                | "delete_attachment"
                | "delete_board"
                | "delete_project_milestone"
                | "release_board_alias"
        );
        let deleted_project_ok = matched && method == "set_task_milestone";
        let (saved, current) = if deleted_project_ok {
            let saved: Ledger = serde_json::from_str(&raw).map_err(|_| item_missing())?;
            let current = self.authorize_milestone_replay(scope, &saved.hosted_scope)?;
            (saved, Some(current))
        } else {
            let current = if !matched || !removed_target {
                Some(self.authorize(scope)?)
            } else {
                None
            };
            let saved: Ledger = serde_json::from_str(&raw).map_err(|_| item_missing())?;
            (saved, current)
        };
        let created_item_id = keyed_create_id(&method, &saved.payload);
        if matched
            && let Some(current) = current
            && (!current.items.iter().all(|item| {
                saved.hosted_scope.items.contains(item) || created_item_id == Some(*item)
            }) || !current
                .named
                .iter()
                .all(|board| saved.hosted_scope.named.contains(board)))
        {
            return Err(item_missing());
        }
        // The saved proof decides. For a matched delete whose stored result
        // holds no removable text, a saved board or item that a delete
        // removed is removed, not refused; one that exists is checked.
        let data_free = matched && data_free_result(&method, &saved.payload);
        let mut passed_over = false;
        for (board, admin) in &saved.hosted_scope.boards {
            if data_free && !self.exists("boards", &board.to_string())? {
                passed_over = true;
                continue;
            }
            self.board(*board)
                .map_err(|error| queries::hosted_target_error(error, "item"))?;
            if *admin {
                db::require_board_admin(self.conn, *board, self.member)?;
            }
        }
        for item in &saved.hosted_scope.items {
            if data_free && !self.exists("items", &item.to_string())? {
                passed_over = true;
                continue;
            }
            if deleted_project_ok
                && matches!(item, ItemId::Project(_))
                && !self.exists("items", &item.to_string())?
            {
                continue;
            }
            self.item(&ItemRef::Id(*item))?;
        }
        if !matched {
            self.finish(&method, Ok(saved.payload))?;
            return self
                .finish(
                    scope.method,
                    Err(StoreError::Conflict(ConflictReason::IdempotencyKeyReused)),
                )
                .map(|_| None);
        }
        let erasure = if method == "delete_item" {
            Some(ErasureSource::Item(
                *saved.hosted_scope.items.first().ok_or_else(invalid_reply)?,
            ))
        } else {
            None
        };
        let value = db::check_replayed_result(&method, saved.payload)?;
        // A reply whose saved board or item a delete removed is the stored
        // data-free reply: the saved proof is its check, and the reply is
        // not resolved again against the live rows.
        let value = if passed_over {
            value
        } else {
            self.finish(&method, Ok(value))?
        };
        Ok(Some(StoredResult {
            erasure,
            value,
            cursor: cursor.parse().map_err(db::invalid)?,
            created_at: board_core::Timestamp(created_at),
            inbox_cursor: inbox_cursor
                .map(|value| value.parse().map_err(db::invalid))
                .transpose()?,
        }))
    }

    /// Whether a row with `id` exists in `table` (`boards` or `items`).
    fn exists(&self, table: &str, id: &str) -> Result<bool> {
        let sql = format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE id=?1)");
        self.conn
            .query_row(&sql, params![id], |row| row.get(0))
            .map_err(db::error)
    }

    pub(crate) fn finish(&self, method: &str, result: Result<Value>) -> Result<Value> {
        let value = match result {
            Ok(value) => value,
            Err(error) => return Err(self.error(error)?),
        };
        match method {
            "create_item" => project(value, |reply: &mut board_store::ItemCreated| {
                self.card(&mut reply.item)
            }),
            "update_item" => project(value, |reply: &mut board_store::ItemUpdated| {
                self.card(&mut reply.item)
            }),
            "move_item" | "claim_item" | "release_item" => {
                project(value, |reply: &mut board_store::ItemTransition| {
                    self.transition(reply)
                })
            }
            "claim_next_task" | "claim_next_owned_task" => {
                project(value, |reply: &mut Option<board_store::ItemTransition>| {
                    if let Some(reply) = reply {
                        self.transition(reply)?;
                    }
                    Ok(())
                })
            }
            "set_waiting" => project(value, |reply: &mut board_store::WaitSet| {
                self.card(&mut reply.item)
            }),
            "set_owner"
            | "clear_waiting"
            | "reactivate_wait"
            | "add_subscribers"
            | "remove_subscribers"
            | "set_subscription_level"
            | "set_task_milestone"
            | "heartbeat_item" => project(value, |card: &mut ItemCard| self.card(card)),
            "answer_wait" => project(value, |reply: &mut board_store::WaitAnswered| {
                self.comment(&mut reply.comment)?;
                self.card(&mut reply.item)
            }),
            "move_item_board" => project(value, |reply: &mut board_core::ItemBoardMoved| {
                self.board(reply.from.board_id)
                    .map_err(|error| queries::hosted_target_error(error, "item"))?;
                for endpoint in [&mut reply.cleared.project, &mut reply.cleared.parent] {
                    if let Some(item) = endpoint
                        && !self.visible(item.id)?
                    {
                        *endpoint = None;
                    }
                }
                self.card(&mut reply.item)
            }),
            "mark_duplicate" => project(value, |reply: &mut board_store::MarkDuplicateResult| {
                self.card(&mut reply.item)?;
                self.card(&mut reply.canonical)?;
                keep(&mut reply.repointed, |item| self.related_visible(item))?;
                keep(&mut reply.not_repointed, |entry| {
                    self.related_visible(&entry.item)
                })
            }),
            "attachment.add" | "delete_attachment" => {
                project(value, |reply: &mut board_core::Attachment| {
                    self.board(reply.board_id)
                        .map_err(|error| queries::hosted_target_error(error, "item"))?;
                    self.item(&ItemRef::Id(reply.item_id)).map(drop)
                })
            }
            "add_comment" => project(value, |reply: &mut board_store::CommentAdded| {
                self.comment(&mut reply.comment)
            }),
            "resolve_thread" | "reopen_thread" => {
                project(value, |reply: &mut board_store::ThreadChanged| {
                    self.comment(&mut reply.root)
                })
            }
            "edit_comment" => project(value, |reply: &mut board_store::CommentEdited| {
                self.comment(&mut reply.comment)
            }),
            "delete_comment" => project(value, |reply: &mut board_store::CommentDeleted| {
                self.comment(&mut reply.comment)?;
                keep(&mut reply.removed_attachments, |attachment| {
                    db::is_board_member(self.conn, attachment.board_id, self.member)
                })
            }),
            "relate_items" => project(value, |reply: &mut board_core::RelationRecord| {
                self.relation(reply)
            }),
            "unrelate_items" => project(value, |reply: &mut Option<board_core::RelationRecord>| {
                reply.as_ref().map_or(Ok(()), |reply| self.relation(reply))
            }),
            "update_board" | "release_board_alias" => {
                project(value, |reply: &mut board_store::BoardWithStatuses| {
                    self.board(reply.board.id)
                })
            }
            "add_member" | "set_member_role" => checked::<board_core::BoardMember>(value),
            "create_status" | "update_status" => {
                project(value, |reply: &mut board_core::Status| {
                    self.board(reply.board_id)
                })
            }
            "reorder_statuses" => project(value, |reply: &mut Vec<board_core::Status>| {
                reply
                    .iter()
                    .try_for_each(|status| self.board(status.board_id))
            }),
            "create_label" | "update_label" => project(value, |reply: &mut board_core::Label| {
                self.board(reply.board_id)
            }),
            "create_project_milestone" | "rename_project_milestone" => {
                project(value, |r: &mut board_core::ProjectMilestone| {
                    self.item(&ItemRef::Id(r.project_id.into())).map(drop)
                })
            }
            "reorder_project_milestones" => {
                project(value, |r: &mut Vec<board_core::ProjectMilestone>| {
                    r.iter()
                        .try_for_each(|m| self.item(&ItemRef::Id(m.project_id.into())).map(drop))
                })
            }
            "delete_project_milestone" => checked::<board_core::MilestoneId>(value),
            "watch_board" => project(value, |reply: &mut board_core::BoardWatch| {
                self.board(reply.board_id)
            }),
            "react" | "unreact" => checked::<Vec<board_core::ReactionSummary>>(value),
            "delete_item" | "delete_board" | "delete_status" | "purge_comment_revisions" => {
                checked::<u64>(value)
            }
            "remove_member"
            | "unwatch_board"
            | "delete_label"
            | "purge_description_revisions"
            | "favorite"
            | "unfavorite" => checked::<()>(value),
            "set_board_order" => checked::<i64>(value),
            "update_agent" | "repoint_fleet_channel" | "rotate_agent_token" | "disable_agent" => {
                checked::<board_core::Agent>(value)
            }
            "send_message" => checked::<board_store::MessageSent>(value),
            "read_messages" => checked::<Vec<board_core::Message>>(value),
            "mark_read" => checked::<Vec<board_core::MessageId>>(value),
            "set_settings" => checked::<board_core::Settings>(value),
            "wiki.create" | "wiki.update" | "wiki.append" => {
                checked::<board_store::WikiPageHead>(value)
            }
            "ack_inbox_hook" => checked::<board_core::Seq>(value),
            _ => Err(invalid_reply()),
        }
    }

    fn relation(&self, reply: &board_core::RelationRecord) -> Result<()> {
        self.item(&ItemRef::Id(reply.a))?;
        self.item(&ItemRef::Id(reply.b)).map(drop)
    }

    pub(crate) fn comment(&self, comment: &mut board_core::Comment) -> Result<()> {
        self.item(&ItemRef::Id(comment.item_id))?;
        keep(&mut comment.attachments, |attachment| {
            db::is_board_member(self.conn, attachment.board_id, self.member)
        })
    }

    fn transition(&self, reply: &mut board_store::ItemTransition) -> Result<()> {
        self.card(&mut reply.item)?;
        if let Some(cleared) = &mut reply.cleared_relation {
            if self.related_visible(&cleared.canonical)? {
                keep(&mut cleared.repointed, |edge| {
                    Ok(self.related_visible(&edge.dependent)? && self.related_visible(&edge.to)?)
                })?;
            } else {
                reply.cleared_relation = None;
            }
        }
        Ok(())
    }

    pub(crate) fn card(&self, card: &mut ItemCard) -> Result<()> {
        self.board(card.board_id)
            .map_err(|error| queries::hosted_target_error(error, "item"))?;
        self.item(&ItemRef::Id(card.id))?;
        let live = queries::item_detail(self.conn, card.id, Some(self.member))?.card;
        let saved_project = card.project_id;
        let project_visible = match saved_project {
            Some(project) => self.visible(project.into())?,
            None => false,
        };
        card.project_id = if project_visible { saved_project } else { None };
        card.milestone = match (saved_project, card.milestone.take()) {
            (Some(project), Some(mut saved)) if project_visible => {
                let name: Option<String> = self
                    .conn
                    .query_row(
                        "SELECT name FROM project_milestones WHERE id=?1 AND project_id=?2",
                        [saved.id.to_string(), project.to_string()],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(db::error)?;
                if let Some(name) = name {
                    saved.name = board_core::MilestoneName::parse(&name).map_err(db::invalid)?;
                }
                Some(saved)
            }
            (Some(project), Some(saved)) if !self.exists("items", &project.to_string())? => {
                Some(saved)
            }
            _ => None,
        };
        card.duplicate_of = live.duplicate_of;
        card.dep_count = live.dep_count;
        card.open_deps = live.open_deps;
        card.parent_id = match card.parent_id {
            Some(parent) if !self.visible(parent.into())? => None,
            parent => parent,
        };
        Ok(())
    }

    fn error(&self, error: StoreError) -> Result<StoreError> {
        if let StoreError::Conflict(ConflictReason::SlugReserved { board }) = &error
            && !db::is_board_member(self.conn, *board, self.member)?
        {
            return Ok(StoreError::Conflict(ConflictReason::SlugTaken));
        }
        if let StoreError::Conflict(ConflictReason::StorageFull { limit, .. }) = error {
            return Ok(StoreError::Conflict(ConflictReason::StorageFull {
                used: None,
                limit,
            }));
        }
        let item = match &error {
            StoreError::Conflict(ConflictReason::KeyExists { item }) => Some(*item),
            StoreError::Conflict(ConflictReason::DuplicateChain { canonical }) => Some(*canonical),
            StoreError::Conflict(ConflictReason::DependencyCycle { dependency }) => {
                Some((*dependency).into())
            }
            StoreError::Conflict(
                ConflictReason::VersionMismatch { .. }
                | ConflictReason::InstructionsVersionMismatch { .. }
                | ConflictReason::BoardAppearanceMismatch
                | ConflictReason::BoardOrderChanged
                | ConflictReason::StatusMismatch { .. }
                | ConflictReason::AlreadyOwned { .. }
                | ConflictReason::OwnerMismatch { .. }
                | ConflictReason::BoardMismatch { .. }
                | ConflictReason::ItemDone
                | ConflictReason::NotAMember { .. }
                | ConflictReason::InboxFull { .. }
                | ConflictReason::WaitCleared
                | ConflictReason::WaitExists { .. }
                | ConflictReason::AmbiguousWait { .. }
                | ConflictReason::TooManyWaits { .. }
                | ConflictReason::IdempotencyKeyReused
                | ConflictReason::DuplicateStatus
                | ConflictReason::TooManyRelations { .. }
                | ConflictReason::MarkDuplicateRequired { .. }
                | ConflictReason::NotEmpty { .. }
                | ConflictReason::QuotaExceeded { .. }
                | ConflictReason::StorageFull { .. }
                | ConflictReason::TooManyAttachments { .. }
                | ConflictReason::LastStatus
                | ConflictReason::HasChildren { .. }
                | ConflictReason::NoStatusInCategory { .. }
                | ConflictReason::HasTasks { .. }
                | ConflictReason::MilestoneInUse { .. }
                | ConflictReason::MilestoneLimit { .. }
                | ConflictReason::MilestoneOrderChanged
                | ConflictReason::TaskProjectChanged
                | ConflictReason::SlugTaken
                | ConflictReason::SlugReserved { .. }
                | ConflictReason::TooManyAliases { .. }
                | ConflictReason::NameTaken
                | ConflictReason::OwnerOnly { .. }
                | ConflictReason::LastAdmin { .. }
                | ConflictReason::CommentDeleted
                | ConflictReason::RevisionMismatch { .. }
                | ConflictReason::WikiRevisionMismatch { .. }
                | ConflictReason::WikiVaultNotEmpty { .. }
                | ConflictReason::WaitContextOtherItem
                | ConflictReason::Unknown,
            )
            | StoreError::Forbidden(
                board_store::ForbiddenReason::MembershipGrantRequired
                | board_store::ForbiddenReason::AdminRequired { .. }
                | board_store::ForbiddenReason::AttachmentRemoval { .. }
                | board_store::ForbiddenReason::WaitTargetOnly
                | board_store::ForbiddenReason::WaitClearRequiresForce { .. }
                | board_store::ForbiddenReason::MoveBoardSource { .. }
                | board_store::ForbiddenReason::AuthorRequired
                | board_store::ForbiddenReason::StructuredAnswer
                | board_store::ForbiddenReason::CommentDeleteRequired { .. }
                | board_store::ForbiddenReason::UrgentSenderRequired
                | board_store::ForbiddenReason::ProposedOwnerNotMember { .. }
                | board_store::ForbiddenReason::Unknown,
            )
            | StoreError::Unauthorized
            | StoreError::NotFound { .. }
            | StoreError::LocalAdminRequired
            | StoreError::Invalid(_)
            | StoreError::TokenInText { .. }
            | StoreError::SnapshotRequired
            | StoreError::Unavailable(_)
            | StoreError::WriteOutcomeUnknown
            | StoreError::SchemaMismatch(_)
            | StoreError::Unsupported(_)
            | StoreError::QueryBudget(_)
            | StoreError::QueryBusy(_)
            | StoreError::Internal(_) => None,
        };
        if let Some(item) = item
            && !self.visible(item)?
        {
            return Ok(item_missing());
        }
        let board = match &error {
            StoreError::Conflict(
                ConflictReason::LastAdmin { board }
                | ConflictReason::NotAMember { board }
                | ConflictReason::BoardMismatch { board, .. }
                | ConflictReason::WikiVaultNotEmpty { board, .. },
            )
            | StoreError::Forbidden(
                board_store::ForbiddenReason::AdminRequired { board }
                | board_store::ForbiddenReason::AttachmentRemoval { board }
                | board_store::ForbiddenReason::CommentDeleteRequired { board }
                | board_store::ForbiddenReason::ProposedOwnerNotMember { board },
            ) => Some(*board),
            StoreError::Conflict(
                ConflictReason::VersionMismatch { .. }
                | ConflictReason::InstructionsVersionMismatch { .. }
                | ConflictReason::BoardAppearanceMismatch
                | ConflictReason::BoardOrderChanged
                | ConflictReason::StatusMismatch { .. }
                | ConflictReason::AlreadyOwned { .. }
                | ConflictReason::OwnerMismatch { .. }
                | ConflictReason::ItemDone
                | ConflictReason::InboxFull { .. }
                | ConflictReason::WaitCleared
                | ConflictReason::WaitExists { .. }
                | ConflictReason::AmbiguousWait { .. }
                | ConflictReason::TooManyWaits { .. }
                | ConflictReason::IdempotencyKeyReused
                | ConflictReason::KeyExists { .. }
                | ConflictReason::DependencyCycle { .. }
                | ConflictReason::DuplicateChain { .. }
                | ConflictReason::DuplicateStatus
                | ConflictReason::TooManyRelations { .. }
                | ConflictReason::MarkDuplicateRequired { .. }
                | ConflictReason::NotEmpty { .. }
                | ConflictReason::QuotaExceeded { .. }
                | ConflictReason::StorageFull { .. }
                | ConflictReason::TooManyAttachments { .. }
                | ConflictReason::LastStatus
                | ConflictReason::HasChildren { .. }
                | ConflictReason::NoStatusInCategory { .. }
                | ConflictReason::HasTasks { .. }
                | ConflictReason::MilestoneInUse { .. }
                | ConflictReason::MilestoneLimit { .. }
                | ConflictReason::MilestoneOrderChanged
                | ConflictReason::TaskProjectChanged
                | ConflictReason::SlugTaken
                | ConflictReason::SlugReserved { .. }
                | ConflictReason::TooManyAliases { .. }
                | ConflictReason::NameTaken
                | ConflictReason::OwnerOnly { .. }
                | ConflictReason::CommentDeleted
                | ConflictReason::RevisionMismatch { .. }
                | ConflictReason::WikiRevisionMismatch { .. }
                | ConflictReason::WaitContextOtherItem
                | ConflictReason::Unknown,
            )
            | StoreError::Forbidden(
                board_store::ForbiddenReason::MembershipGrantRequired
                | board_store::ForbiddenReason::WaitTargetOnly
                | board_store::ForbiddenReason::WaitClearRequiresForce { .. }
                | board_store::ForbiddenReason::MoveBoardSource { .. }
                | board_store::ForbiddenReason::AuthorRequired
                | board_store::ForbiddenReason::StructuredAnswer
                | board_store::ForbiddenReason::UrgentSenderRequired
                | board_store::ForbiddenReason::Unknown,
            )
            | StoreError::Unauthorized
            | StoreError::NotFound { .. }
            | StoreError::LocalAdminRequired
            | StoreError::Invalid(_)
            | StoreError::TokenInText { .. }
            | StoreError::SnapshotRequired
            | StoreError::Unavailable(_)
            | StoreError::WriteOutcomeUnknown
            | StoreError::SchemaMismatch(_)
            | StoreError::Unsupported(_)
            | StoreError::QueryBudget(_)
            | StoreError::QueryBusy(_)
            | StoreError::Internal(_) => None,
        };
        if let Some(board) = board
            && !db::is_board_member(self.conn, board, self.member)?
        {
            return Ok(item_missing());
        }
        Ok(error)
    }
}

fn keyed_create_id(method: &str, payload: &Value) -> Option<ItemId> {
    if method != "create_item" {
        return None;
    }
    let result = board_store::ItemCreated::deserialize(payload).ok()?;
    result.created.then_some(result.item.id)
}

fn keep<T>(items: &mut Vec<T>, visible: impl Fn(&T) -> Result<bool>) -> Result<()> {
    for item in std::mem::take(items) {
        if visible(&item)? {
            items.push(item);
        }
    }
    Ok(())
}

fn project<T: Serialize + DeserializeOwned>(
    value: Value,
    filter: impl FnOnce(&mut T) -> Result<()>,
) -> Result<Value> {
    let mut reply = serde_json::from_value(value).map_err(|_| invalid_reply())?;
    filter(&mut reply)?;
    serde_json::to_value(reply).map_err(db::json_error)
}

fn checked<T: Serialize + DeserializeOwned>(value: Value) -> Result<Value> {
    project::<T>(value, |_| Ok(()))
}

/// Whether a delete's stored result holds no removable text: a count, a
/// comment tombstone with only placeholder attachments, or an attachment
/// with the placeholder metadata.
fn data_free_result(method: &str, payload: &Value) -> bool {
    match method {
        "delete_item" | "delete_board" | "delete_project_milestone" => true,
        "delete_comment" => serde_json::from_value::<board_store::CommentDeleted>(payload.clone())
            .is_ok_and(|reply| {
                let comment = &reply.comment;
                comment.is_deleted()
                    && comment.body.as_str() == DELETED_COMMENT_TEXT
                    && comment.mentions.is_empty()
                    && comment.structured.is_none()
                    && comment.attachments.is_empty()
                    && reply.removed_attachments.iter().all(is_placeholder)
            }),
        "delete_attachment" => serde_json::from_value::<Attachment>(payload.clone())
            .is_ok_and(|attachment| is_placeholder(&attachment)),
        _ => false,
    }
}

/// Whether an attachment holds only the placeholder file metadata.
fn is_placeholder(attachment: &Attachment) -> bool {
    let mut placeholder = attachment.clone();
    placeholder.redact_file_metadata();
    placeholder == *attachment
}
