//! The fleet-board kernel: request dispatch, validation, the event hub, the run directory and lifecycle (ARCHITECTURE §1, §4, §5).

pub mod attachments;
pub mod board;
pub mod hub;
pub mod run;
pub mod signal;
pub mod startup_handoff;
mod wiki;

pub use attachments::{
    AttachmentLimits, AttachmentService, AttachmentUploaded, CollectionStats, UploadRequest,
};
pub use board::{
    Authenticated, Board, CredentialLock, DaemonMeta, map_store_error, store_error_class,
};
pub use hub::{EventHub, HubItem};
pub use wiki::{WikiWriteMeta, WikiWriteTarget};

mod inbox_hub;
pub use inbox_hub::InboxHubItem;

mod message_rate;
mod presence;
pub use presence::PresenceStreamGuard;

mod inbox_dispatch;
pub use inbox_dispatch::delivery_probe_outcome_unknown;

/// Durable inbox notification transports and worker configuration.
pub mod delivery;

// The hooks can turn off credential checks: a build without debug
// assertions (a release build) refuses them, also when a feature list
// enables them by mistake.
#[cfg(all(feature = "test-support", not(debug_assertions)))]
compile_error!(
    "board-daemon's `test-support` feature is for tests only: it needs debug assertions, not a release build"
);

/// Test hooks for the workspace's tests (the #174 gate rows E2, E3 and S3).
/// Built only with the `test-support` feature, which only dev-dependencies
/// enable, so a release `boardd` has none of them. Not API.
#[cfg(feature = "test-support")]
#[doc(hidden)]
pub mod test_support {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    use board_store::StoreError;

    use crate::{Authenticated, Board};

    /// One-shot faults of one [`Board`].
    #[derive(Debug, Default)]
    pub struct Hooks {
        pub(crate) fail_revocation_read: AtomicBool,
        pub(crate) panic_after_commit: AtomicBool,
        refuse_credential_change: Mutex<Option<StoreError>>,
        skip_precommit_revocation: AtomicBool,
        fail_events_after: Mutex<Option<StoreError>>,
        fail_credential_check: Mutex<Option<StoreError>>,
        hold_change: Mutex<Option<ChangeHold>>,
        hold_commit: Mutex<Option<ChangeHold>>,
        hold_erase_start: Mutex<Option<ChangeHold>>,
        sweep_clock_ms: std::sync::atomic::AtomicI64,
        pub(crate) scope_inbox_reads: std::sync::atomic::AtomicUsize,
        pub(crate) fail_inbox_scoping: AtomicBool,
        fail_ledger_read: AtomicBool,
    }

    /// The pending signal and the release of [`hold_next_credential_change`].
    type ChangeHold = (
        tokio::sync::oneshot::Sender<()>,
        tokio::sync::oneshot::Receiver<()>,
    );

    impl Hooks {
        /// Takes the one-shot "the next post-commit ledger read fails" flag.
        pub(crate) fn take_fail_ledger_read(&self) -> bool {
            self.fail_ledger_read.swap(false, Ordering::SeqCst)
        }

        /// Takes the one-shot "the next revocation read fails" flag.
        pub(crate) fn take_fail_revocation_read(&self) -> bool {
            self.fail_revocation_read.swap(false, Ordering::SeqCst)
        }

        /// Takes the one-shot "panic after the next commit" flag.
        pub(crate) fn take_panic_after_commit(&self) -> bool {
            self.panic_after_commit.swap(false, Ordering::SeqCst)
        }

        /// Takes the error of the one-shot "refuse the next credential
        /// change" hook, if one is set.
        pub(crate) fn take_refuse_credential_change(&self) -> Option<StoreError> {
            self.refuse_credential_change
                .lock()
                .ok()
                .and_then(|mut slot| slot.take())
        }

        /// Takes the one-shot "no pre-commit revocation flags" flag.
        pub(crate) fn take_skip_precommit_revocation(&self) -> bool {
            self.skip_precommit_revocation.swap(false, Ordering::SeqCst)
        }

        /// Takes the error of the next `events_after` read, if one is set.
        pub(crate) fn take_events_after_error(&self) -> Option<StoreError> {
            self.fail_events_after
                .lock()
                .ok()
                .and_then(|mut slot| slot.take())
        }

        /// Takes the hold of the next credential change, if one is set.
        pub(crate) fn take_change_hold(&self) -> Option<ChangeHold> {
            self.hold_change
                .lock()
                .ok()
                .and_then(|mut slot| slot.take())
        }

        /// The offset of the expiry sweep's clock, in milliseconds.
        pub(crate) fn sweep_clock_ms(&self) -> i64 {
            self.sweep_clock_ms.load(Ordering::SeqCst)
        }

        /// Takes the post-commit hold of the next credential change.
        pub(crate) fn take_commit_hold(&self) -> Option<ChangeHold> {
            self.hold_commit
                .lock()
                .ok()
                .and_then(|mut slot| slot.take())
        }

