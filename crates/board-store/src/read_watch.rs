//! A watch on the access that one hosted read depends on.

use std::sync::atomic::{AtomicU8, Ordering};

const OPEN: u8 = 0;
const PENDING: u8 = 1;
const REVOKED: u8 = 2;

/// The state of the access behind one hosted read (a download or an event
/// stream). A write that ends the access marks the watch pending before its
/// commit, and settles it after the commit or the rollback: a reader that
/// checks the watch while the write is pending waits for that outcome.
/// Dropping the last reference ends the watch.
#[derive(Debug, Default)]
pub struct ReadWatch {
    state: AtomicU8,
    settled: tokio::sync::Notify,
}

impl ReadWatch {
    /// Whether the access is open with no ending write pending. No wait: a
    /// pending write counts as the end of the access.
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.state.load(Ordering::Acquire) == OPEN
    }

    /// Whether the access ended. A pending write is waited for: the answer
    /// is `true` after its commit and `false` after its rollback.
    pub async fn revoked(&self) -> bool {
        loop {
            let settled = self.settled.notified();
            tokio::pin!(settled);
            settled.as_mut().enable();
            match self.state.load(Ordering::Acquire) {
                OPEN => return false,
                REVOKED => return true,
                _ => settled.await,
            }
        }
    }

    /// Returns once the access ended: after the commit of a write that ends
    /// it. A write that rolls back does not end the wait.
    pub async fn ended(&self) {
        loop {
            let settled = self.settled.notified();
            tokio::pin!(settled);
            settled.as_mut().enable();
            if self.state.load(Ordering::Acquire) == REVOKED {
                return;
            }
            settled.await;
        }
    }

    /// Marks an open watch pending, before the commit of a write that ends
    /// its access. Returns whether this call marked it.
    pub fn mark_pending(&self) -> bool {
        self.state
            .compare_exchange(OPEN, PENDING, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// Settles a pending watch after the write: revoked when the write
    /// committed, open when it rolled back. Wakes every waiting reader.
    pub fn settle(&self, committed: bool) {
        let to = if committed { REVOKED } else { OPEN };
        let _ = self
            .state
            .compare_exchange(PENDING, to, Ordering::AcqRel, Ordering::Acquire);
        self.settled.notify_waiters();
    }
}
