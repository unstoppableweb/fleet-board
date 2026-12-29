//! The database URL and the TLS connector of the PostgreSQL store.
//!
//! The URL is a secret. [`Endpoint`] is the one way to use it: it parses the
//! URL into a driver `Config` that stays private, binds the config to its
//! [`Connector`], keeps no copy of the text, and prints `<redacted>`. Every
//! error type here is a fixed-text enum with no `source` and no driver text.
//!
//! [`Connector`] is the only TLS code of the store. It has two modes. With
//! `verify-full` it checks the certificate chain and the server name with
//! rustls (the aws-lc-rs provider named in the builder; no process-wide
//! provider). With `disable` it never starts TLS. There is no mode that
//! skips a check, and channel binding is reported as none.

use std::{
    fmt,
    future::Future,
    io,
    net::IpAddr,
    path::Path,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
    task::{Context, Poll},
};

use board_core::StoreId;
use postgres::config::{ChannelBinding, Config, Host, SslMode, SslNegotiation};
use rustls::{CertificateError, ClientConfig, RootCertStore};
use rustls_pki_types::{CertificateDer, ServerName, pem::PemObject};
use rustls_platform_verifier::BuilderVerifierExt;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_postgres::tls::{
    ChannelBinding as TlsChannelBinding, MakeTlsConnect, TlsConnect, TlsStream as PgTlsStream,
};
use tokio_rustls::TlsConnector;

use crate::{
    lock::{LockError, TICK, WorkspaceLock},
    migrate::{self, MigrateError, MigrateOutcome},
    open::{self, RuntimeOpenError},
    store::PgStore,
};

/// Short keepalives close a dead peer under a stalled connect, and
/// let the server see a vanished host and free its session.
pub(crate) fn with_keepalives(config: &mut Config) {
    config
        .keepalives(true)
        .keepalives_idle(std::time::Duration::from_secs(10))
        .keepalives_interval(std::time::Duration::from_secs(5))
        .keepalives_retries(3);
}

/// The URL text is at most this many bytes.
const MAX_URL_BYTES: usize = 4096;

/// The query keys that the URL may not set. Each has a flag or a fixed value
/// in this crate.
const FORBIDDEN_KEYS: [&str; 7] = [
    "sslmode",
    "sslnegotiation",
    "sslrootcert",
    "sslcert",
    "sslkey",
    "channel_binding",
    "target_session_attrs",
];

/// How a session protects the connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TlsMode {
    /// TLS with a full check of the certificate chain and the server name.
    #[default]
    VerifyFull,
    /// Plain text. The URL must name only loopback hosts or a Unix socket.
    Disable,
}

/// A refused database URL. The text is fixed; no part of the URL is in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UrlError {
    /// The text is empty.
    Empty,
    /// The text is longer than 4,096 bytes.
    TooLong,
    /// The text does not start with `postgres://` or `postgresql://`.
    NotPostgresUrl,
    /// The text is not a usable URL: control characters, a driver parse
    /// failure, or no host.
    Invalid,
    /// The URL sets a query key that this crate sets itself. The name is from
    /// the fixed list.
    ForbiddenOption(&'static str),
    /// `disable` with a host that is not a loopback IP address or a Unix
    /// socket.
    NonLocalPlaintext,
    /// `verify-full` with a Unix socket host.
    UnixSocketWithTls,
    /// A `hostaddr` and no `host`.
    HostAddressOnly,
}

impl fmt::Display for UrlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("the database URL is empty"),
            Self::TooLong => f.write_str("the database URL is longer than 4096 bytes"),
            Self::NotPostgresUrl => {
                f.write_str("the database URL must start with postgres:// or postgresql://")
            }
            Self::Invalid => f.write_str("the database URL is not valid"),
            Self::ForbiddenOption(key) => write!(
                f,
                "the database URL sets the option `{key}`; TLS and session options come from flags"
            ),
            Self::NonLocalPlaintext => f.write_str(
                "TLS mode disable needs every host to be a loopback IP address or a Unix socket",
            ),
            Self::UnixSocketWithTls => {
                f.write_str("TLS mode verify-full does not support a Unix socket host")
            }
            Self::HostAddressOnly => {
                f.write_str("the database URL has a hostaddr and no host name")
            }
        }
    }
}

impl std::error::Error for UrlError {}

/// A parsed database URL. It keeps the driver `Config` and no copy of the
/// text. `Debug` prints `<redacted>`. There is no `Display`, `Clone`,
/// `Serialize` or `PartialEq`, and no accessor returns the `Config`.
pub(crate) struct DatabaseUrl {
    config: Config,
}

