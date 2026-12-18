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
use tokio::sync::oneshot;

use crate::{connect::Connector, migrate::valid_schema_name};

/// How long one statement of the lock session can run, in milliseconds.
const STATEMENT_TIMEOUT_MS: u32 = 3000;

/// The text that starts the hash of every key.
const KEY_DOMAIN: &[u8] = b"fleet-board workspace lock v1\0";

/// The key of the lock of `schema`: the first 8 bytes of the SHA-256
/// hash of the domain text and the name, as a big-endian number with
/// the top bit cleared. It has 63 bits and is never negative.
///
/// The lock uses the one-number form of the advisory lock functions
/// (`pg_try_advisory_lock(bigint)`). The domain text and the values of
/// that form are reserved in the database: another program that uses
/// that form there must not use them.
///
/// In `pg_locks` the row has `locktype = 'advisory'` and `objsubid =
/// 1`. `classid` has the high 32 bits of the key and `objid` has the
/// low 32 bits. To find the row of a key:
///
/// ```sql
/// SELECT * FROM pg_locks
/// WHERE locktype = 'advisory' AND objsubid = 1
///   AND (classid::bigint << 32) | objid::bigint = 5190153455420183273;
/// ```
#[doc(hidden)]
#[must_use]
pub fn lock_key(schema: &str) -> i64 {
    let mut hash = Sha256::new();
    hash.update(KEY_DOMAIN);
    hash.update(schema.as_bytes());
    let digest = hash.finalize();
    let Some(bytes) = digest.as_slice().first_chunk::<8>() else {
        return 0;
    };
    i64::from_be_bytes(*bytes) & i64::MAX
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
    /// The session thread sends on it after the session is closed.
    closed: oneshot::Receiver<()>,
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
        let key = lock_key(schema);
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
            .query_one("SELECT pg_catalog.pg_try_advisory_lock($1)", &[&key])
            .and_then(|row| row.try_get(0))
            .map_err(|_| LockError::Database)?;
        if !taken {
            return Err(LockError::Held);
        }
        let (stop, wait) = mpsc::channel();
        let (done, closed) = oneshot::channel();
        thread::Builder::new()
            .name("board-postgres-lock".into())
            .spawn(move || run_session(client, &wait, key, done))
            .map_err(|_| LockError::Database)?;
        Ok(Self { stop, closed })
    }

    /// Frees the lock and closes the session. Returns after the session
    /// is closed, or after the session thread ended with no signal (a
    /// panic). It uses no blocking thread of the runtime: a cancelled
    /// blocking task does not end the wait early.
    pub async fn release(mut self) {
        let _ = self.stop.send(());
        let _ = (&mut self.closed).await;
    }
}

impl Drop for WorkspaceLock {
    fn drop(&mut self) {
        // The thread frees the lock and ends on its own.
        let _ = self.stop.send(());
    }
}

/// Runs the session, then signals `done`. `done` stays in this frame
/// and `client` moves into [`hold_session`]: the session closes first
/// on a return and on an unwind, and `done` drops or sends after it.
fn run_session(client: Client, wait: &mpsc::Receiver<()>, key: i64, done: oneshot::Sender<()>) {
    hold_session(client, wait, key);
    let _ = done.send(());
}

/// Keeps the session open for a stop message or a closed channel,
/// frees the lock and closes the session. A failed unlock is no error:
/// closing the session frees the lock.
fn hold_session(mut client: Client, wait: &mpsc::Receiver<()>, key: i64) {
    let _ = wait.recv();
    let _ = client.execute("SELECT pg_catalog.pg_advisory_unlock($1)", &[&key]);
}
