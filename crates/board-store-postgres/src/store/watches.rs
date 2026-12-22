//! Hosted read visibility watches and redaction-generation tracking for
//! [`super::PgStore`], matching the SQLite store's pre-commit fence contract.

use std::collections::{HashMap, HashSet};
#[cfg(feature = "pg-tests")]
use std::sync::atomic::AtomicU8;
use std::sync::{
    Arc, Weak,
    atomic::{AtomicU64, Ordering},
};
use std::time::{SystemTime, UNIX_EPOCH};

use board_core::{AgentId, AttachmentId, BoardId, Event, EventBody, ItemId, Seq};
use board_store::{
    ItemVisibility, ReadWatch, RedactionGeneration, VisibilityScope, WriteDependency,
};
use tokio::sync::Notify;

use super::db::{Conn, col};

#[cfg(feature = "pg-tests")]
pub(super) const PROBE_FAIL_READERS: u8 = 1;
#[cfg(feature = "pg-tests")]
pub(super) const PROBE_ROLLBACK: u8 = 2;
#[cfg(feature = "pg-tests")]
pub(super) const PROBE_UNCERTAIN: u8 = 3;
#[cfg(feature = "pg-tests")]
pub(super) const PROBE_UNCERTAIN_ROLLBACK: u8 = 4;

/// Tracks comment/item/board redactions across commits so buffered readers
/// (SSE replay pages, delivery batches) reload once a redaction settles.
#[derive(Debug, Default)]
pub(super) struct RedactionState {
    pub(super) started: AtomicU64,
    pub(super) finished: AtomicU64,
    pub(super) committed: AtomicU64,
    pub(super) committed_except_item_deletes: AtomicU64,
    pub(super) settled: Notify,
    #[cfg(feature = "pg-tests")]
    pub(super) probe: AtomicU8,
}

#[cfg(feature = "pg-tests")]
impl RedactionState {
    pub(super) fn arm_probe(&self, mode: u8) {
        self.probe.store(mode, Ordering::SeqCst);
    }

    pub(super) fn take_probe(&self, expected: u8) -> bool {
        self.probe
            .compare_exchange(expected, 0, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }
}

impl RedactionState {
    pub(super) fn generation(&self) -> RedactionGeneration {
        let finished = self.finished.load(Ordering::SeqCst);
        let started = self.started.load(Ordering::SeqCst);
        let committed = self.committed.load(Ordering::SeqCst);
        let committed_except_item_deletes =
            self.committed_except_item_deletes.load(Ordering::SeqCst);
        RedactionGeneration {
            started,
            finished,
            committed,
            committed_except_item_deletes,
        }
    }

    pub(super) fn settled(&self) -> tokio::sync::futures::Notified<'_> {
        self.settled.notified()
    }
}

/// Active `watch_visibility` registrations for one `PgStore`.
#[derive(Debug, Default)]
pub(super) struct ReadWatches(Vec<(VisibilityScope, Weak<ReadWatch>)>);

impl ReadWatches {
    pub(super) fn register(&mut self, scope: VisibilityScope) -> Arc<ReadWatch> {
        self.0.retain(|(_, weak)| weak.strong_count() > 0);
        let watch = Arc::new(ReadWatch::default());
        self.0.push((scope, Arc::downgrade(&watch)));
        watch
    }

    pub(super) fn reads_item_moves(&self) -> bool {
        self.0
            .iter()
            .any(|(scope, weak)| weak.strong_count() > 0 && follows_item_moves(scope))
    }

