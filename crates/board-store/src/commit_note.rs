//! The redaction generation at a request's own commits (ARCHITECTURE §5,
//! "First-run mutation replies"). A transport runs a dispatch in a
//! [`scope`]; each write that commits in that scope calls [`record`] with
//! the generation `started` read right after its commit. Before the reply
//! leaves, the transport compares [`CommitNote::expected`] with
//! `started`: a difference means that a delete or purge committed after the
//! request's own commit.
//!
//! shortcut: a task-local scope, so a write in a task that the request
//! spawns records nothing (the transport then falls back to a generation
//! noted before the dispatch, which withholds more replies, never fewer);
//! move the note to a field of `WriteCtx` when such a write must count.

use std::{cell::Cell, future::Future};

use board_core::Seq;

tokio::task_local! {
    static NOTE: Cell<CommitNote>;
}

/// The redaction generation after the commits of one scope.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CommitNote {
    expected: Option<u64>,
    gap: bool,
    seq: Option<Seq>,
    row: Option<crate::LedgerRow>,
}

impl CommitNote {
    /// `started` right after the scope's last commit, with the scope's own
    /// raises. `None` when nothing committed in the scope, or when another
    /// redacting commit came between two commits of the scope.
    #[must_use]
    pub const fn expected(self) -> Option<u64> {
        if self.gap { None } else { self.expected }
    }

    /// The ledger row that the scope's answer came from, if one did. A
    /// transport passes it to a read again of the same answer.
    #[must_use]
    pub const fn row(self) -> Option<crate::LedgerRow> {
        self.row
    }

    /// The event seq of the scope's last commit, which a read watch of the
    /// request leaves out ([`crate::ReadWatch::is_open_for`]); `None` with
    /// a gap.
    #[must_use]
    pub const fn seq(self) -> Option<Seq> {
        if self.gap { None } else { self.seq }
    }

    /// The note after one more commit at `generation`; `raised` tells
    /// whether that commit raised the generation itself.
    #[must_use]
    pub fn recorded(self, generation: u64, raised: bool) -> Self {
        match self.expected {
            Some(expected) if expected.checked_add(u64::from(raised)) != Some(generation) => {
                Self { gap: true, ..self }
            }
            _ => Self {
                expected: Some(generation),
                ..self
            },
        }
    }
}

/// Runs `future` in a new, empty commit note scope. Returns its output and
/// the note of the writes that committed in it.
pub async fn scope<F: Future>(future: F) -> (F::Output, CommitNote) {
    NOTE.scope(Cell::new(CommitNote::default()), async {
        let output = future.await;
        (output, NOTE.with(Cell::get))
    })
    .await
}

/// For backends: records a commit at `generation` in the caller's scope
/// (`raised`: the commit raised the generation). Outside a scope it does
/// nothing.
pub fn record(generation: u64, raised: bool) {
    record_at(generation, raised, None);
}

/// Records the ledger row that the answer of the caller's scope comes
/// from. Outside a scope it does nothing.
pub fn record_row(row: crate::LedgerRow) {
    let _ = NOTE.try_with(|note| {
        note.set(CommitNote {
            row: Some(row),
            ..note.get()
        });
    });
}

/// [`record`] with `seq`, the event seq of the commit's last event.
pub fn record_at(generation: u64, raised: bool, seq: Option<Seq>) {
    let _ = NOTE.try_with(|note| {
        note.set(CommitNote {
            seq,
            ..note.get().recorded(generation, raised)
        });
    });
}
