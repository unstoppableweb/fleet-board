//! A blocking PostgreSQL session on `tokio-postgres`, the shape of the
//! `postgres` crate's client, with a connect that ends at its deadline:
//! the dropped connect closes its socket, in the startup and the
//! authentication too.

use std::{
    future::poll_fn,
    net::{IpAddr, ToSocketAddrs},
    sync::{Condvar, Mutex, mpsc},
    task::Poll,
    thread,
    time::{Duration, Instant},
};

use postgres::{
    Config, IsolationLevel, Row, Socket,
    config::{Host, LoadBalanceHosts},
    tls::{MakeTlsConnect, TlsConnect},
    types::ToSql,
};
use rand::seq::SliceRandom;
use tokio::{runtime::Runtime, task::JoinHandle};
use tokio_postgres::{Client, Error, Transaction, error::SqlState};

use crate::open::Sql;

/// The same settings as `tokio-postgres` configurations, one for each host
/// in order, so each host can have its own time (`PgClient::connect`).
/// `None` when the lists break the driver's rules: hosts and host
/// addresses, when both are given, and more than one port pair up.
pub(crate) fn async_configs(config: &Config) -> Option<Vec<tokio_postgres::Config>> {
    let (hosts, addrs, ports) = (
        config.get_hosts(),
        config.get_hostaddrs(),
        config.get_ports(),
    );
    let count = hosts.len().max(addrs.len());
    let paired = |len: usize| len == count || len == 0;
    if count == 0
        || !paired(hosts.len())
        || !paired(addrs.len())
        || (!paired(ports.len()) && ports.len() > 1)
    {
        return None;
    }
    let mut to = tokio_postgres::Config::new();
    if let Some(v) = config.get_user() {
        to.user(v);
    }
    if let Some(v) = config.get_password() {
        to.password(v);
    }
    if let Some(v) = config.get_dbname() {
        to.dbname(v);
    }
    if let Some(v) = config.get_options() {
        to.options(v);
    }
    if let Some(v) = config.get_application_name() {
        to.application_name(v);
    }
    if let Some(v) = config.get_connect_timeout() {
        to.connect_timeout(*v);
    }
    if let Some(v) = config.get_tcp_user_timeout() {
        to.tcp_user_timeout(*v);
    }
    if let Some(v) = config.get_keepalives_interval() {
        to.keepalives_interval(v);
    }
    if let Some(v) = config.get_keepalives_retries() {
        to.keepalives_retries(v);
    }
    to.ssl_mode(config.get_ssl_mode())
        .ssl_negotiation(config.get_ssl_negotiation())
        .keepalives(config.get_keepalives())
        .keepalives_idle(config.get_keepalives_idle())
        .target_session_attrs(config.get_target_session_attrs())
        .channel_binding(config.get_channel_binding())
        .load_balance_hosts(config.get_load_balance_hosts());
    let one = |i: usize| {
        let mut one = to.clone();
        match hosts.get(i) {
            Some(Host::Tcp(name)) => {
                one.host(name);
            }
            #[cfg(unix)]
            Some(Host::Unix(path)) => {
                one.host_path(path);
            }
            None => {}
        }
        if let Some(addr) = addrs.get(i) {
            one.hostaddr(*addr);
        }
        if let Some(port) = ports.get(i).or(ports.first()) {
            one.port(*port);
        }
        one
    };
    Some((0..count).map(one).collect())
}

/// The order of the host attempts: as given, or shuffled for each session
/// with `load_balance_hosts=random`.
pub(crate) fn attempt_order(configs: &[tokio_postgres::Config]) -> Vec<&tokio_postgres::Config> {
    let mut order: Vec<_> = configs.iter().collect();
    if order
        .first()
        .is_some_and(|one| one.get_load_balance_hosts() == LoadBalanceHosts::Random)
    {
        order.shuffle(&mut rand::rng());
    }
    order
}

/// The addresses of one host name that the budget of an attempt counts, so
/// it is known before any lookup (see [`budget`]). More addresses are tried
/// while the attempt's deadline allows.
const BUDGETED_ADDRESSES: usize = 4;