impl fmt::Debug for DatabaseUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DatabaseUrl(<redacted>)")
    }
}

impl DatabaseUrl {
    /// Parses `raw` for `mode`. One trailing newline is dropped. The result
    /// has the TLS mode of `mode`, the `postgres` negotiation, channel
    /// binding `prefer` and, when the URL has none, the application name
    /// `fleet-board`.
    pub(crate) fn parse(raw: &str, mode: TlsMode) -> Result<Self, UrlError> {
        let raw = raw
            .strip_suffix("\r\n")
            .or_else(|| raw.strip_suffix('\n'))
            .unwrap_or(raw);
        if raw.is_empty() {
            return Err(UrlError::Empty);
        }
        if raw.len() > MAX_URL_BYTES {
            return Err(UrlError::TooLong);
        }
        if !(raw.starts_with("postgres://") || raw.starts_with("postgresql://")) {
            return Err(UrlError::NotPostgresUrl);
        }
        if raw.chars().any(char::is_control) {
            return Err(UrlError::Invalid);
        }
        if let Some(key) = forbidden_key(raw)? {
            return Err(UrlError::ForbiddenOption(key));
        }
        let mut config: Config = raw.parse().map_err(|_| UrlError::Invalid)?;
        let hosts = config.get_hosts();
        let addresses = config.get_hostaddrs();
        if hosts.is_empty() && addresses.is_empty() {
            return Err(UrlError::Invalid);
        }
        if hosts.is_empty() {
            return Err(UrlError::HostAddressOnly);
        }
        match mode {
            TlsMode::VerifyFull => {
                if hosts.iter().any(is_unix_socket) {
                    return Err(UrlError::UnixSocketWithTls);
                }
                config.ssl_mode(SslMode::Require);
            }
            TlsMode::Disable => {
                if !hosts.iter().all(is_local_host) || !addresses.iter().all(IpAddr::is_loopback) {
                    return Err(UrlError::NonLocalPlaintext);
                }
                config.ssl_mode(SslMode::Disable);
            }
        }
        config
            .ssl_negotiation(SslNegotiation::Postgres)
            .channel_binding(ChannelBinding::Prefer);
        if config.get_application_name().is_none() {
            config.application_name("fleet-board");
        }
        Ok(Self { config })
    }
}

/// The first forbidden query key of `raw`, read as the driver reads a URL:
/// the credentials end at the first `@`, the query starts at the next `?`,
/// and a key is percent-decoded.
fn forbidden_key(raw: &str) -> Result<Option<&'static str>, UrlError> {
    let rest = raw.split_once("://").map_or(raw, |(_, rest)| rest);
    let rest = rest.split_once('@').map_or(rest, |(_, rest)| rest);
    let Some((_, query)) = rest.split_once('?') else {
        return Ok(None);
    };
    for pair in query.split('&') {
        let key = pair.split_once('=').map_or(pair, |(key, _)| key);
        let key = percent_decode(key).ok_or(UrlError::Invalid)?;
        if let Some(name) = FORBIDDEN_KEYS.iter().find(|name| **name == key) {
            return Ok(Some(name));
        }
    }
    Ok(None)
}

/// `text` with each `%XX` replaced by its byte; `None` for a bad escape or
/// bytes that are not UTF-8.
fn percent_decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'%' {
            let hex = text.get(at + 1..at + 3)?;
            if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            out.push(u8::from_str_radix(hex, 16).ok()?);
            at += 3;
        } else {
            out.push(bytes[at]);
            at += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn is_unix_socket(host: &Host) -> bool {
    match host {
        #[cfg(unix)]
        Host::Unix(_) => true,
        Host::Tcp(_) => false,
    }
}

/// A Unix socket or a loopback IP address literal (`127.0.0.0/8`, `::1`).
/// A host name, `localhost` included, is not local.
fn is_local_host(host: &Host) -> bool {
    match host {
        #[cfg(unix)]
        Host::Unix(_) => true,
        Host::Tcp(name) => name.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback()),
    }
}

