//! The PostgreSQL `Store`: one writer thread and a small pool of read-only
//! connections, the same shape as the SQLite store. Every statement names
//! its table with the workspace schema, and every connection has the search
//! path `pg_catalog, pg_temp`.

mod db;
mod ops;
mod store_impl;

use std::{
    sync::{Arc, Mutex},
    thread,
};

use board_core::{Cursor, Event, StoreId};
use board_store::{StoreError, WriteCtx, Written};
use postgres::{
    Client, Config, IsolationLevel, Socket,
    tls::{MakeTlsConnect, TlsConnect},
};
use serde::{Serialize, de::DeserializeOwned};
use tokio::sync::{Semaphore, broadcast, mpsc, oneshot};

use crate::open::{RuntimeOpenError, open_runtime};
pub(crate) use db::{Conn, Mutation};

pub(crate) type Result<T> = std::result::Result<T, StoreError>;

/// The read connections of the pool.
const READERS: usize = 5;
/// The tries of one write when PostgreSQL reports a serialization failure
/// or a deadlock (SQLSTATE 40001 or 40P01).
const WRITE_ATTEMPTS: u32 = 5;
const SEARCH_PATH: &str = "SET search_path TO pg_catalog, pg_temp";
/// The `Unavailable` text of a write that can run again.
const RETRY: &str = "PostgreSQL transaction conflict; retry the request";

/// A committed write: its value as JSON and its events.
struct Outcome {
    value: serde_json::Value,
    events: Vec<Arc<Event>>,
    cursor: Cursor,
    replayed: bool,
}

type Work = Box<dyn FnOnce(&mut Client) -> Result<Outcome> + Send>;

struct Job {
    work: Work,
    reply: oneshot::Sender<Result<Outcome>>,
}

/// The PostgreSQL implementation of the backend-neutral store contract,
/// bound to one workspace schema and its `store_id`.
pub struct PgStore {
    store_id: StoreId,
    schema: Arc<str>,
    sender: Option<mpsc::Sender<Job>>,
    writer: Option<thread::JoinHandle<()>>,
    feed: broadcast::Sender<Arc<Event>>,
    inbox_feed: broadcast::Sender<Arc<board_core::InboxEvent>>,
    readers: Arc<Mutex<Vec<Client>>>,
    permits: Arc<Semaphore>,
}

impl std::fmt::Debug for PgStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PgStore")
            .field("store_id", &self.store_id)
            .finish_non_exhaustive()
    }
}

/// Connects and sets the fixed search path. The error holds no server text.
fn connect<T>(config: &Config, tls: T) -> std::result::Result<Client, RuntimeOpenError>
where
    T: MakeTlsConnect<Socket> + 'static + Send,
    T::TlsConnect: Send,
    T::Stream: Send,
    <T::TlsConnect as TlsConnect<Socket>>::Future: Send,
{
    let mut client = config
        .connect(tls)
        .map_err(|_| RuntimeOpenError::Database)?;
    client
        .batch_execute(SEARCH_PATH)
        .map_err(|_| RuntimeOpenError::Database)?;
    Ok(client)
}

impl PgStore {
    /// Validates the workspace `schema` with [`open_runtime`], then opens the
    /// writer and reader connections as the runtime role.
    ///
    /// This call blocks: run it off Tokio worker threads. The runtime role
    /// needs read access to the workspace tables, and write access to the
    /// tables the store changes. With `expected`, a workspace with another
    /// `store_id` is refused.
    ///
    /// # Errors
    ///
    /// Returns the redacted [`RuntimeOpenError`] of the validation, or
    /// [`RuntimeOpenError::Database`] when a connection fails.
    pub fn open<T>(
        config: &Config,
        tls: T,
        schema: &str,
        expected: Option<StoreId>,
    ) -> std::result::Result<Self, RuntimeOpenError>
    where
        T: MakeTlsConnect<Socket> + Clone + 'static + Send,
        T::TlsConnect: Send,
        T::Stream: Send,
        <T::TlsConnect as TlsConnect<Socket>>::Future: Send,
    {
        let mut writer = connect(config, tls.clone())?;
        let store_id = open_runtime(&mut writer, schema, expected)?;
        let mut readers = Vec::with_capacity(READERS);
        for _ in 1..READERS {
            readers.push(connect(config, tls.clone())?);
        }
        readers.push(connect(config, tls)?);
        let (feed, _) = broadcast::channel(board_store::EVENT_FEED_CAPACITY);
        let (inbox_feed, _) = broadcast::channel(board_store::EVENT_FEED_CAPACITY);
        let (sender, mut receiver) = mpsc::channel::<Job>(1024);
        let publisher = feed.clone();
        let writer = thread::Builder::new()
            .name("board-postgres-writer".into())
            .spawn(move || {
                while let Some(job) = receiver.blocking_recv() {
                    let result = (job.work)(&mut writer);
                    if let Ok(outcome) = &result {
                        for event in &outcome.events {
                            let _ = publisher.send(Arc::clone(event));
                        }
                    }
                    let _ = job.reply.send(result);
                }
            })
            .map_err(|_| RuntimeOpenError::Database)?;
        Ok(Self {
            store_id,
            schema: schema.into(),
            sender: Some(sender),
            writer: Some(writer),
            feed,
            inbox_feed,
            readers: Arc::new(Mutex::new(readers)),
            permits: Arc::new(Semaphore::new(READERS)),
        })
    }

