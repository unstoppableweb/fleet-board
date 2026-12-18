//! The workspace lock: one boardd for each workspace schema.
//!
//! The lock is a session-level PostgreSQL advisory lock on a key
//! that comes from the schema name. A dedicated session has it. The
//! lock is per database and not per role: `boardd migrate` meets a
//! running daemon. The server frees the lock when the session ends,
//! also after a crash.
//!
//! The lock does not fence the store's writer. A holder whose
//! session ends keeps writing to its end. Nothing here detects the
//! end of the session yet.

use std::{fmt, sync::mpsc, thread};

use postgres::Client;
use sha2::{Digest, Sha256};

use crate::{connect::Connector, migrate::valid_schema_name};

/// How long one statement of the lock session can run, in milliseconds.
const STATEMENT_TIMEOUT_MS: u32 = 3000;

/// The first key of every lock: the bytes `fbd1`.
const KEY_TAG: i32 = i32::from_be_bytes(*b"fbd1");

/// The two keys of the lock of `schema`. The first is fixed. The
/// second is 31 bits of a SHA-256 hash of the name. Both keys are
/// positive: the `pg_locks` row shows the same numbers.
#[doc(hidden)]
#[must_use]
pub fn lock_key(schema: &str) -> (i32, i32) {
    let mut hash = Sha256::new();
    hash.update(b"fleet-board workspace lock v1\0");
    hash.update(schema.as_bytes());
    let digest = hash.finalize();
    let [a, b, c, d, ..] = digest.as_slice() else {
        return (KEY_TAG, 0);
    };
    (KEY_TAG, i32::from_be_bytes([*a, *b, *c, *d]) & 0x7fff_ffff)
}

/// Why the lock was not taken. The text is fixed: it has no part of the
/// URL and no driver text, and the error has no `source`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockError {
    /// The schema name is not a plain lowercase identifier.
    InvalidSchemaName,
    /// Another session has the lock.
    Held,
    /// The connection, the server or the lock query failed. A
    /// server that is read-only is also this error.
    Database,
}

impl fmt::Display for LockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidSchemaName => "the workspace schema name is not valid",
            Self::Held => "the workspace lock is held",
            Self::Database => "database error",
        })
    }
}

impl std::error::Error for LockError {}

/// A taken workspace lock. Dropping it ends the session, which frees the
/// lock, with no wait: an error path can drop it. A clean stop calls
/// [`WorkspaceLock::release`], which also waits for the end.
pub struct WorkspaceLock {
    stop: mpsc::Sender<()>,
    thread: Option<thread::JoinHandle<()>>,
}

impl fmt::Debug for WorkspaceLock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("WorkspaceLock")
    }
}

impl WorkspaceLock {
    /// Takes the lock of `schema` on a new session of `config`. Blocks.
    pub(crate) fn take(
        config: &postgres::Config,
        connector: Connector,
        schema: &str,
    ) -> Result<Self, LockError> {
        if !valid_schema_name(schema) {
            return Err(LockError::InvalidSchemaName);
        }
        let mut config = config.clone();
        crate::connect::with_keepalives(&mut config);
        let mut client = config.connect(connector).map_err(|_| LockError::Database)?;
        let (first, second) = lock_key(schema);
        // The key is two numbers: it goes in the text, not
        // in a bind value.
        client
            .batch_execute(&format!("SET statement_timeout = {STATEMENT_TIMEOUT_MS}"))
            .map_err(|_| LockError::Database)?;
        // A lock on a standby does not exclude a boardd on the primary.
        let read_only: String = client
            .query_one("SHOW transaction_read_only", &[])
            .and_then(|row| row.try_get(0))
            .map_err(|_| LockError::Database)?;
        if read_only != "off" {
            return Err(LockError::Database);
        }
        let taken: bool = client
            .query_one(
                &format!("SELECT pg_catalog.pg_try_advisory_lock({first}, {second})"),
                &[],
            )
            .and_then(|row| row.try_get(0))
            .map_err(|_| LockError::Database)?;
        if !taken {
            return Err(LockError::Held);
        }
        let (stop, wait) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("board-postgres-lock".into())
            .spawn(move || hold(client, &wait, (first, second)))
            .map_err(|_| LockError::Database)?;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }

    /// Frees the lock and closes the session. Returns when the session
    /// thread has ended, without blocking a Tokio worker.
    pub async fn release(mut self) {
        let _ = self.stop.send(());
        if let Some(thread) = self.thread.take() {
            let _ = tokio::task::spawn_blocking(move || thread.join()).await;
        }
    }
}

impl Drop for WorkspaceLock {
    fn drop(&mut self) {
        // The thread frees the lock and ends on its own.
        let _ = self.stop.send(());
    }
}

/// Keeps the session open for a stop message or a closed channel,
/// then frees the lock. A failed unlock is no error: closing the
/// session frees it.
fn hold(mut client: Client, wait: &mpsc::Receiver<()>, (first, second): (i32, i32)) {
    let _ = wait.recv();
    let _ = client.batch_execute(&format!(
        "SELECT pg_catalog.pg_advisory_unlock({first}, {second})"
    ));
}
