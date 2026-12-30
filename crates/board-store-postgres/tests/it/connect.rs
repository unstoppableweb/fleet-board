//! The database URL and the TLS connector. The redaction and connection
//! cases use loopback sockets. The TLS cases use a server (see `tls_env`).

use std::{
    error::Error,
    fmt::Write as _,
    net::TcpListener,
    path::PathBuf,
    sync::atomic::{AtomicU32, Ordering},
};

use board_store::Store;
use board_store_postgres::{
    Connector, ConnectorError, Endpoint, EndpointError, TlsFailure, TlsMode, UrlError,
    store_tests::capture_logs,
};

use crate::{
    fixture::Workspace,
    harness::{TestResult, URL_VAR, local_config},
};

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
    let endpoint = Endpoint::new(&raw, TlsMode::VerifyFull, None)?;
    assert_eq!(format!("{endpoint:?}"), "Endpoint(<redacted>)");
    let connector = Connector::new(TlsMode::VerifyFull, None)?;
    assert_clean("the connector Debug", &format!("{connector:?}"), &port);
    // Each error comes from a real failed connect or a refused input.
    let migrated = endpoint.migrate("sentinel_schema").unwrap_err();
    assert_clean("migrate", &texts(&migrated), &port);
    let runtime = endpoint.open_runtime("sentinel_schema", None).unwrap_err();
    assert_clean("open_runtime", &texts(&runtime), &port);
    let opened = endpoint.open_store("sentinel_schema", None).unwrap_err();
    assert_eq!(opened.to_string(), "PostgreSQL server is unreachable");
    assert_clean("open", &texts(&opened), &port);
    let locked = endpoint.lock_workspace("sentinel_schema").unwrap_err();
    assert_eq!(locked.to_string(), "PostgreSQL server is unreachable");
    assert_clean("lock_workspace", &texts(&locked), &port);
    let bad_port = format!("postgres://{USER}:{PASSWORD}@{HOST}:{PATH}/{DATABASE}");
    let refused = Endpoint::new(&bad_port, TlsMode::VerifyFull, None).unwrap_err();
    assert_eq!(refused, EndpointError::Url(UrlError::Invalid));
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

#[tokio::test]
async fn connection_failures_have_fixed_text() -> TestResult {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    for (code, expected) in [
        ("28P01", "PostgreSQL authentication failed"),
        ("28000", "PostgreSQL authentication failed"),
        ("3D000", "database error"),
        ("57P03", "database error"),
    ] {
        let first = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let second = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let hosts = format!("{},{}", first.local_addr()?, second.local_addr()?);
        let raw = format!("postgresql://{USER}:{PASSWORD}@{hosts}/{DATABASE}?connect_timeout=2");
        let endpoint = Endpoint::new(&raw, TlsMode::Disable, None)?;
        let server = async {
            let (mut socket, _) = first.accept().await?;
            let size = socket.read_u32().await?.saturating_sub(4);
            tokio::io::copy(
                &mut (&mut socket).take(u64::from(size)),
                &mut tokio::io::sink(),
            )
            .await?;
            let payload = format!("SFATAL\0C{code}\0M{USER} {DATABASE}\0\0");
            socket.write_u8(b'E').await?;
            socket.write_u32(u32::try_from(payload.len())? + 4).await?;
            socket.write_all(payload.as_bytes()).await?;
            socket.shutdown().await?;
            if expected == "database error" {
                second.accept().await?;
            }
            Ok::<_, Box<dyn Error>>(())
        };
        let open = tokio::task::spawn_blocking(move || {
            endpoint.open_store("sentinel_schema", None).map(drop)
        });
        let (reply, result) = tokio::join!(
            tokio::time::timeout(std::time::Duration::from_secs(10), server),
            open
        );
        reply??;
        assert_eq!(
            result?.unwrap_err().to_string(),
            expected,
            "SQLSTATE {code}"
        );
        assert!(
            second.into_std()?.accept().is_err(),
            "SQLSTATE {code}: extra connection to the second host"
        );
    }
    Ok(())
}

#[test]
fn url_rules() {
    let parse = |raw: &str, mode| match Endpoint::new(raw, mode, None) {
        Ok(_) => Ok(()),
        Err(EndpointError::Url(error)) => Err(error),
        Err(other) => panic!("{other}"),
    };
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
        (
            "postgres://u@localhost/db",
            plain,
            Err(UrlError::NonLocalPlaintext),
        ),
        (
            "postgres://u@LocalHost/db",
            plain,
            Err(UrlError::NonLocalPlaintext),
        ),
        (
            "postgres://u@127.0.0.1,localhost/db",
            plain,
            Err(UrlError::NonLocalPlaintext),
        ),
        (
            "postgres://u@localhost/db?hostaddr=127.0.0.1",
            plain,
            Err(UrlError::NonLocalPlaintext),
        ),
        ("postgres://u@localhost/db", full, Ok(())),
        (
            "postgres:///db?hostaddr=127.0.0.1",
            full,
            Err(UrlError::HostAddressOnly),
        ),
        (
            "postgres:///db?hostaddr=127.0.0.1",
            plain,
            Err(UrlError::HostAddressOnly),
        ),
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
            format!(
                "postgres://u@h/db?%{:02X}{}=x",
                key.as_bytes()[0],
                &key[1..]
            ),
            format!("postgres://u@h/db?{}=x", key.replace('_', "%5F")),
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
    Open,
}

