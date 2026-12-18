//! The database URL and the TLS connector. The redaction, URL and error
//! cases need no server: they use a closed loopback port. The TLS cases need
//! a server with TLS (see `tls_env`).

use std::{error::Error, fmt::Write as _, net::TcpListener, path::PathBuf, time::Duration};

use board_store_postgres::{
    Connector, ConnectorError, DatabaseUrl, PgStore, TlsFailure, TlsMode, UrlError, migrate,
    store_tests::capture_logs,
};

use crate::harness::{TestResult, URL_VAR};

const USER: &str = "sentinel-user-7e7e";
const PASSWORD: &str = "sentinel-pass-7e7e";
const DATABASE: &str = "sentinel-db-7e7e";
const HOST: &str = "sentinel-host-7e7e.invalid";
const PATH: &str = "sentinel-path-7e7e";
const SENTINELS: [&str; 5] = [USER, PASSWORD, DATABASE, HOST, PATH];

/// The text of an error and of its whole `source` chain, `Display` and `Debug`.
fn texts(error: &(dyn Error + 'static)) -> String {
    let mut all = format!("{error} {error:?}");
    let mut next = error.source();
    while let Some(source) = next {
        let _ = write!(all, " {source} {source:?}");
        next = source.source();
    }
    all
}

fn assert_clean(what: &str, text: &str, port: &str) {
    for sentinel in SENTINELS.iter().chain(&[port]) {
        assert!(
            !text.contains(sentinel),
            "{what} has a sentinel or the port"
        );
    }
}

/// A loopback port with nothing listening.
fn closed_port() -> Result<String, Box<dyn Error>> {
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    Ok(listener.local_addr()?.port().to_string())
}

#[test]
fn errors_and_logs_hold_no_url_part() -> TestResult {
    let capture = capture_logs()?;
    let port = closed_port()?;
    let raw = format!(
        "postgresql://{USER}:{PASSWORD}@{HOST}:{port}/{DATABASE}?hostaddr=127.0.0.1&connect_timeout=2"
    );
    let url = DatabaseUrl::parse(&raw, TlsMode::VerifyFull)?;
    assert_eq!(format!("{url:?}"), "DatabaseUrl(<redacted>)");
    let connector = Connector::new(TlsMode::VerifyFull, None)?;
    assert_clean("the connector Debug", &format!("{connector:?}"), &port);
    // Each error comes from a real failed connect or a refused input.
    let migrated = migrate(url.config(), connector.clone(), "sentinel_schema").unwrap_err();
    assert_clean("migrate", &texts(&migrated), &port);
    let opened = PgStore::open(url.config(), connector, "sentinel_schema", None).unwrap_err();
    assert_clean("open", &texts(&opened), &port);
    let bad_port = format!("postgres://{USER}:{PASSWORD}@{HOST}:{PATH}/{DATABASE}");
    let refused = DatabaseUrl::parse(&bad_port, TlsMode::VerifyFull).unwrap_err();
    assert_eq!(refused, UrlError::Invalid);
    assert_clean("a refused URL", &texts(&refused), &port);
    let missing = std::path::Path::new("/").join(PATH).join("ca.pem");
    let unreadable = Connector::new(TlsMode::VerifyFull, Some(&missing)).unwrap_err();
    assert_eq!(unreadable, ConnectorError::CaFileUnreadable);
    assert_clean("a CA file error", &texts(&unreadable), &port);
    // The capture works, and has no sentinel from this case.
    log::trace!("capture control 6a6a");
    let text = capture.text();
    assert!(text.contains("capture control 6a6a"), "the capture is off");
    assert_clean("the log", &text, &port);
    Ok(())
}

#[test]
fn url_rules() {
    let parse = |raw: &str, mode| DatabaseUrl::parse(raw, mode).map(|_| ());
    let (full, plain) = (TlsMode::VerifyFull, TlsMode::Disable);
    let sized = |bytes: usize| {
        format!(
            "postgres://u@h/{}",
            "a".repeat(bytes - "postgres://u@h/".len())
        )
    };
    for (raw, mode, want) in [
        ("postgres://u:p@h:5432/db", full, Ok(())),
        ("postgresql://u@h/db\n", full, Ok(())),
        ("postgresql://u@h/db\r\n", full, Ok(())),
        // The password ends at the first `@`: the `?` is part of the password.
        ("postgres://u:pw?sslmode=x@h/db", full, Ok(())),
        ("", full, Err(UrlError::Empty)),
        ("\n", full, Err(UrlError::Empty)),
        ("postgresql://u@h/db\n\n", full, Err(UrlError::Invalid)),
        ("postgres://u@h/d\u{7}b", full, Err(UrlError::Invalid)),
        ("mysql://u@h/db", full, Err(UrlError::NotPostgresUrl)),
        ("host=h user=u", full, Err(UrlError::NotPostgresUrl)),
        ("POSTGRES://u@h/db", full, Err(UrlError::NotPostgresUrl)),
        ("postgres://u@h:notaport/db", full, Err(UrlError::Invalid)),
        ("postgres:///db", full, Err(UrlError::Invalid)),
        (
            "postgres://u@h/db?ssl%GGmode=x",
            full,
            Err(UrlError::Invalid),
        ),
        (
            "postgres://u@db.example.invalid/db",
            plain,
            Err(UrlError::NonLocalPlaintext),
        ),
        (
            "postgres://u@127.0.0.1,db.example.invalid/db",
            plain,
            Err(UrlError::NonLocalPlaintext),
        ),
        (
            "postgres://u@127.0.0.1/db?hostaddr=192.0.2.1",
            plain,
            Err(UrlError::NonLocalPlaintext),
        ),
        (
            "postgres://u@[2001:db8::1]/db",
            plain,
            Err(UrlError::NonLocalPlaintext),
        ),
        ("postgres://u@127.5.5.5:1/db", plain, Ok(())),
        ("postgres://u@[::1]/db", plain, Ok(())),
        ("postgres://u@LocalHost/db", plain, Ok(())),
    ] {
        assert_eq!(parse(raw, mode), want, "{raw:?} in {mode:?}");
    }
    assert_eq!(parse(&sized(4096), full), Ok(()));
    assert_eq!(parse(&sized(4097), full), Err(UrlError::TooLong));
    for key in [
        "sslmode",
        "sslnegotiation",
        "sslrootcert",
        "sslcert",
        "sslkey",
        "channel_binding",
        "target_session_attrs",
    ] {
        for raw in [
            format!("postgres://u@h/db?{key}=x"),
            format!("postgres://u@h/db?connect_timeout=1&{key}=x"),
            format!("postgres://u@h/db?{}=x", key.replacen("ss", "%73s", 1)),
        ] {
            let error = parse(&raw, full).unwrap_err();
            assert!(
                matches!(error, UrlError::ForbiddenOption(name) if name == key),
                "{raw}"
            );
            assert!(error.to_string().contains(&format!("`{key}`")));
        }
    }
    #[cfg(unix)]
    for raw in ["postgres://u@%2Ftmp/db", "postgres://u@/db?host=/tmp"] {
        assert_eq!(parse(raw, full), Err(UrlError::UnixSocketWithTls), "{raw}");
        assert_eq!(parse(raw, plain), Ok(()), "{raw}");
    }
}

#[test]
fn the_parsed_config_has_the_forced_options() -> TestResult {
    let config = |raw: &str, mode| DatabaseUrl::parse(raw, mode).map(|url| url.config().clone());
    let full = config("postgres://u:pw?sslmode=x@h/db", TlsMode::VerifyFull)?;
    assert_eq!(full.get_password(), Some(b"pw?sslmode=x".as_slice()));
    assert_eq!(full.get_application_name(), Some("fleet-board"));
    assert_eq!(format!("{:?}", full.get_ssl_mode()), "Require");
    assert_eq!(format!("{:?}", full.get_ssl_negotiation()), "Postgres");
    let named = config(
        "postgres://u@127.0.0.1/db?application_name=mine",
        TlsMode::Disable,
    )?;
    assert_eq!(named.get_application_name(), Some("mine"));
    assert_eq!(format!("{:?}", named.get_ssl_mode()), "Disable");
    Ok(())
}

#[test]
fn ca_files_are_checked() -> TestResult {
    let folder = tempfile::tempdir()?;
    let write = |name: &str, text: &str| -> std::io::Result<PathBuf> {
        let path = folder.path().join(name);
        std::fs::write(&path, text)?;
        Ok(path)
    };
    let (empty, text) = (
        write("empty.pem", "")?,
        write("text.pem", "not a certificate\n")?,
    );
    let broken = write(
        "broken.pem",
        "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n",
    )?;
    for path in [&empty, &text, &broken] {
        let error = Connector::new(TlsMode::VerifyFull, Some(path)).unwrap_err();
        assert_eq!(error, ConnectorError::CaFileInvalid, "{path:?}");
    }
    let error = Connector::new(TlsMode::Disable, Some(&empty)).unwrap_err();
    assert_eq!(error, ConnectorError::CaFileWithoutTls);
    assert!(
        Connector::new(TlsMode::Disable, None)?
            .last_failure()
            .is_none()
    );
    Ok(())
}

/// The TLS server inputs: its URL, the CA file that signed its certificate
/// and a CA file that did not. The cases skip (with a notice) when none is
/// set and `CI` is unset. A missing input fails when `CI` is set or when
/// only some inputs are set.
struct TlsEnv {
    url: String,
    ca: PathBuf,
    wrong_ca: PathBuf,
}

fn tls_env() -> Result<Option<TlsEnv>, String> {
    let names = [
        "BOARD_TEST_POSTGRES_TLS_URL",
        "BOARD_TEST_POSTGRES_CA_FILE",
        "BOARD_TEST_POSTGRES_WRONG_CA_FILE",
    ];
    let values = names.map(|name| std::env::var(name).ok());
    if values.iter().all(Option::is_none) && std::env::var_os("CI").is_none() {
        eprintln!(
            "skipping the TLS cases: {} and {} are not set",
            names[0], names[1]
        );
        return Ok(None);
    }
    let [Some(url), Some(ca), Some(wrong_ca)] = values else {
        return Err(format!(
            "the TLS cases need {}, {} and {}",
            names[0], names[1], names[2]
        ));
    };
    Ok(Some(TlsEnv {
        url,
        ca: ca.into(),
        wrong_ca: wrong_ca.into(),
    }))
}

/// Where `connect_with` stopped. `Connect` has the connector's failure class.
#[derive(Debug, PartialEq)]
enum Failed {
    Setup,
    Connect(Option<TlsFailure>),
    Query,
}

/// Connects with `raw` in `verify-full` and `ca`, and runs two queries: the
/// result is `SELECT 1` and whether the session uses TLS.
fn connect_with(raw: &str, ca: Option<&PathBuf>) -> Result<(i32, bool), Failed> {
    let url = DatabaseUrl::parse(raw, TlsMode::VerifyFull).map_err(|_| Failed::Setup)?;
    let connector =
        Connector::new(TlsMode::VerifyFull, ca.map(PathBuf::as_path)).map_err(|_| Failed::Setup)?;
    let mut config = url.config().clone();
    config.connect_timeout(Duration::from_secs(10));
    let mut client = config
        .connect(connector.clone())
        .map_err(|_| Failed::Connect(connector.last_failure()))?;
    let one = client
        .query_one("SELECT 1", &[])
        .map_err(|_| Failed::Query)?
        .get(0);
    let sql = "SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()";
    let tls = client
        .query_one(sql, &[])
        .map_err(|_| Failed::Query)?
        .get(0);
    Ok((one, tls))
}

#[test]
fn tls_verifies_the_chain_and_the_name() -> TestResult {
    let Some(env) = tls_env()? else { return Ok(()) };
    assert_eq!(connect_with(&env.url, Some(&env.ca)), Ok((1, true)));
    assert_eq!(
        connect_with(&env.url, Some(&env.wrong_ca)),
        Err(Failed::Connect(Some(TlsFailure::Untrusted)))
    );
    // The host name is not in the certificate; `hostaddr` sends the connection to the server.
    let url = DatabaseUrl::parse(&env.url, TlsMode::VerifyFull)?;
    let config = url.config();
    let (user, port) = (
        config.get_user().unwrap_or("postgres"),
        config.get_ports()[0],
    );
    let other = format!("postgresql://{user}@{HOST}:{port}/postgres?hostaddr=127.0.0.1");
    assert_eq!(
        connect_with(&other, Some(&env.ca)),
        Err(Failed::Connect(Some(TlsFailure::NameMismatch)))
    );
    Ok(())
}

#[test]
fn a_server_without_tls_is_never_used_in_plain_text() -> TestResult {
    let Some(_) = tls_env()? else { return Ok(()) };
    // The plain-text server of the other cases refuses the TLS request.
    let raw = std::env::var(URL_VAR)?;
    let mut plain = DatabaseUrl::parse(&raw, TlsMode::Disable)?.config().clone();
    plain.connect_timeout(Duration::from_secs(10));
    assert!(
        plain.connect(postgres::NoTls).is_ok(),
        "the plain-text server is not reachable"
    );
    // The handshake never starts: no failure class is set.
    assert_eq!(connect_with(&raw, None), Err(Failed::Connect(None)));
    Ok(())
}