/// A failed connector call, with fixed text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectorError {
    /// A CA file with `disable`.
    CaFileWithoutTls,
    /// The CA file did not open as a regular file. A read error after
    /// the open is `CaFileInvalid`.
    CaFileUnreadable,
    /// The CA file has no certificate section (it is empty or has only
    /// other sections, which are skipped), has a malformed certificate
    /// section, gives a read error while the sections are parsed, or
    /// has a certificate that does not load as a root.
    CaFileInvalid,
    /// The rustls config did not build.
    TlsSetup,
    /// The host of the URL is not a valid TLS server name.
    InvalidServerName,
    /// A connect call on a connector in `disable` mode.
    TlsDisabled,
    /// The TLS handshake failed. [`Connector::last_failure`] has the class.
    Handshake,
    /// The socket failed during the TLS handshake.
    HandshakeTransport,
}

impl fmt::Display for ConnectorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::CaFileWithoutTls => "a CA file needs TLS mode verify-full",
            Self::CaFileUnreadable => "the CA file is not readable",
            Self::CaFileInvalid => "the CA file has no valid certificate",
            Self::TlsSetup => "TLS setup failed",
            Self::InvalidServerName => "the database host is not a valid TLS server name",
            Self::TlsDisabled => "TLS is off for this connector",
            Self::Handshake | Self::HandshakeTransport => "the TLS handshake failed",
        })
    }
}

impl std::error::Error for ConnectorError {}

pub(crate) fn is_transport(error: &(dyn std::error::Error + 'static)) -> bool {
    error.downcast_ref() == Some(&ConnectorError::HandshakeTransport)
        || error.downcast_ref::<io::Error>().is_some_and(|error| {
            use io::ErrorKind as K;
            let kind = error.kind();
            matches!(kind, K::TimedOut | K::BrokenPipe | K::ConnectionRefused)
                || matches!(kind, K::ConnectionReset | K::ConnectionAborted)
                || matches!(kind, K::NetworkDown | K::NetworkUnreachable)
                || matches!(kind, K::NotConnected | K::HostUnreachable | K::NotFound)
        })
}

/// The class of the last failed handshake. It has no host, name or
/// certificate text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TlsFailure {
    /// The certificate chain does not end at a trusted root.
    Untrusted,
    /// The certificate is not valid for the host of the URL.
    NameMismatch,
    /// The certificate is expired.
    Expired,
    /// Any other handshake failure.
    Other,
}

impl TlsFailure {
    fn code(self) -> u8 {
        match self {
            Self::Untrusted => 1,
            Self::NameMismatch => 2,
            Self::Expired => 3,
            Self::Other => 4,
        }
    }

    fn from_code(code: u8) -> Option<Self> {
        match code {
            1 => Some(Self::Untrusted),
            2 => Some(Self::NameMismatch),
            3 => Some(Self::Expired),
            4 => Some(Self::Other),
            _ => None,
        }
    }

    /// The class of a handshake error: the rustls error inside the I/O error
    /// that `tokio-rustls` returns.
    fn classify(error: &io::Error) -> Self {
        let inner = error
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<rustls::Error>());
        match inner {
            Some(rustls::Error::InvalidCertificate(certificate)) => match certificate {
                CertificateError::UnknownIssuer => Self::Untrusted,
                CertificateError::NotValidForName
                | CertificateError::NotValidForNameContext { .. } => Self::NameMismatch,
                CertificateError::Expired | CertificateError::ExpiredContext { .. } => {
                    Self::Expired
                }
                _ => Self::Other,
            },
            _ => Self::Other,
        }
    }
}

impl fmt::Display for TlsFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Untrusted => "the server certificate is not trusted",
            Self::NameMismatch => "the server certificate is not valid for the database host",
            Self::Expired => "the server certificate is expired",
            Self::Other => "the TLS handshake failed",
        })
    }
}

/// Makes the TLS side of each session. It is `Clone`; clones share one
/// failure cell. In `disable` mode it never starts TLS.
#[derive(Clone)]
pub struct Connector {
    tls: Option<Arc<ClientConfig>>,
    failure: Arc<AtomicU8>,
}

impl fmt::Debug for Connector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Connector")
            .field("tls", &self.tls.is_some())
            .finish_non_exhaustive()
    }
}

impl Connector {
    /// A connector for `mode`. With `verify-full` and no `ca_file` the roots
    /// are the platform's. With a `ca_file` (PEM certificates) the roots are
    /// exactly that file; an empty or invalid file is an error.
    pub fn new(mode: TlsMode, ca_file: Option<&Path>) -> Result<Self, ConnectorError> {
        let tls = match (mode, ca_file) {
            (TlsMode::Disable, Some(_)) => return Err(ConnectorError::CaFileWithoutTls),
            (TlsMode::Disable, None) => None,
            (TlsMode::VerifyFull, ca_file) => Some(Arc::new(client_config(ca_file)?)),
        };
        Ok(Self {
            tls,
            failure: Arc::default(),
        })
    }