    pub(super) fn reads_peers(&self) -> bool {
        self.0.iter().any(|(scope, weak)| {
            weak.strong_count() > 0
                && matches!(
                    scope,
                    VisibilityScope::Hosted {
                        items: ItemVisibility::PeerLeftSharedBoard,
                        ..
                    }
                )
        })
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = &(VisibilityScope, Weak<ReadWatch>)> {
        self.0.iter()
    }
}

fn follows_item_moves(scope: &VisibilityScope) -> bool {
    matches!(
        scope,
        VisibilityScope::Hosted {
            items: ItemVisibility::WriteReply,
            ..
        }
    ) || matches!(
        scope,
        VisibilityScope::Hosted {
            boards,
            items: ItemVisibility::AllItemMoves,
            ..
        } if boards.is_empty()
    )
}

/// A revocation event with the write's event seq (`None` for credential
/// changes, which end every reply's watch).
pub(super) type Revocation = (Option<Seq>, ReadRevocation);

pub(super) enum ReadRevocation {
    Agent(AgentId),
    /// The end of an agent's grant on a board, or of its role there.
    Grant(AgentId, BoardId),
    PeerBoard {
        board: BoardId,
        readers: Option<HashSet<AgentId>>,
    },
    Board(BoardId),
    /// A move of `item` off `board`, or its delete on it.
    Item {
        board: Option<BoardId>,
        item: ItemId,
    },
    /// The source board of item changes of one write, once per board.
    /// `readers` are its members in the write's transaction; `None` when
    /// unread or unknown, which every all-boards watch matches.
    ItemBoard {
        board: Option<BoardId>,
        readers: Option<HashSet<AgentId>>,
    },
    Attachment(AttachmentId),
}

impl ReadRevocation {
    pub(super) fn collect(
        events: &[Arc<Event>],
        revoked_agents: &[AgentId],
        deleted_board_grants: &[(AgentId, BoardId)],
    ) -> Vec<Revocation> {
        let seq = events.last().map(|event| event.seq);
        let mut out: Vec<Revocation> = revoked_agents
            .iter()
            .copied()
            .map(|id| (None, Self::Agent(id)))
            .chain(
                deleted_board_grants
                    .iter()
                    .map(|&(agent, board)| (seq, Self::Grant(agent, board))),
            )
            .chain(events.iter().filter_map(|event| {
                let change = match &event.body {
                    EventBody::MemberLeft {
                        board_id, agent, ..
                    }
                    | EventBody::MemberRoleChanged {
                        board_id, agent, ..
                    } => Self::Grant(agent.id, *board_id),
                    EventBody::BoardDeleted { board_id } => Self::Board(*board_id),
                    EventBody::ItemBoardChanged {
                        item,
                        departure: true,
                        from,
                        ..
                    } => Self::Item {
                        board: Some(from.board_id),
                        item: item.id,
                    },
                    EventBody::ItemDeleted { item_id, .. } => Self::Item {
                        board: event.board,
                        item: *item_id,
                    },
                    EventBody::AttachmentRemoved { attachment, .. } => {
                        Self::Attachment(attachment.id)
                    }
                    _ => return None,
                };
                Some((seq, change))
            }))
            .collect();
        Self::add_item_boards(&mut out);
        out
    }

    fn write_dependencies(&self, agent: AgentId, mut mark: impl FnMut(WriteDependency)) {
        use WriteDependency::{AllGrants, AllItems, Grant, Item};
        match self {
            Self::Grant(id, board) if *id == agent => {
                mark(AllGrants);
                mark(Grant(*board));
            }
            Self::Board(board) => mark(Grant(*board)),
            Self::Item { item, .. } => {
                mark(AllItems);
                mark(Item(*item));
            }
            _ => {}
        }
    }

    pub(super) fn peer_boards(changes: &[Revocation]) -> Vec<Revocation> {
        let mut boards: Vec<_> = changes
            .iter()
            .filter_map(|(seq, change)| match change {
                Self::Grant(_, board) => Some((*seq, *board)),
                _ => None,
            })
            .collect();
        boards.sort_unstable();
        boards.dedup();
        boards
            .into_iter()
            .map(|(seq, board)| {
                (
                    seq,
                    Self::PeerBoard {
                        board,
                        readers: None,
                    },
                )
            })
            .collect()
    }