static SCHEMAS: AtomicU32 = AtomicU32::new(0);

/// A plain-text session to the local server of `raw`, for the schema setup
/// and cleanup of `connect_with`; `None` when `raw` does not name a local
/// server.
fn plain_session(raw: &str) -> Option<postgres::Client> {
    local_config(raw).ok()?.connect(postgres::NoTls).ok()
}

/// Connects with `raw` in `verify-full` and `ca` through the public
/// endpoint: a migrate of a new schema, then `open_runtime` on it. A plain
/// session creates the schema first and drops it afterwards.
fn connect_with(raw: &str, ca: Option<&PathBuf>) -> Result<(), Failed> {
    let endpoint = Endpoint::new(raw, TlsMode::VerifyFull, ca.map(PathBuf::as_path))
        .map_err(|_| Failed::Setup)?;
    let schema = format!(
        "tls_case_{}_{}",
        std::process::id(),
        SCHEMAS.fetch_add(1, Ordering::Relaxed)
    );
    let mut plain = plain_session(raw);
    if let Some(plain) = plain.as_mut() {
        plain
            .batch_execute(&format!(
                "CREATE SCHEMA \"{schema}\"; CREATE TABLE \"{schema}\".migration_lock ()"
            ))
            .map_err(|_| Failed::Setup)?;
    }
    let result = endpoint
        .migrate(&schema)
        .map_err(|error| {
            // The error text is fixed: it holds no part of the URL.
            eprintln!("migrate failed: {error}");
            Failed::Connect(endpoint.last_failure())
        })
        .and_then(|_| {
            endpoint
                .open_runtime(&schema, None)
                .map(drop)
                .map_err(|error| {
                    eprintln!("open failed: {error}");
                    Failed::Open
                })
        });
    if let Some(plain) = plain.as_mut() {
        let _ = plain.batch_execute(&format!("DROP SCHEMA \"{schema}\" CASCADE"));
    }
    result
}

#[test]
fn tls_verifies_the_chain_and_the_name() -> TestResult {
    let Some(env) = tls_env()? else { return Ok(()) };
    assert_eq!(connect_with(&env.url, Some(&env.ca)), Ok(()));
    assert_eq!(
        connect_with(&env.url, Some(&env.wrong_ca)),
        Err(Failed::Connect(Some(TlsFailure::Untrusted)))
    );
    // The platform roots do not include the test authority.
    assert_eq!(
        connect_with(&env.url, None),
        Err(Failed::Connect(Some(TlsFailure::Untrusted)))
    );
    // The host name is not in the certificate; `hostaddr` sends the connection to the server.
    let config = local_config(&env.url)?;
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
    let mut plain = local_config(&raw)?;
    plain.connect_timeout(std::time::Duration::from_secs(10));
    assert!(
        plain.connect(postgres::NoTls).is_ok(),
        "the plain-text server is not reachable"
    );
    // The handshake never starts: no failure class is set.
    assert_eq!(connect_with(&raw, None), Err(Failed::Connect(None)));
    Ok(())
}

/// A URL for the login of `config`: its user, password, loopback host, port
/// and database.
pub(crate) fn url_of(config: &postgres::Config) -> Result<String, Box<dyn Error>> {
    let (Some(user), Some(password), Some(database)) = (
        config.get_user(),
        config.get_password(),
        config.get_dbname(),
    ) else {
        return Err("the login has no user, password or database".into());
    };
    let (Some(postgres::config::Host::Tcp(host)), Some(port)) =
        (config.get_hosts().first(), config.get_ports().first())
    else {
        return Err("the login has no TCP host".into());
    };
    let password = String::from_utf8(password.to_vec())?;
    Ok(format!(
        "postgresql://{user}:{password}@{host}:{port}/{database}"
    ))
}

#[test]
fn the_runtime_role_opens_the_store_over_tls() -> TestResult {
    let Some(env) = tls_env()? else { return Ok(()) };
    let mut server = local_config(&env.url)?;
    server.connect_timeout(std::time::Duration::from_secs(10));
    let workspace = Workspace::new_on(server)?;
    let (mode, ca) = (TlsMode::VerifyFull, Some(env.ca.as_path()));
    let owner = Endpoint::new(&url_of(&workspace.migrator_config())?, mode, ca)?;
    owner.migrate(&workspace.schema)?;
    workspace.grant_store_access()?;
    let runtime = Endpoint::new(&url_of(&workspace.runtime_config())?, mode, ca)?;
    let store_id = runtime.open_runtime(&workspace.schema, None)?;
    let store = runtime.open_store(&workspace.schema, Some(store_id))?;
    let tokio = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    tokio.block_on(store.head())?;
    tokio.block_on(store.close())?;
    // The same login over the wrong authority is refused as untrusted.
    let wrong = Endpoint::new(
        &url_of(&workspace.runtime_config())?,
        mode,
        Some(env.wrong_ca.as_path()),
    )?;
    assert!(wrong.open_runtime(&workspace.schema, None).is_err());
    assert_eq!(wrong.last_failure(), Some(TlsFailure::Untrusted));
    Ok(())
}
