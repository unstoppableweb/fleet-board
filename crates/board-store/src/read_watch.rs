//! A watch on the access that one hosted read depends on.

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};

use board_core::{BoardId, ItemId, Seq};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum WriteDependency {
    Grant(BoardId),
    AllGrants,
    Item(ItemId),
    AllItems,
}

const OPEN: u8 = 0;
const PENDING: u8 = 1;
const REVOKED: u8 = 2;

/// The state of the access behind one hosted read (a download or an event
/// stream). A write that ends the access marks the watch pending before its
/// commit, and settles it after the commit or the rollback: a reader that
/// checks the watch while the write is pending waits for that outcome.
/// Each committed end is counted with the event seq of its write, so a
/// reply can leave out its own commit ([`Self::is_open_for`]). Dropping the
/// last reference ends the watch.
#[derive(Debug, Default)]
pub struct ReadWatch {
    state: AtomicU8,
    /// Writes in progress that end it again; committed ends and the seq of
    /// the last; an end with no seq (a credential change), for every reply.
    again: AtomicU32,
    ends: AtomicU32,
    last_end: AtomicU64,
    unconditional: AtomicBool,
    settled: tokio::sync::Notify,
    dependencies: OnceLock<Mutex<HashMap<WriteDependency, Arc<ReadWatch>>>>,
}

impl ReadWatch {
    pub fn dependency(&self, key: WriteDependency) -> Arc<Self> {
        use WriteDependency::{AllGrants, AllItems, Grant};
        const LIMIT: usize = 64;
        let mut watches = self
            .dependencies
            .get_or_init(Mutex::default)
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(watch) = watches.get(&key) {
            return Arc::clone(watch);
        }
        let key = if watches.len() < LIMIT {
            key
        } else if matches!(key, Grant(_) | AllGrants) {
            AllGrants
        } else {
            AllItems
        };
        Arc::clone(watches.entry(key).or_default())
    }

    /// Whether the access is open with no ending write pending. No wait: a
    /// pending write counts as the end of the access.
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.is_open_for(None)
    }

    /// [`Self::is_open`] for a reply whose own commit is at `own`: an end
    /// by that commit alone leaves the access open.
    #[must_use]
    pub fn is_open_for(&self, own: Option<Seq>) -> bool {
        match self.state.load(Ordering::Acquire) {
            OPEN => true,
            REVOKED => self.again.load(Ordering::Acquire) == 0 && !self.ended_excluding(own),
            _ => false,
        }
    }

    /// Whether a committed write other than the one at `own` ended the
    /// access.
    fn ended_excluding(&self, own: Option<Seq>) -> bool {
        let ends = self.ends.load(Ordering::Acquire);
        let last = Seq(self.last_end.load(Ordering::Acquire));
        ends > 1 || self.unconditional.load(Ordering::Acquire) || (ends == 1 && own != Some(last))
    }

    /// Whether the access ended. A pending write is waited for: the answer
    /// is `true` after its commit and `false` after its rollback.
    pub async fn revoked(&self) -> bool {
        self.revoked_for(None).await
    }

    /// [`Self::revoked`] for a reply whose own commit is at `own`.
    pub async fn revoked_for(&self, own: Option<Seq>) -> bool {
        loop {
            let settled = self.settled.notified();
            tokio::pin!(settled);
            settled.as_mut().enable();
            match self.state.load(Ordering::Acquire) {
                OPEN => return false,
                REVOKED if self.again.load(Ordering::Acquire) == 0 => {
                    return self.ended_excluding(own);
                }
                _ => settled.await,
            }
        }
    }

    /// Returns once a write that ends the access commits. A rollback keeps
    /// the wait going.
    pub async fn ended(&self) {
        while !self.revoked().await {
            let settled = self.settled.notified();
            tokio::pin!(settled);
            settled.as_mut().enable();
            if self.state.load(Ordering::Acquire) == OPEN {
                settled.await;
            }
        }
    }

    /// Before the commit of a write that ends the access: marks an open
    /// watch pending, or one that ended as ending again. Returns whether it
    /// marked the watch pending.
    pub fn begin_end(&self) -> bool {
        let marked = self
            .state
            .compare_exchange(OPEN, PENDING, Ordering::AcqRel, Ordering::Acquire)
            .is_ok();
        if !marked {
            self.again.fetch_add(1, Ordering::AcqRel);
        }
        marked
    }

    /// After that write: a commit counts its ends at `seqs` (`None`: an end
    /// for every reply); then the watch settles, revoked after a commit and
    /// open after a rollback (`marked`: [`Self::begin_end`] marked it).
    /// Wakes every waiting reader.
    pub fn finish_end(&self, marked: bool, committed: bool, seqs: &[Option<Seq>]) {
        if committed {
            for seq in seqs {
                match seq {
                    Some(seq) => {
                        self.last_end.store(seq.0, Ordering::Release);
                        self.ends.fetch_add(1, Ordering::AcqRel);
                    }
                    None => self.unconditional.store(true, Ordering::Release),
                }
            }
        }
        if marked {
            let to = if committed { REVOKED } else { OPEN };
            let _ = self
                .state
                .compare_exchange(PENDING, to, Ordering::AcqRel, Ordering::Acquire);
        } else {
            self.again.fetch_sub(1, Ordering::AcqRel);
        }
        self.settled.notify_waiters();
    }
}