    /// Runs `f` in one read-only `REPEATABLE READ` transaction on a pooled
    /// connection, so a value and its cursor come from one snapshot.
    async fn read<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Conn<'_, '_>, StoreId) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let permit = Arc::clone(&self.permits)
            .acquire_owned()
            .await
            .map_err(|e| StoreError::Unavailable(e.to_string()))?;
        let readers = Arc::clone(&self.readers);
        let schema = Arc::clone(&self.schema);
        let store_id = self.store_id;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let mut client = readers
                .lock()
                .map_err(|e| StoreError::Internal(e.to_string()))?
                .pop()
                .ok_or_else(|| StoreError::Internal("read pool exhausted despite permit".into()))?;
            let result = read_once(&mut client, &schema, store_id, f);
            // A broken connection leaves the pool; the permit still limits
            // the reads. shortcut: no reconnect, add one before boardd uses it.
            if !client.is_closed() {
                readers
                    .lock()
                    .map_err(|e| StoreError::Internal(e.to_string()))?
                    .push(client);
            }
            result
        })
        .await
        .map_err(|e| StoreError::Internal(e.to_string()))?
    }

    /// Runs one write transaction on the writer thread: credential check,
    /// idempotent replay, the mutation, its events and the stored result,
    /// then commit. A serialization failure or deadlock runs the write again,
    /// at most [`WRITE_ATTEMPTS`] times, with a fresh copy of `input`.
    async fn write<I, T>(
        &self,
        ctx: &WriteCtx,
        input: I,
        f: impl Fn(&mut Mutation<'_, '_>, I) -> Result<T> + Send + 'static,
    ) -> Result<Written<T>>
    where
        I: Clone + Send + 'static,
        T: Serialize + DeserializeOwned + Send + 'static,
    {
        let ctx = ctx.clone();
        let schema = Arc::clone(&self.schema);
        let store_id = self.store_id;
        let work: Work = Box::new(move |client| {
            let mut attempt = 1;
            loop {
                match db::write_once(client, &schema, store_id, &ctx, |m| f(m, input.clone())) {
                    Err(StoreError::Unavailable(text))
                        if text == RETRY && attempt < WRITE_ATTEMPTS =>
                    {
                        attempt += 1;
                    }
                    result => return result,
                }
            }
        });
        let (reply, receive) = oneshot::channel();
        self.sender
            .as_ref()
            .ok_or_else(|| StoreError::Unavailable("writer closed".into()))?
            .send(Job { work, reply })
            .await
            .map_err(|e| StoreError::Unavailable(e.to_string()))?;
        let outcome = receive
            .await
            .map_err(|e| StoreError::Unavailable(e.to_string()))??;
        Ok(Written {
            value: serde_json::from_value(outcome.value).map_err(db::json_error)?,
            events: outcome.events,
            cursor: outcome.cursor,
            inbox_cursor: None,
            replayed: outcome.replayed,
        })
    }
}

fn read_once<T>(
    client: &mut Client,
    schema: &str,
    store_id: StoreId,
    f: impl FnOnce(&mut Conn<'_, '_>, StoreId) -> Result<T>,
) -> Result<T> {
    let mut tx = client
        .build_transaction()
        .isolation_level(IsolationLevel::RepeatableRead)
        .read_only(true)
        .start()
        .map_err(db::error)?;
    let value = f(&mut Conn::new(&mut tx, schema), store_id)?;
    tx.commit().map_err(db::error)?;
    Ok(value)
}

impl Drop for PgStore {
    fn drop(&mut self) {
        self.sender.take();
        let writer = self.writer.take();
        let readers = self
            .readers
            .lock()
            .map(|mut readers| std::mem::take(&mut *readers))
            .unwrap_or_default();
        // A sync client blocks when it closes, so the joins and closes run
        // on a helper thread, never on a Tokio worker.
        let _ = thread::Builder::new()
            .name("board-postgres-shutdown".into())
            .spawn(move || {
                drop(readers);
                if let Some(writer) = writer {
                    let _ = writer.join();
                }
            });
    }
}