/// The longest connect attempt over `hosts` host entries: one `per_address`
/// for each host's lookup and for each of [`BUDGETED_ADDRESSES`], and one for
/// the session's setup and checks. No host is looked up before it is reached.
pub(crate) fn budget(hosts: usize, per_address: Duration) -> Duration {
    let steps = hosts
        .saturating_mul(BUDGETED_ADDRESSES + 1)
        .saturating_add(1);
    per_address.saturating_mul(u32::try_from(steps).unwrap_or(u32::MAX))
}

/// The end of the window of a host with `later` hosts after it: its share of
/// the time left until `deadline`, for its lookup and [`BUDGETED_ADDRESSES`]
/// out of the steps that are left, so the later hosts and the session's setup
/// keep their shares.
fn host_window(deadline: Instant, later: usize) -> Instant {
    let now = Instant::now();
    let own = BUDGETED_ADDRESSES + 1;
    let left = later
        .saturating_add(1)
        .saturating_mul(own)
        .saturating_add(1);
    let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
    now + deadline.saturating_duration_since(now) / count(left) * count(own)
}

/// DNS lookups in this process that have not returned, and the signal of
/// one that ends.
static LOOKUPS: Mutex<usize> = Mutex::new(0);
static LOOKUP_ENDED: Condvar = Condvar::new();
/// The lookups that can run at once: a DNS server that never answers holds
/// at most this many threads, however many attempts time out.
const MAX_LOOKUPS: usize = 8;

/// Frees one lookup slot.
fn lookup_ended() {
    if let Ok(mut running) = LOOKUPS.lock() {
        *running = running.saturating_sub(1);
    }
    // Every waiter checks its own deadline: one that expired must not take
    // the only wake-up.
    LOOKUP_ENDED.notify_all();
}

/// The addresses of a host name, looked up on a thread of its own. While
/// [`MAX_LOOKUPS`] lookups run, it first waits for a free slot. It waits for
/// the slot and the lookup until `until`, and is empty when either comes
/// late or the lookup fails. No slot is taken at or after `until`. A literal
/// address needs no lookup.
fn resolve(name: &str, port: u16, until: Instant) -> Vec<IpAddr> {
    if let Ok(ip) = name.parse() {
        return vec![ip];
    }
    let wait = until.saturating_duration_since(Instant::now());
    let slot = LOOKUPS
        .lock()
        .ok()
        .and_then(|running| {
            LOOKUP_ENDED
                .wait_timeout_while(running, wait, |running| *running >= MAX_LOOKUPS)
                .ok()
        })
        .map(|(mut running, _)| {
            let free = *running < MAX_LOOKUPS && Instant::now() < until;
            if free {
                *running += 1;
            }
            free
        });
    if slot != Some(true) {
        return Vec::new();
    }
    let (done, found) = mpsc::sync_channel(1);
    let name = name.to_owned();
    let lookup = move || {
        let ips = (name.as_str(), port)
            .to_socket_addrs()
            .map(|addrs| addrs.map(|addr| addr.ip()).collect::<Vec<_>>());
        lookup_ended();
        let _ = done.send(ips);
    };
    if thread::Builder::new()
        .name("board-postgres-dns".into())
        .spawn(lookup)
        .is_err()
    {
        lookup_ended();
        return Vec::new();
    }
    let wait = until.saturating_duration_since(Instant::now());
    found
        .recv_timeout(wait)
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default()
}

/// The connect targets of one host entry: a host address or a Unix socket
/// as it is; a host name once for each address that it resolves to, in the
/// lookup's order (shuffled with `load_balance_hosts=random`), each with
/// that address as its `hostaddr` (the name stays for TLS).
pub(crate) fn targets(one: &tokio_postgres::Config, until: Instant) -> Vec<tokio_postgres::Config> {
    let name = match one.get_hosts() {
        [Host::Tcp(name)] if one.get_hostaddrs().is_empty() => name,
        _ => return vec![one.clone()],
    };
    let port = one.get_ports().first().copied().unwrap_or(5432);
    let mut ips = resolve(name, port, until);
    if one.get_load_balance_hosts() == LoadBalanceHosts::Random {
        ips.shuffle(&mut rand::rng());
    }
    ips.into_iter()
        .map(|ip| {
            let mut at = one.clone();
            at.hostaddr(ip);
            at
        })
        .collect()
}