    /// The class of the last handshake that failed on this connector or a
    /// clone; `None` when the last handshake succeeded or none has run.
    #[must_use]
    pub fn last_failure(&self) -> Option<TlsFailure> {
        TlsFailure::from_code(self.failure.load(Ordering::Relaxed))
    }
}

/// The rustls client config: the aws-lc-rs provider passed to the builder,
/// the default protocol versions, the platform verifier or the roots of the
/// CA file, and no client certificate.
fn client_config(ca_file: Option<&Path>) -> Result<ClientConfig, ConnectorError> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let builder = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|_| ConnectorError::TlsSetup)?;
    let config = match ca_file {
        Some(path) => builder.with_root_certificates(load_roots(path)?),
        None => builder
            .with_platform_verifier()
            .map_err(|_| ConnectorError::TlsSetup)?,
    };
    Ok(config.with_no_client_auth())
}

/// The certificates of the PEM file `path` as the only roots. The file
/// is opened without blocking and without a controlling terminal: a
/// named pipe with no writer fails with no wait. The opened handle must
/// be a regular file.
fn load_roots(path: &Path) -> Result<RootCertStore, ConnectorError> {
    let mut roots = RootCertStore::empty();
    let file = open_regular(path).map_err(|_| ConnectorError::CaFileUnreadable)?;
    let certificates = CertificateDer::pem_reader_iter(file);
    for certificate in certificates {
        let certificate = certificate.map_err(|_| ConnectorError::CaFileInvalid)?;
        roots
            .add(certificate)
            .map_err(|_| ConnectorError::CaFileInvalid)?;
    }
    if roots.is_empty() {
        return Err(ConnectorError::CaFileInvalid);
    }
    Ok(roots)
}

/// Opens `path` for reading and checks the opened handle.
fn open_regular(path: &Path) -> io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use nix::fcntl::OFlag;
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags((OFlag::O_NONBLOCK | OFlag::O_NOCTTY).bits());
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(file)
}

/// A refused [`Endpoint`] input. The text is fixed; it has no part of the
/// URL, the path or the driver, and the error has no `source`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndpointError {
    /// The URL is refused.
    Url(UrlError),
    /// The connector is refused.
    Connector(ConnectorError),
}

impl fmt::Display for EndpointError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Url(error) => error.fmt(f),
            Self::Connector(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for EndpointError {}

impl From<UrlError> for EndpointError {
    fn from(error: UrlError) -> Self {
        Self::Url(error)
    }
}

impl From<ConnectorError> for EndpointError {
    fn from(error: ConnectorError) -> Self {
        Self::Connector(error)
    }
}

/// A database URL bound to its connector. It is the only public way to
/// connect with a URL: the parsed driver `Config` stays inside it, and every
/// call connects with the connector that was built for the same TLS mode.
/// `Debug` prints `<redacted>`. There is no `Display`, `Clone`, `Serialize`
/// or `PartialEq`.
pub struct Endpoint {
    url: DatabaseUrl,
    connector: Connector,
}

impl fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Endpoint(<redacted>)")
    }
}

impl Endpoint {
    /// Parses `raw_url` for `mode` (see [`UrlError`]) and builds the
    /// connector for the same `mode` and `ca_file` (see [`Connector::new`]).
    ///
    /// # Errors
    ///
    /// A fixed-text [`EndpointError`].
    pub fn new(
        raw_url: &str,
        mode: TlsMode,
        ca_file: Option<&Path>,
    ) -> Result<Self, EndpointError> {
        let url = DatabaseUrl::parse(raw_url, mode)?;
        let connector = Connector::new(mode, ca_file)?;
        Ok(Self { url, connector })
    }

    /// The number of hosts in the URL. The lock and the store choose a
    /// host on their own: with more than one, they can reach different
    /// servers.
    #[must_use]
    pub fn host_count(&self) -> usize {
        self.url.config.get_hosts().len()
    }

    /// The class of the last handshake that failed on this endpoint;
    /// `None` when the last handshake succeeded or none has run.
    #[must_use]
    pub fn last_failure(&self) -> Option<TlsFailure> {
        self.connector.last_failure()
    }