        /// Takes the start hold of the next spawned request-triggered erase.
        pub(crate) fn take_erase_start_hold(&self) -> Option<ChangeHold> {
            self.hold_erase_start
                .lock()
                .ok()
                .and_then(|mut slot| slot.take())
        }

        /// Takes the error of the next credential check's store read.
        pub(crate) fn take_credential_check_error(&self) -> Option<StoreError> {
            self.fail_credential_check
                .lock()
                .ok()
                .and_then(|mut slot| slot.take())
        }
    }

    pub fn refusal_reads(auth: &Authenticated) -> usize {
        auth.credential.refusal_reads.load(Ordering::SeqCst)
    }

    /// How many store reads have scoped hosted inbox messages on `board`.
    pub fn scope_inbox_reads(board: &Board) -> usize {
        board.hooks().scope_inbox_reads.load(Ordering::SeqCst)
    }

    /// The next hosted inbox scoping read fails.
    pub fn fail_next_inbox_scoping(board: &Board) {
        board
            .hooks()
            .fail_inbox_scoping
            .store(true, Ordering::SeqCst);
    }

    /// The next read of a request's own ledger row after its commit fails.
    pub fn fail_next_ledger_read(board: &Board) {
        board.hooks().fail_ledger_read.store(true, Ordering::SeqCst);
    }

    /// The next post-commit revocation read (`revoke_stale`) fails.
    pub fn fail_next_revocation_read(board: &Board) {
        board
            .hooks()
            .fail_revocation_read
            .store(true, Ordering::SeqCst);
    }

    /// The next credential change panics after its store commit, before its
    /// revocation signal.
    pub fn panic_after_next_credential_commit(board: &Board) {
        board
            .hooks()
            .panic_after_commit
            .store(true, Ordering::SeqCst);
    }

    /// The store refuses the next credential change before any commit (as
    /// a failed precondition does): nothing changes.
    pub fn refuse_next_credential_change(board: &Board) {
        refuse_next_credential_change_with(
            board,
            StoreError::Invalid("test hook: the store refused the credential change".to_owned()),
        );
    }

    /// The store refuses the next credential change with `error`, and
    /// commits nothing.
    pub fn refuse_next_credential_change_with(board: &Board, error: StoreError) {
        if let Ok(mut slot) = board.hooks().refuse_credential_change.lock() {
            *slot = Some(error);
        }
    }

    /// The next credential change stops after it sets its revocation flags
    /// and before its store call (or the refusal of
    /// [`refuse_next_credential_change`]) until the returned sender sends or
    /// drops. Until then the change is pending and holds the credential lock.
    /// The returned receiver fires when the change is pending.
    pub fn hold_next_credential_change(
        board: &Board,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (pending, reached) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel();
        if let Ok(mut slot) = board.hooks().hold_change.lock() {
            *slot = Some((pending, released));
        }
        (reached, release)
    }

    /// The next spawned request-triggered erase pauses prior to its first
    /// blob-lock poll until the returned sender sends or drops.
    pub fn hold_next_erase_start(
        board: &Board,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (pending, reached) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel();
        if let Ok(mut slot) = board.hooks().hold_erase_start.lock() {
            *slot = Some((pending, released));
        }
        (reached, release)
    }

    /// The next credential change stops after its store commit, before its
    /// post-commit reads and its revocation signal, until the returned
    /// sender sends or drops. The returned receiver fires at the stop.
    pub fn hold_next_credential_commit(
        board: &Board,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (committed, reached) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel();
        if let Ok(mut slot) = board.hooks().hold_commit.lock() {
            *slot = Some((committed, released));
        }
        (reached, release)
    }

    /// The expiry sweep reads its clock `offset` ahead of the real time;
    /// the send checks keep the real time. So a test can show a clock that
    /// steps back after a sweep, with no change of the system clock.
    pub fn set_sweep_clock_offset(board: &Board, offset: std::time::Duration) {
        board.hooks().sweep_clock_ms.store(
            i64::try_from(offset.as_millis()).unwrap_or(i64::MAX),
            Ordering::SeqCst,
        );
    }

    /// The next credential change sets no revocation flag before its commit
    /// and none at an unknown outcome, so a test can check the egress gate's
    /// own unknown-count check behind it.
    pub fn skip_precommit_revocation(board: &Board) {
        board
            .hooks()
            .skip_precommit_revocation
            .store(true, Ordering::SeqCst);
    }

    /// The next `events_after` store read fails with `error`.
    pub fn fail_next_events_after(board: &Board, error: StoreError) {
        if let Ok(mut slot) = board.hooks().fail_events_after.lock() {
            *slot = Some(error);
        }
    }

    /// The store read of the next credential check (`Board::still_valid`)
    /// fails with `error`.
    pub fn fail_next_credential_check(board: &Board, error: StoreError) {
        if let Ok(mut slot) = board.hooks().fail_credential_check.lock() {
            *slot = Some(error);
        }
    }
}