/// One session and the runtime that drives it. The client drops first, so
/// the driver then ends the session (with its pending statements) and
/// closes the socket.
pub(crate) struct PgClient {
    client: Client,
    watchdog: JoinHandle<()>,
    driver: Driver,
}

struct Driver {
    runtime: Runtime,
    task: Option<JoinHandle<()>>,
}

impl Drop for Driver {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            let close = {
                let _context = self.runtime.enter();
                tokio::time::timeout(Duration::from_secs(5), task)
            };
            let _ = self.runtime.block_on(close);
        }
    }
}

impl PgClient {
    /// Opens a session on the first address that answers (see [`targets`]).
    /// Each host name's lookup, each address (TCP, TLS, startup and
    /// authentication) and then the session's setup get their own
    /// `per_address`, and all of them end by `deadline`: no host is looked
    /// up and no address is tried after it. A host's lookup and addresses
    /// also end at its window (see [`host_window`]), so a host with many
    /// addresses leaves time for the later hosts. With no session, `Err(true)` when
    /// any address refused it for the server's connection limit (SQLSTATE
    /// 53300). Until [`Self::ready`], the session
    /// ends at the end of its setup time.
    pub(crate) fn connect<T>(
        configs: &[tokio_postgres::Config],
        tls: &T,
        per_address: Duration,
        deadline: Instant,
    ) -> Result<Self, bool>
    where
        T: MakeTlsConnect<Socket> + Clone + 'static + Send,
        T::TlsConnect: Send,
        T::Stream: Send,
        <T::TlsConnect as TlsConnect<Socket>>::Future: Send,
    {
        // Each address attempt has its own runtime, shut down when it fails.
        let until = || deadline.min(Instant::now() + per_address);
        let mut busy = false;
        let hosts = attempt_order(configs);
        let count = hosts.len();
        let opened = hosts
            .into_iter()
            .enumerate()
            .take_while(|_| Instant::now() < deadline)
            .flat_map(|(i, one)| {
                let window = host_window(deadline, count - 1 - i);
                let lookup = window.min(Instant::now() + per_address);
                targets(one, lookup).into_iter().map(move |at| (at, window))
            })
            .take_while(|_| Instant::now() < deadline)
            // An address past its host's window is skipped: the next host has its own.
            .filter(|(_, window)| Instant::now() < *window)
            .find_map(|(one, window)| {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .ok()?;
                let until = window.min(Instant::now() + per_address);
                // A timer is made in the context of the runtime that drives it.
                let connect = {
                    let _context = runtime.enter();
                    tokio::time::timeout_at(until.into(), one.connect(tls.clone()))
                };
                match runtime.block_on(connect) {
                    Ok(Ok(opened)) => Some((runtime, opened)),
                    failed => {
                        busy |= matches!(&failed, Ok(Err(error))
                            if error.code() == Some(&SqlState::TOO_MANY_CONNECTIONS));
                        runtime.shutdown_background();
                        None
                    }
                }
            });
        let Some((runtime, (client, mut connection))) = opened else {
            return Err(busy);
        };
        // A server notice can hold server text: it is dropped, never logged.
        let task = runtime.spawn(poll_fn(move |cx| {
            loop {
                match connection.poll_message(cx) {
                    Poll::Ready(Some(Ok(_))) => {}
                    Poll::Ready(Some(Err(_)) | None) => return Poll::Ready(()),
                    Poll::Pending => return Poll::Pending,
                }
            }
        }));
        let watchdog = watchdog(&runtime, &task, until());
        Ok(Self {
            client,
            watchdog,
            driver: Driver {
                runtime,
                task: Some(task),
            },
        })
    }

