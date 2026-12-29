//! A blocking PostgreSQL session on `tokio-postgres`, the shape of the
//! `postgres` crate's client, with a connect that ends at its deadline:
//! the dropped connect closes its socket, in the startup and the
//! authentication too.

use std::{
    collections::HashMap,
    error::Error as _,
    future::poll_fn,
    net::{IpAddr, ToSocketAddrs},
    sync::{Condvar, Mutex, mpsc},
    task::Poll,
    thread,
    time::{Duration, Instant},
};

use postgres::{
    Config, IsolationLevel, Row, Socket, Statement,
    config::{Host, LoadBalanceHosts, TargetSessionAttrs},
    tls::{MakeTlsConnect, TlsConnect},
    types::ToSql,
};
use rand::seq::SliceRandom;
use tokio::{runtime::Runtime, task::JoinHandle};
use tokio_postgres::{Client, Error, SimpleQueryMessage, Transaction, error::SqlState};

use crate::connect::is_transport;
use crate::open::{RuntimeOpenError, SetupError, Sql};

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
        .target_session_attrs(TargetSessionAttrs::Any)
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
fn host_window(now: Instant, deadline: Instant, later: usize) -> Instant {
    let own = BUDGETED_ADDRESSES + 1;
    let left = later
        .saturating_add(1)
        .saturating_mul(own)
        .saturating_add(1);
    let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
    now + deadline.saturating_duration_since(now) / count(left) * count(own)
}

/// DNS lookups in this process that have not returned.
static DNS: Lookups = Lookups::new();
const MAX_LOOKUPS: usize = 8;

struct Lookups {
    running: Mutex<usize>,
    ended: Condvar,
}

impl Lookups {
    const fn new() -> Self {
        Self {
            running: Mutex::new(0),
            ended: Condvar::new(),
        }
    }

    fn acquire(&self, until: Instant) -> Option<LookupSlot<'_>> {
        let mut running = self
            .running
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            let wait = until.saturating_duration_since(Instant::now());
            if wait.is_zero() {
                return None;
            }
            if *running < MAX_LOOKUPS {
                *running += 1;
                return Some(LookupSlot(self));
            }
            (running, _) = self
                .ended
                .wait_timeout(running, wait)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    /// Waits for a slot and a result within the same deadline. A lookup
    /// holds its slot until its worker returns or unwinds.
    fn run(
        &'static self,
        until: Instant,
        lookup: impl FnOnce() -> Vec<IpAddr> + Send + 'static,
    ) -> Vec<IpAddr> {
        let Some(slot) = self.acquire(until) else {
            return Vec::new();
        };
        let (done, found) = mpsc::sync_channel(1);
        if thread::Builder::new()
            .name("board-postgres-dns".into())
            .spawn(move || {
                let ips = lookup();
                drop(slot);
                let _ = done.send(ips);
            })
            .is_err()
        {
            return Vec::new();
        }
        found
            .recv_timeout(until.saturating_duration_since(Instant::now()))
            .unwrap_or_default()
    }
}

struct LookupSlot<'a>(&'a Lookups);

impl Drop for LookupSlot<'_> {
    fn drop(&mut self) {
        *self
            .0
            .running
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) -= 1;
        self.0.ended.notify_all();
    }
}

pub(crate) fn resolve(name: &str, port: u16, until: Instant) -> Vec<IpAddr> {
    if let Ok(ip) = name.parse() {
        return vec![ip];
    }
    let name = name.to_owned();
    DNS.run(until, move || {
        (name.as_str(), port)
            .to_socket_addrs()
            .map(|addrs| addrs.map(|addr| addr.ip()).collect())
            .unwrap_or_default()
    })
}

/// The time allotted to one address in the host window.
fn address_share(start: Instant, window: Instant, count: usize) -> Duration {
    window.saturating_duration_since(start) / u32::try_from(count).unwrap_or(u32::MAX)
}

fn limit(window: Instant, duration: Duration) -> Instant {
    let start = Instant::now();
    start + window.saturating_duration_since(start).min(duration)
}