    /// Runs the migrations of `schema` ([`crate::migrate`]). Blocks: call it
    /// off Tokio worker threads.
    ///
    /// # Errors
    ///
    /// A redacted [`MigrateError`].
    pub fn migrate(&self, schema: &str) -> Result<MigrateOutcome, MigrateError> {
        migrate::migrate(&self.url.config, self.connector.clone(), schema)
    }

    /// [`Endpoint::migrate`] under `lock`. When the lock ends, the
    /// running statement is cancelled. The result is
    /// [`MigrateError::LockEnded`] when the lock ended before the
    /// migration returned, also if it succeeded. Blocks: call it off
    /// Tokio worker threads.
    ///
    /// # Errors
    ///
    /// A redacted [`MigrateError`].
    pub fn migrate_watched(
        &self,
        schema: &str,
        lock: &WorkspaceLock,
    ) -> Result<MigrateOutcome, MigrateError> {
        let fence = lock.fence().clone();
        let watch = lock.lost();
        let ended = std::sync::Arc::new(move || fence.is_tripped() || watch.has_changed().is_err());
        let ended: Arc<dyn Fn() -> bool + Send + Sync> = ended;
        migrate::migrate_with(
            &self.url.config,
            self.connector.clone(),
            schema,
            Some((
                ended,
                Arc::new({
                    let connector = self.connector.clone();
                    move || connector.clone()
                }),
            )),
        )
    }

    /// Connects and checks the workspace `schema` ([`crate::open_runtime`]).
    /// Blocks: call it off Tokio worker threads.
    ///
    /// # Errors
    ///
    /// A redacted [`RuntimeOpenError`]; a failed connection is
    /// `RuntimeOpenError::Database`.
    pub fn open_runtime(
        &self,
        schema: &str,
        expected: Option<StoreId>,
    ) -> Result<StoreId, RuntimeOpenError> {
        let mut client = self
            .url
            .config
            .connect(self.connector.clone())
            .map_err(|_| RuntimeOpenError::Database)?;
        open::open_runtime(&mut client, schema, expected)
    }

    /// Takes the lock of the workspace `schema` ([`WorkspaceLock`]) and
    /// never waits for it. Blocks: call it off Tokio worker threads.
    ///
    /// # Errors
    ///
    /// A fixed-text [`LockError`].
    pub fn lock_workspace(&self, schema: &str) -> Result<WorkspaceLock, LockError> {
        WorkspaceLock::take(&self.url.config, &self.connector, schema, TICK, None)
    }

    /// [`Endpoint::lock_workspace`] with a shorter tick, for tests.
    #[cfg(feature = "pg-tests")]
    #[doc(hidden)]
    pub fn lock_workspace_with_tick(
        &self,
        schema: &str,
        tick: std::time::Duration,
    ) -> Result<WorkspaceLock, LockError> {
        WorkspaceLock::take(&self.url.config, &self.connector, schema, tick, None)
    }

    /// [`Endpoint::lock_workspace_with_tick`] with the SQL of check `n`
    /// (from 1) chosen by `probe`, for tests.
    #[cfg(feature = "pg-tests")]
    #[doc(hidden)]
    pub fn lock_workspace_with_probe(
        &self,
        schema: &str,
        tick: std::time::Duration,
        probe: impl Fn(u32) -> String + Send + Sync + 'static,
    ) -> Result<WorkspaceLock, LockError> {
        let probe: crate::lock::Probe = Arc::new(probe);
        WorkspaceLock::take(&self.url.config, &self.connector, schema, tick, Some(probe))
    }

    /// Opens the store of `schema` ([`PgStore::open`]). Blocks: call it off
    /// Tokio worker threads.
    ///
    /// # Errors
    ///
    /// A redacted [`RuntimeOpenError`].
    pub fn open_store(
        &self,
        schema: &str,
        expected: Option<StoreId>,
    ) -> Result<PgStore, RuntimeOpenError> {
        PgStore::open(&self.url.config, self.connector.clone(), schema, expected)
    }

    /// [`Self::open_store`] with a fence from the workspace lock.
    /// Blocks: call off worker threads.
    pub fn open_store_with_fence(
        &self,
        schema: &str,
        expected: Option<StoreId>,
        fence: crate::lock::WriteFence,
    ) -> Result<PgStore, RuntimeOpenError> {
        PgStore::open_with_fence(
            &self.url.config,
            self.connector.clone(),
            schema,
            expected,
            fence,
        )
    }
}