    /// Ends the setup deadline, or the one of [`Self::arm`].
    pub(crate) fn ready(&self) {
        self.watchdog.abort();
    }

    /// Ends the session at `deadline` unless [`Self::ready`] comes first, so
    /// no `BEGIN`, statement or `COMMIT` waits past it on a peer that keeps
    /// the socket open and never answers: each pending call fails at once.
    pub(crate) fn arm(&mut self, deadline: Instant) {
        if let Some(task) = &self.driver.task {
            self.watchdog.abort();
            self.watchdog = watchdog(&self.driver.runtime, task, deadline);
        }
    }

    /// Ends the session at once, with no graceful close: the driver task
    /// stops and its socket closes before this returns.
    pub(crate) fn abort(self) {
        if let Some(task) = &self.driver.task {
            task.abort();
        }
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.client.is_closed()
    }

    /// Whether the session answers an empty statement within `timeout`.
    pub(crate) fn is_valid(&mut self, timeout: Duration) -> bool {
        let check = {
            let _context = self.driver.runtime.enter();
            tokio::time::timeout(timeout, self.client.simple_query(""))
        };
        matches!(self.driver.runtime.block_on(check), Ok(Ok(_)))
    }

    pub(crate) fn batch_execute(&mut self, sql: &str) -> Result<(), Error> {
        self.driver.runtime.block_on(self.client.batch_execute(sql))
    }

    pub(crate) fn query(
        &mut self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Vec<Row>, Error> {
        self.driver.runtime.block_on(self.client.query(sql, params))
    }

    pub(crate) fn transaction(
        &mut self,
        isolation: IsolationLevel,
        read_only: bool,
    ) -> Result<Tx<'_>, Error> {
        let start = self
            .client
            .build_transaction()
            .isolation_level(isolation)
            .read_only(read_only)
            .start();
        let tx = self.driver.runtime.block_on(start)?;
        Ok(Tx {
            runtime: &self.driver.runtime,
            tx,
        })
    }
}

/// Stops the session's driver task at `deadline`.
fn watchdog(runtime: &Runtime, task: &JoinHandle<()>, deadline: Instant) -> JoinHandle<()> {
    let abort = task.abort_handle();
    runtime.spawn(async move {
        tokio::time::sleep_until(deadline.into()).await;
        abort.abort();
    })
}

/// A transaction of a [`PgClient`]. Dropped without a commit, it rolls back.
pub(crate) struct Tx<'a> {
    runtime: &'a Runtime,
    tx: Transaction<'a>,
}

impl Tx<'_> {
    pub(crate) fn execute(
        &mut self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<u64, Error> {
        self.runtime.block_on(self.tx.execute(sql, params))
    }

    pub(crate) fn savepoint(&mut self, name: &str) -> Result<Tx<'_>, Error> {
        let tx = self.runtime.block_on(self.tx.savepoint(name))?;
        Ok(Tx {
            runtime: self.runtime,
            tx,
        })
    }

    pub(crate) fn rollback(self) -> Result<(), Error> {
        self.runtime.block_on(self.tx.rollback())
    }
}

impl Sql for Tx<'_> {
    fn batch_execute(&mut self, sql: &str) -> Result<(), Error> {
        self.runtime.block_on(self.tx.batch_execute(sql))
    }
    fn query(&mut self, sql: &str, params: &[&(dyn ToSql + Sync)]) -> Result<Vec<Row>, Error> {
        self.runtime.block_on(self.tx.query(sql, params))
    }
    fn query_one(&mut self, sql: &str, params: &[&(dyn ToSql + Sync)]) -> Result<Row, Error> {
        self.runtime.block_on(self.tx.query_one(sql, params))
    }
    fn query_opt(
        &mut self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Option<Row>, Error> {
        self.runtime.block_on(self.tx.query_opt(sql, params))
    }
    fn commit(self) -> Result<(), Error> {
        self.runtime.block_on(self.tx.commit())
    }
}