/// One session and the runtime that drives it. The client drops first, so
/// the driver then ends the session (with its pending statements) and
/// closes the socket.
pub(crate) struct PgClient {
    client: Client,
    statements: HashMap<String, Statement>,
    watchdog: JoinHandle<()>,
    driver: Driver,
}

struct Driver {
    runtime: Option<Runtime>,
    task: JoinHandle<()>,
}

impl Driver {
    fn runtime(&self) -> &Runtime {
        self.runtime
            .as_ref()
            .unwrap_or_else(|| unreachable!("live client has a runtime"))
    }

    fn shutdown_background(&mut self) {
        self.task.abort();
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

impl Drop for Driver {
    fn drop(&mut self) {
        if tokio::runtime::Handle::try_current().is_ok() {
            self.shutdown_background();
        } else if !self.task.is_finished()
            && let Some(runtime) = self.runtime.take()
        {
            let close = {
                let _context = runtime.enter();
                tokio::time::timeout(Duration::from_secs(5), &mut self.task)
            };
            let _ = runtime.block_on(close);
        }
    }
}

enum ConnectFailure {
    Limit,
    Unavailable,
    Authentication,
    Database,
}

impl PgClient {
    /// Tries addresses in host order until primary and workspace checks pass.
    /// Each address shares its time between startup and setup. The final
    /// address can use the attempt deadline for setup. A failed primary
    /// probe or setup transport failure advances to the next address.
    /// Authentication stops host fallback. Workspace and policy failures end the attempt.
    pub(crate) fn connect<T, S>(
        configs: &[tokio_postgres::Config],
        tls: &T,
        per_address: Duration,
        deadline: Instant,
        resolve: &impl Fn(&str, u16, Instant) -> Vec<IpAddr>,
        mut setup: impl FnMut(&mut Self) -> Result<S, SetupError>,
    ) -> Result<(Self, S), RuntimeOpenError>
    where
        T: MakeTlsConnect<Socket> + Clone + 'static + Send,
        T::TlsConnect: Send,
        T::Stream: Send,
        <T::TlsConnect as TlsConnect<Socket>>::Future: Send,
    {
        let hosts = attempt_order(configs);
        let count = hosts.len();
        let mut retried_limit = false;
        let mut failure = RuntimeOpenError::Unreachable;
        for (i, one) in hosts.into_iter().enumerate() {
            let start = Instant::now();
            if start >= deadline {
                break;
            }
            let later = count - 1 - i;
            let window = host_window(start, deadline, later);
            let mut ips = match one.get_hosts() {
                [Host::Tcp(name)] if one.get_hostaddrs().is_empty() => {
                    let port = one.get_ports().first().copied().unwrap_or(5432);
                    let mut found = resolve(name, port, limit(window, per_address));
                    if one.get_load_balance_hosts() == LoadBalanceHosts::Random {
                        found.shuffle(&mut rand::rng());
                    }
                    Some(found.into_iter())
                }
                _ => None,
            };
            let count = ips.as_ref().map_or(1, ExactSizeIterator::len);
            let mut authentication_failed = false;
            for remaining in (1..=count).rev() {
                let start = Instant::now();
                if start >= window {
                    break;
                }
                let share = address_share(start, window, remaining);
                let (startup, setup_end) = if remaining == 1 && later == 0 {
                    (share, deadline)
                } else {
                    (share / 2, start + share)
                };
                let until = start + startup.min(per_address);
                let mut target = one.clone();
                if let Some(ip) = ips.as_mut().and_then(Iterator::next) {
                    target.hostaddr(ip);
                }
                let first = Self::connect_one(&target, tls, until);
                let opened = if matches!(first, Err(ConnectFailure::Limit)) && !retried_limit {
                    // One retry per attempt covers a session closing on the
                    // server. It uses the same address and connect deadline.
                    let pause = Duration::from_millis(rand::random_range(80..=120));
                    if until.saturating_duration_since(Instant::now()) > pause {
                        retried_limit = true;
                        failure = RuntimeOpenError::Database;
                        thread::sleep(pause);
                        Self::connect_one(&target, tls, until)
                    } else {
                        first
                    }
                } else {
                    first
                };
                let mut client = match opened {
                    Ok(client) => client,
                    Err(ConnectFailure::Authentication) => {
                        authentication_failed = true;
                        continue;
                    }
                    Err(ConnectFailure::Database | ConnectFailure::Limit) => {
                        failure = RuntimeOpenError::Database;
                        continue;
                    }
                    Err(ConnectFailure::Unavailable) => continue,
                };
                failure = RuntimeOpenError::Database;
                if Instant::now() >= setup_end {
                    client.abort();
                    continue;
                }
                client.arm(limit(setup_end, per_address));
                if !matches!(client.is_read_write(), Ok(true)) {
                    client.abort();
                    continue;
                }
                match setup(&mut client) {
                    Ok(value) => {
                        client.ready();
                        return Ok((client, value));
                    }
                    Err(SetupError::Connection) => client.abort(),
                    Err(SetupError::DatabaseWithoutState) if client.is_closed() => client.abort(),
                    Err(error) => {
                        client.abort();
                        return Err(error.into());
                    }
                }
            }
            if authentication_failed {
                return Err(RuntimeOpenError::AuthenticationFailed);
            }
        }
        Err(failure)
    }

    fn connect_one<T>(
        config: &tokio_postgres::Config,
        tls: &T,
        until: Instant,
    ) -> Result<Self, ConnectFailure>
    where
        T: MakeTlsConnect<Socket> + Clone + 'static + Send,
        T::TlsConnect: Send,
        T::Stream: Send,
        <T::TlsConnect as TlsConnect<Socket>>::Future: Send,
    {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| ConnectFailure::Database)?;
        if Instant::now() >= until {
            runtime.shutdown_background();
            return Err(ConnectFailure::Unavailable);
        }
        let connect = {
            let _context = runtime.enter();
            tokio::time::timeout_at(until.into(), config.connect(tls.clone()))
        };
        let (client, mut connection) = match runtime.block_on(connect) {
            Ok(Ok(opened)) => opened,
            failed => {
                runtime.shutdown_background();
                let error = failed.ok().and_then(Result::err);
                let transport = error.as_ref().is_none_or(|error| {
                    error.is_closed() || error.source().is_some_and(is_transport)
                });
                return Err(match error.as_ref().and_then(Error::code) {
                    Some(&SqlState::TOO_MANY_CONNECTIONS) => ConnectFailure::Limit,
                    Some(state) if state.code().starts_with("28") => ConnectFailure::Authentication,
                    None if transport => ConnectFailure::Unavailable,
                    _ => ConnectFailure::Database,
                });
            }
        };
        // This driver consumes notices before the first session probe.
        let task = runtime.spawn(poll_fn(move |cx| {
            loop {
                match connection.poll_message(cx) {
                    Poll::Ready(Some(Ok(_))) => {}
                    Poll::Ready(Some(Err(_)) | None) => return Poll::Ready(()),
                    Poll::Pending => return Poll::Pending,
                }
            }
        }));
        let watchdog = watchdog(&runtime, &task, until);
        Ok(Self {
            client,
            statements: HashMap::new(),
            watchdog,
            driver: Driver {
                runtime: Some(runtime),
                task,
            },
        })
    }

    fn is_read_write(&self) -> Result<bool, Error> {
        let rows = self
            .driver
            .runtime()
            .block_on(self.client.simple_query("SHOW transaction_read_only"))?;
        for row in rows {
            if let SimpleQueryMessage::Row(row) = row {
                return Ok(row.try_get(0)? == Some("off"));
            }
        }
        Ok(false)
    }

    /// Ends the setup deadline, or the one of [`Self::arm`].
    pub(crate) fn ready(&self) {
        self.watchdog.abort();
    }

    /// Ends the session at `deadline` unless [`Self::ready`] comes first, so
    /// no `BEGIN`, statement or `COMMIT` waits past it on a peer that keeps
    /// the socket open and never answers: each pending call fails at once.
    pub(crate) fn arm(&mut self, deadline: Instant) {
        self.watchdog.abort();
        self.watchdog = watchdog(self.driver.runtime(), &self.driver.task, deadline);
    }

    /// Ends the session at once, with no graceful close: the driver task
    /// stops and its socket closes before this returns.
    pub(crate) fn abort(self) {
        self.driver.task.abort();
    }

    pub(super) fn shutdown_background(mut self) {
        self.driver.shutdown_background();
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.client.is_closed()
    }

    /// Runs one text statement (one round trip) and returns the first
    /// column of its first row.
    pub(crate) fn first_text(&mut self, sql: &str) -> Result<Option<String>, Error> {
        for message in self
            .driver
            .runtime()
            .block_on(self.client.simple_query(sql))?
        {
            if let SimpleQueryMessage::Row(row) = message {
                return Ok(row.try_get(0)?.map(str::to_owned));
            }
        }
        Ok(None)
    }

    /// Whether the session answers an empty statement within `timeout`.
    pub(crate) fn is_valid(&mut self, timeout: Duration) -> bool {
        let check = {
            let _context = self.driver.runtime().enter();
            tokio::time::timeout(timeout, self.client.simple_query(""))
        };
        matches!(self.driver.runtime().block_on(check), Ok(Ok(_)))
    }

    pub(crate) fn batch_execute(&mut self, sql: &str) -> Result<(), Error> {
        self.driver
            .runtime()
            .block_on(self.client.batch_execute(sql))
    }

    pub(crate) fn query(
        &mut self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Vec<Row>, Error> {
        self.driver
            .runtime()
            .block_on(self.client.query(sql, params))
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
        let Driver { runtime, task } = &mut self.driver;
        let runtime = runtime
            .as_ref()
            .unwrap_or_else(|| unreachable!("live client has a runtime"));
        let tx = runtime.block_on(start)?;
        Ok(Tx {
            runtime,
            statements: &mut self.statements,
            driver: task,
            inner: Some(tx),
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
    statements: &'a mut HashMap<String, Statement>,
    driver: &'a mut JoinHandle<()>,
    inner: Option<Transaction<'a>>,
}

fn active<T>(tx: Option<T>) -> T {
    tx.unwrap_or_else(|| unreachable!("transaction is consumed once"))
}

impl Tx<'_> {
    /// Bounds the writer's wait for a COMMIT reply.
    pub(super) fn commit_bounded(self) -> Result<(), Error> {
        let deadline = Instant::now() + Duration::from_secs(30);
        let timer = watchdog(self.runtime, self.driver, deadline);
        let result = self.commit();
        timer.abort();
        result
    }

    fn prepared<T>(
        &mut self,
        sql: &str,
        run: impl FnOnce(&Runtime, &Transaction<'_>, &Statement) -> Result<T, Error>,
    ) -> Result<T, Error> {
        const MAX_STATEMENTS: usize = 256;
        let tx = active(self.inner.as_ref());
        let statement = if let Some(statement) = self.statements.get(sql) {
            statement
        } else {
            let statement = self.runtime.block_on(tx.prepare(sql))?;
            if self.statements.len() >= MAX_STATEMENTS {
                self.statements.clear();
            }
            self.statements.entry(sql.to_owned()).or_insert(statement)
        };
        let result = run(self.runtime, tx, statement);
        if let Err(error) = &result {
            if matches!(
                error.code(),
                Some(&(SqlState::FEATURE_NOT_SUPPORTED | SqlState::INVALID_SQL_STATEMENT_NAME))
            ) {
                self.statements.clear();
            } else {
                self.statements.remove(sql);
            }
        }
        result
    }

    pub(crate) fn execute(
        &mut self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<u64, Error> {
        self.prepared(sql, |runtime, tx, statement| {
            runtime.block_on(tx.execute(statement, params))
        })
    }

    pub(crate) fn savepoint(&mut self, name: &str) -> Result<Tx<'_>, Error> {
        let tx = self
            .runtime
            .block_on(active(self.inner.as_mut()).savepoint(name))?;
        Ok(Tx {
            runtime: self.runtime,
            statements: self.statements,
            driver: self.driver,
            inner: Some(tx),
        })
    }

    pub(crate) fn rollback(mut self) -> Result<(), Error> {
        self.runtime.block_on(active(self.inner.take()).rollback())
    }
}

impl Sql for Tx<'_> {
    fn batch_execute(&mut self, sql: &str) -> Result<(), Error> {
        self.runtime
            .block_on(active(self.inner.as_mut()).batch_execute(sql))
    }
    fn query(&mut self, sql: &str, params: &[&(dyn ToSql + Sync)]) -> Result<Vec<Row>, Error> {
        self.prepared(sql, |runtime, tx, statement| {
            runtime.block_on(tx.query(statement, params))
        })
    }
    fn query_one(&mut self, sql: &str, params: &[&(dyn ToSql + Sync)]) -> Result<Row, Error> {
        self.prepared(sql, |runtime, tx, statement| {
            runtime.block_on(tx.query_one(statement, params))
        })
    }
    fn query_opt(
        &mut self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Option<Row>, Error> {
        self.prepared(sql, |runtime, tx, statement| {
            runtime.block_on(tx.query_opt(statement, params))
        })
    }
    fn commit(mut self) -> Result<(), Error> {
        self.runtime.block_on(active(self.inner.take()).commit())
    }
}

impl Drop for Tx<'_> {
    fn drop(&mut self) {
        if let Some(tx) = self.inner.take() {
            let rolled_back = self.runtime.block_on(async {
                tokio::time::timeout(Duration::from_millis(250), tx.rollback()).await
            });
            if !matches!(rolled_back, Ok(Ok(()))) && !self.driver.is_finished() {
                self.driver.abort();
                let _ = self.runtime.block_on(async {
                    tokio::time::timeout(Duration::from_millis(250), &mut *self.driver).await
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[tokio::test]
    async fn connection_failures_try_addresses_of_one_host()
    -> Result<(), Box<dyn std::error::Error>> {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        use tokio::net::{TcpListener, TcpStream};

        async fn startup(listener: TcpListener) -> std::io::Result<TcpStream> {
            let (mut socket, _) = listener.accept().await?;
            let size = socket.read_u32().await?.saturating_sub(4);
            tokio::io::copy(&mut (&mut socket).take(size.into()), &mut tokio::io::sink()).await?;
            Ok(socket)
        }

        let first = TcpListener::bind("[::1]:0").await?;
        let port = first.local_addr()?.port();
        let second = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await?;
        let addresses = [first.local_addr()?.ip(), second.local_addr()?.ip()];
        let mut open = tokio::task::spawn_blocking(move || {
            let mut host = tokio_postgres::Config::new();
            host.host("localhost")
                .port(port)
                .user("fixture")
                .ssl_mode(postgres::config::SslMode::Disable);
            let budget = Duration::from_secs(5);
            PgClient::connect(
                &[host],
                &postgres::NoTls,
                budget,
                Instant::now() + budget,
                &|_, _, _| addresses.to_vec(),
                |_| Ok(()),
            )
            .map(|(client, ())| client.abort())
        });
        let server = async {
            let mut refused = startup(first).await?;
            refused
                .write_all(b"E\0\0\0\x1cSFATAL\0C28000\0Mrefused\0\0")
                .await?;
            refused.shutdown().await?;

            let mut accepted = startup(second).await?;
            accepted
                .write_all(b"R\0\0\0\x08\0\0\0\0Z\0\0\0\x05I")
                .await?;
            assert_eq!(accepted.read_u8().await?, b'Q');
            let size = accepted.read_u32().await?.saturating_sub(4);
            tokio::io::copy(
                &mut (&mut accepted).take(size.into()),
                &mut tokio::io::sink(),
            )
            .await?;
            // One text column, its value, the command tag and the ready state.
            accepted
                .write_all(
                    concat!(
                        "T\0\0\0\x1a\0\x01v\0\0\0\0\0\0\0\0\0\0\x19\0\x03\0\0\0\0\0\0",
                        "D\0\0\0\x0d\0\x01\0\0\0\x03offC\0\0\0\x09SHOW\0Z\0\0\0\x05I",
                    )
                    .as_bytes(),
                )
                .await?;
            tokio::io::copy(&mut accepted, &mut tokio::io::sink()).await?;
            Ok::<_, std::io::Error>(())
        };
        tokio::pin!(server);
        tokio::select! {
            result = &mut open => result??,
            result = &mut server => {
                result?;
                open.await??;
            }
        }
        Ok(())
    }

    #[test]
    fn windows_share_time_with_addresses_later_hosts_and_setup() {
        let start = Instant::now();
        let per_address = Duration::from_secs(1);
        let deadline = start + budget(2, per_address);
        assert_eq!(deadline - start, Duration::from_secs(11));
        let first = host_window(start, deadline, 1);
        let second = host_window(first, deadline, 0);
        assert_eq!(first - start, Duration::from_secs(5));
        assert_eq!(second - first, Duration::from_secs(5));
        assert_eq!(deadline - second, per_address);
        let after_dns = start + per_address;
        assert_eq!(
            address_share(after_dns, first, 8),
            Duration::from_millis(500)
        );
        assert_eq!(address_share(after_dns, first, 1), Duration::from_secs(4));
        assert_eq!(host_window(deadline, start, 1), deadline);
        assert_eq!(budget(usize::MAX, Duration::MAX), Duration::MAX);
    }

    #[test]
    fn lookup_releases_slot_after_unwind_and_recovers_poison() {
        static POOL: Lookups = Lookups::new();
        let poisoned = thread::spawn(|| {
            let _guard = POOL.running.lock().unwrap();
            panic!("fixture mutex panic");
        });
        assert!(poisoned.join().is_err());
        let deadline = Instant::now() + Duration::from_secs(2);
        assert_eq!(
            POOL.run(deadline, || panic!("fixture resolver panic")),
            Vec::<IpAddr>::new()
        );
        assert_eq!(*POOL.running.lock().unwrap_err().into_inner(), 0);
        assert_eq!(
            POOL.run(deadline, || vec![Ipv4Addr::LOCALHOST.into()]),
            [IpAddr::from(Ipv4Addr::LOCALHOST)]
        );
    }

    #[test]
    fn lookup_cap_keeps_late_workers_and_wakes_live_waiters() {
        static POOL: Lookups = Lookups::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        let slots: Vec<_> = (1..MAX_LOOKUPS)
            .map(|_| POOL.acquire(deadline).unwrap())
            .collect();
        let (release, unblock) = mpsc::channel();
        let (started, running) = mpsc::channel();
        let short = thread::spawn(move || {
            POOL.run(Instant::now() + Duration::from_millis(100), move || {
                started.send(()).unwrap();
                let _ = unblock.recv();
                Vec::new()
            })
        });
        running.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(short.join().unwrap(), Vec::<IpAddr>::new());
        assert_eq!(*POOL.running.lock().unwrap(), MAX_LOOKUPS);

        let expired = thread::spawn(|| {
            POOL.run(Instant::now() + Duration::from_millis(25), || {
                vec![Ipv4Addr::UNSPECIFIED.into()]
            })
        });
        let live = thread::spawn(move || POOL.run(deadline, || vec![Ipv4Addr::LOCALHOST.into()]));
        assert_eq!(expired.join().unwrap(), Vec::<IpAddr>::new());
        release.send(()).unwrap();
        assert_eq!(live.join().unwrap(), [IpAddr::from(Ipv4Addr::LOCALHOST)]);
        assert!(POOL.acquire(Instant::now()).is_none());
        drop(slots);
        assert_eq!(*POOL.running.lock().unwrap(), 0);
    }
}