impl<S> MakeTlsConnect<S> for Connector
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    type Stream = TlsStream<S>;
    type TlsConnect = Connect;
    type Error = ConnectorError;

    /// `domain` is the host of the URL. It is the name that the certificate
    /// must be valid for; an IP address is checked against the IP names.
    fn make_tls_connect(&mut self, domain: &str) -> Result<Connect, ConnectorError> {
        let tls = match &self.tls {
            None => None,
            Some(config) => {
                let name = ServerName::try_from(domain.to_owned())
                    .map_err(|_| ConnectorError::InvalidServerName)?;
                Some((TlsConnector::from(Arc::clone(config)), name))
            }
        };
        Ok(Connect {
            tls,
            failure: Arc::clone(&self.failure),
        })
    }
}

/// One session's TLS handshake.
pub struct Connect {
    tls: Option<(TlsConnector, ServerName<'static>)>,
    failure: Arc<AtomicU8>,
}

impl fmt::Debug for Connect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Connect")
            .field("tls", &self.tls.is_some())
            .finish_non_exhaustive()
    }
}

impl<S> TlsConnect<S> for Connect
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    type Stream = TlsStream<S>;
    type Error = ConnectorError;
    type Future = Pin<Box<dyn Future<Output = Result<TlsStream<S>, ConnectorError>> + Send>>;

    fn connect(self, stream: S) -> Self::Future {
        Box::pin(async move {
            let Some((connector, name)) = self.tls else {
                return Err(ConnectorError::TlsDisabled);
            };
            match connector.connect(name, stream).await {
                Ok(stream) => {
                    self.failure.store(0, Ordering::Relaxed);
                    Ok(TlsStream(stream))
                }
                Err(error) => {
                    self.failure
                        .store(TlsFailure::classify(&error).code(), Ordering::Relaxed);
                    let eof = error.kind() == io::ErrorKind::UnexpectedEof;
                    Err(if eof || is_transport(&error) {
                        ConnectorError::HandshakeTransport
                    } else {
                        ConnectorError::Handshake
                    })
                }
            }
        })
    }
}

/// A TLS session over `S`. It reports no channel binding.
pub struct TlsStream<S>(tokio_rustls::client::TlsStream<S>);

impl<S> fmt::Debug for TlsStream<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TlsStream").finish_non_exhaustive()
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncRead for TlsStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncWrite for TlsStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> PgTlsStream for TlsStream<S> {
    fn channel_binding(&self) -> TlsChannelBinding {
        TlsChannelBinding::none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SENTINEL_URL: &str =
        "postgres://sentinel-user-7e7e:sentinel-pass-7e7e@127.0.0.1:1/sentinel-db-7e7e";

    #[test]
    fn debug_prints_no_part_of_the_url() {
        let url = DatabaseUrl::parse(SENTINEL_URL, TlsMode::Disable).unwrap();
        assert_eq!(
            format!("{url:?} {url:#?}"),
            "DatabaseUrl(<redacted>) DatabaseUrl(<redacted>)"
        );
        let endpoint = Endpoint::new(SENTINEL_URL, TlsMode::Disable, None).unwrap();
        assert_eq!(format!("{endpoint:?}"), "Endpoint(<redacted>)");
        assert_eq!(format!("{endpoint:#?}"), "Endpoint(<redacted>)");
        let error =
            Endpoint::new("mysql://sentinel-user-7e7e@h/db", TlsMode::Disable, None).unwrap_err();
        assert_eq!(error, EndpointError::Url(UrlError::NotPostgresUrl));
        assert!(std::error::Error::source(&error).is_none());
        assert!(!format!("{error} {error:?}").contains("sentinel"));
    }

    #[test]
    fn the_config_has_the_forced_options() {
        let config = |raw: &str, mode| DatabaseUrl::parse(raw, mode).unwrap().config;
        let full = config("postgres://u:pw?sslmode=x@h/db", TlsMode::VerifyFull);
        assert_eq!(full.get_password(), Some(b"pw?sslmode=x".as_slice()));
        assert_eq!(full.get_application_name(), Some("fleet-board"));
        assert_eq!(full.get_ssl_mode(), SslMode::Require);
        assert_eq!(full.get_ssl_negotiation(), SslNegotiation::Postgres);
        assert_eq!(full.get_channel_binding(), ChannelBinding::Prefer);
        let named = config(
            "postgres://u@127.0.0.1/db?application_name=mine",
            TlsMode::Disable,
        );
        assert_eq!(named.get_application_name(), Some("mine"));
        assert_eq!(named.get_ssl_mode(), SslMode::Disable);
    }
}
