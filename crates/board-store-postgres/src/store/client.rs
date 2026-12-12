//! A blocking PostgreSQL session on `tokio-postgres`, the shape of the
//! `postgres` crate's client, with a connect that ends at its deadline:
//! the dropped connect closes its socket, in the startup and the
//! authentication too.

use std::{
    future::poll_fn,
    task::Poll,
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
use tokio_postgres::{Client, Error, Transaction};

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
    /// Opens a session on the first host that answers, each host within
    /// `per_host` (TCP, TLS, startup and authentication) and all of them
    /// within `deadline`; `None` when none does. Until [`Self::ready`], the
    /// session ends at `deadline`, its setup and checks too.
    pub(crate) fn connect<T>(
        configs: &[tokio_postgres::Config],
        tls: &T,
        per_host: Duration,
        deadline: Instant,
    ) -> Option<Self>
    where
        T: MakeTlsConnect<Socket> + Clone + 'static + Send,
        T::TlsConnect: Send,
        T::Stream: Send,
        <T::TlsConnect as TlsConnect<Socket>>::Future: Send,
    {
        // Each host attempt has its own runtime: a failed one shuts down in
        // the background, so a DNS lookup on its blocking pool holds no one.
        let opened = attempt_order(configs).into_iter().find_map(|one| {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .ok()?;
            let until = deadline.min(Instant::now() + per_host);
            // A timer is made in the context of the runtime that drives it.
            let connect = {
                let _context = runtime.enter();
                tokio::time::timeout_at(until.into(), one.connect(tls.clone()))
            };
            if let Ok(Ok(opened)) = runtime.block_on(connect) {
                Some((runtime, opened))
            } else {
                runtime.shutdown_background();
                None
            }
        });
        let (runtime, (client, mut connection)) = opened?;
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
        let abort = task.abort_handle();
        let watchdog = runtime.spawn(async move {
            tokio::time::sleep_until(deadline.into()).await;
            abort.abort();
        });
        Some(Self {
            client,
            watchdog,
            driver: Driver {
                runtime,
                task: Some(task),
            },
        })
    }

    /// Ends the setup deadline: the session is in use.
    pub(crate) fn ready(&self) {
        self.watchdog.abort();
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