    fn add_item_boards(changes: &mut Vec<Revocation>) {
        let mut boards: Vec<_> = changes
            .iter()
            .filter_map(|(seq, change)| match change {
                Self::Item { board, .. } => Some((*seq, *board)),
                _ => None,
            })
            .collect();
        boards.sort_unstable();
        boards.dedup();
        changes.extend(boards.into_iter().map(|(seq, board)| {
            (
                seq,
                Self::ItemBoard {
                    board,
                    readers: None,
                },
            )
        }));
    }

    pub(super) fn read_readers(
        changes: &mut [Revocation],
        c: &mut Conn<'_, '_>,
        redaction: &RedactionState,
    ) -> super::Result<()> {
        #[cfg(not(feature = "pg-tests"))]
        let _ = redaction;
        for (_, change) in changes {
            if let Self::ItemBoard {
                board: Some(board),
                readers,
            }
            | Self::PeerBoard { board, readers } = change
            {
                *readers = read_board_readers(c, *board, redaction)?;
            }
        }
        Ok(())
    }

    fn matches(&self, scope: &VisibilityScope) -> bool {
        use ItemVisibility as Items;
        use VisibilityScope as Scope;
        match (self, scope) {
            (Self::Agent(id), Scope::Hosted { agent, .. } | Scope::Attachment { agent, .. }) => {
                id == agent
            }
            (
                Self::Grant(..),
                Scope::Hosted {
                    items: Items::WriteReply,
                    ..
                },
            ) => false,
            (Self::Grant(id, board), Scope::Hosted { agent, boards, .. }) => {
                id == agent && (boards.is_empty() || boards.contains(board))
            }
            (Self::Board(id), Scope::Hosted { boards, .. }) => boards.contains(id),
            (
                Self::PeerBoard { board, readers },
                Scope::Hosted {
                    agent,
                    boards,
                    items: Items::PeerLeftSharedBoard,
                },
            ) => {
                (boards.is_empty() || boards.contains(board))
                    && readers
                        .as_ref()
                        .is_none_or(|members| members.contains(agent))
            }
            (Self::Item { item, .. }, Scope::Hosted { items, .. }) => {
                matches!(items, Items::Items(ids) if ids.contains(item))
            }
            (
                Self::ItemBoard { board, readers },
                Scope::Hosted {
                    agent,
                    boards,
                    items: Items::AllItemMoves,
                },
            ) => match (board, readers) {
                (None, _) => true,
                (Some(board), _) if !boards.is_empty() => boards.contains(board),
                (_, Some(readers)) => readers.contains(agent),
                (_, None) => true,
            },
            (Self::Grant(id, source), Scope::Attachment { agent, board, .. }) => {
                id == agent && source == board
            }
            (Self::Board(id), Scope::Attachment { board, .. }) => id == board,
            (Self::Item { item, .. }, Scope::Attachment { item: watched, .. }) => {
                watched.is_none_or(|watched| watched == *item)
            }
            (Self::Attachment(id), Scope::Attachment { attachment, .. }) => id == attachment,
            (Self::PeerBoard { .. } | Self::ItemBoard { .. }, _)
            | (Self::Attachment(_), Scope::Hosted { .. }) => false,
        }
    }
}

/// Marks every active watch matched by `revocations` or `peers` as pending
/// before `COMMIT`. Returns `(watch, marked, seqs)` to settle after `COMMIT`.
pub(super) fn begin_pending(
    watches: &ReadWatches,
    revocations: &[Revocation],
    peers: &[Revocation],
) -> Vec<(Arc<ReadWatch>, bool, Vec<Option<Seq>>)> {
    let mut item_readers: HashMap<Option<BoardId>, Option<&HashSet<AgentId>>> = HashMap::new();
    for (_, change) in revocations {
        if let ReadRevocation::ItemBoard { board, readers } = change {
            item_readers
                .entry(*board)
                .and_modify(|known| {
                    if readers.is_none() {
                        *known = None;
                    }
                })
                .or_insert(readers.as_ref());
        }
    }
    let mut pending = Vec::new();
    for (scope, weak) in watches.iter() {
        if let VisibilityScope::Hosted {
            agent,
            items: ItemVisibility::WriteReply,
            ..
        } = scope
            && let Some(parent) = weak.upgrade()
        {
            let mut children: HashMap<*const ReadWatch, (Arc<ReadWatch>, Vec<Option<Seq>>)> =
                HashMap::new();
            for (seq, change) in revocations {
                if let ReadRevocation::Item { board, .. } = change
                    && item_readers
                        .get(board)
                        .copied()
                        .flatten()
                        .is_some_and(|readers| !readers.contains(agent))
                {
                    continue;
                }
                change.write_dependencies(*agent, |key| {
                    let child = parent.dependency(key);
                    let (_, seqs) = children
                        .entry(Arc::as_ptr(&child))
                        .or_insert_with(|| (child, Vec::new()));
                    if seqs.last() != Some(seq) {
                        seqs.push(*seq);
                    }
                });
            }
            for (child, seqs) in children.into_values() {
                let marked = child.begin_end();
                pending.push((child, marked, seqs));
            }
        }
        let mut seqs: Vec<_> = revocations
            .iter()
            .chain(peers)
            .filter(|(_, change)| change.matches(scope))
            .map(|(seq, _)| *seq)
            .collect();
        seqs.sort_unstable();
        seqs.dedup();
        if let Some(watch) = weak.upgrade().filter(|_| !seqs.is_empty()) {
            let marked = watch.begin_end();
            pending.push((watch, marked, seqs));
        }
    }
    pending
}

static LAST_READER_WARN_SECS: AtomicU64 = AtomicU64::new(0);

fn warn_member_read(board: BoardId, class: &'static str) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let prev = LAST_READER_WARN_SECS.load(Ordering::Relaxed);
    if now.saturating_sub(prev) >= 60
        && LAST_READER_WARN_SECS
            .compare_exchange(prev, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    {
        log::warn!(
            "watch.read_readers fallback to conservative match board={board} reason={class}"
        );
    }
}

/// Reads board members inside a typed savepoint (`Conn::guarded_rows`) so a
/// query error rolls back to the savepoint and falls back conservatively to
/// `None` (matching every watch over all read boards). Savepoint setup,
/// commit, or rollback failures propagate as errors so an unrecovered
/// aborted transaction never reaches `COMMIT`.
fn read_board_readers(
    c: &mut Conn<'_, '_>,
    board: BoardId,
    redaction: &RedactionState,
) -> super::Result<Option<HashSet<AgentId>>> {
    #[cfg(not(feature = "pg-tests"))]
    let _ = redaction;
    #[cfg(feature = "pg-tests")]
    let rows = if redaction.take_probe(PROBE_FAIL_READERS) {
        // Real PostgreSQL statement error inside the savepoint.
        c.guarded_rows("SELECT 1 / 0", &[])?
    } else {
        c.guarded_rows(
            "SELECT agent_id FROM @.board_members WHERE board_id=$1",
            &[&board.to_string()],
        )?
    };
    #[cfg(not(feature = "pg-tests"))]
    let rows = c.guarded_rows(
        "SELECT agent_id FROM @.board_members WHERE board_id=$1",
        &[&board.to_string()],
    )?;
    if let Ok(rows) = rows {
        let parsed = rows
            .iter()
            .map(|row| col::<&str>(row, 0).ok()?.parse::<AgentId>().ok())
            .collect::<Option<HashSet<_>>>();
        if parsed.is_none() {
            warn_member_read(board, "decode");
        }
        Ok(parsed)
    } else {
        warn_member_read(board, "query");
        Ok(None)
    }
}
