//! The database URL and the TLS connector of the PostgreSQL store.
//!
//! The URL is a secret. [`DatabaseUrl`] parses it into a driver `Config`,
//! keeps no copy of the text, and prints `<redacted>`. Every error type here
//! is a fixed-text enum with no `source` and no driver text.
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

use postgres::config::{ChannelBinding, Config, Host, SslMode, SslNegotiation};
use rustls::{CertificateError, ClientConfig, RootCertStore};
use rustls_pki_types::{CertificateDer, ServerName, pem::PemObject};
use rustls_platform_verifier::BuilderVerifierExt;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_postgres::tls::{
    ChannelBinding as TlsChannelBinding, MakeTlsConnect, TlsConnect, TlsStream as PgTlsStream,
};
use tokio_rustls::TlsConnector;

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
    /// `disable` with a host that is not a loopback address, `localhost` or a
    /// Unix socket.
    NonLocalPlaintext,
    /// `verify-full` with a Unix socket host.
    UnixSocketWithTls,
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
                "TLS mode disable needs every host to be a loopback address, localhost or a Unix socket",
            ),
            Self::UnixSocketWithTls => {
                f.write_str("TLS mode verify-full does not support a Unix socket host")
            }
        }
    }
}

impl std::error::Error for UrlError {}

/// A parsed database URL. It keeps the driver `Config` and no copy of the
/// text. `Debug` prints `<redacted>`. There is no `Display`, `Clone`,
/// `Serialize` or `PartialEq`.
pub struct DatabaseUrl {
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
    pub fn parse(raw: &str, mode: TlsMode) -> Result<Self, UrlError> {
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

    /// The driver config. The caller never formats it: its `Debug` text has
    /// the user, the database and the hosts.
    #[must_use]
    pub fn config(&self) -> &Config {
        &self.config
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

/// A Unix socket, `localhost` or a loopback address (`127.0.0.0/8`, `::1`).
fn is_local_host(host: &Host) -> bool {
    match host {
        #[cfg(unix)]
        Host::Unix(_) => true,
        Host::Tcp(name) => {
            name.eq_ignore_ascii_case("localhost")
                || name.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
        }
    }
}

/// A failed connector call, with fixed text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectorError {
    /// A CA file with `disable`.
    CaFileWithoutTls,
    /// The CA file did not open or read.
    CaFileUnreadable,
    /// The CA file has no certificate, or a section that is not one.
    CaFileInvalid,
    /// The rustls config did not build.
    TlsSetup,
    /// The host of the URL is not a valid TLS server name.
    InvalidServerName,
    /// A connect call on a connector in `disable` mode.
    TlsDisabled,
    /// The TLS handshake failed. [`Connector::last_failure`] has the class.
    Handshake,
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
            Self::Handshake => "the TLS handshake failed",
        })
    }
}

impl std::error::Error for ConnectorError {}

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

/// The certificates of the PEM file `path` as the only roots.
fn load_roots(path: &Path) -> Result<RootCertStore, ConnectorError> {
    let mut roots = RootCertStore::empty();
    let certificates =
        CertificateDer::pem_file_iter(path).map_err(|_| ConnectorError::CaFileUnreadable)?;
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
                    Err(ConnectorError::Handshake)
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
