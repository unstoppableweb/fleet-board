//! The disposable server check: the CI-only server answers a read-only
//! query. The fixture refuses a server that is not on this machine before
//! it connects. This module owns the input and error handling of every
//! connection; `fixture` reuses it. The probe deadline stays here: no test
//! that writes runs under it.

use std::{error::Error, net::IpAddr, sync::mpsc, thread, time::Duration};

use postgres::{Config, NoTls, config::Host};

/// The CI-only connection. Only the `postgres` CI job sets it. No runtime
/// code reads it.
pub(crate) const URL_VAR: &str = "BOARD_TEST_POSTGRES_URL";

/// The limit for the whole probe: the socket, the protocol startup and the
/// queries. The driver's `connect_timeout` covers only the socket.
const DEADLINE: Duration = Duration::from_secs(30);

pub(crate) type TestResult = Result<(), Box<dyn Error>>;

/// Whether `host` is on this machine: a Unix socket folder or a loopback
/// address. A name is refused, because it can resolve to another machine.
fn is_local(host: &Host) -> bool {
    match host {
        #[cfg(unix)]
        Host::Unix(_) => true,
        Host::Tcp(name) => name.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback()),
    }
}

/// Parses the fixture's connection and refuses a server that is not local.
/// An error never includes the connection value.
pub(crate) fn local_config(raw: &str) -> Result<Config, String> {
    let config: Config = raw
        .parse()
        .map_err(|_| format!("{URL_VAR} is not a valid connection string"))?;
    let hosts = config.get_hosts();
    let addresses = config.get_hostaddrs();
    if (hosts.is_empty() && addresses.is_empty())
        || !hosts.iter().all(is_local)
        || !addresses.iter().all(IpAddr::is_loopback)
    {
        return Err(format!(
            "{URL_VAR} must name only a local server (a Unix socket or a loopback address)"
        ));
    }
    Ok(config)
}

/// A driver error as fixed text: the step, plus the SQLSTATE or the I/O
/// error kind. The driver's own message is left out, because a server
/// message can name the role or the database of the connection.
pub(crate) fn safe(step: &'static str) -> impl FnOnce(postgres::Error) -> String {
    move |error| {
        let cause = error.code().map_or_else(
            || {
                error
                    .source()
                    .and_then(|source| source.downcast_ref::<std::io::Error>())
                    .map_or_else(|| "no SQLSTATE".to_owned(), |io| format!("{:?}", io.kind()))
            },
            |code| sqlstate_text(code.code()),
        );
        format!("{step} failed ({cause})")
    }
}

/// `SQLSTATE <code>` only for a code in the protocol's form: five ASCII
/// digits or uppercase letters. The server sends the code, so other text is
/// replaced.
pub(crate) fn sqlstate_text(code: &str) -> String {
    if code.len() == 5
        && code
            .bytes()
            .all(|b| b.is_ascii_digit() || b.is_ascii_uppercase())
    {
        format!("SQLSTATE {code}")
    } else {
        "an invalid SQLSTATE".to_owned()
    }
}

/// The fixture server from [`URL_VAR`], checked by [`local_config`].
pub(crate) fn server_config() -> Result<Config, String> {
    // A missing variable fails the case: the feature is the opt-in, so a
    // run with it never passes without a server.
    let raw = std::env::var(URL_VAR)
        .map_err(|_| format!("{URL_VAR} is not set: this binary needs a disposable server"))?;
    let mut config = local_config(&raw)?;
    config.connect_timeout(Duration::from_secs(10));
    Ok(config)
}

/// Connects with `config`. `NoTls` only for this disposable fixture:
/// [`local_config`] refused every server that is not on this machine.
pub(crate) fn connect(config: &Config, step: &'static str) -> Result<postgres::Client, String> {
    config.connect(NoTls).map_err(safe(step))
}

/// Runs `work` on its own thread and waits at most [`DEADLINE`]. After the
/// limit the case fails with fixed text. The blocked thread ends with the
/// test process.
fn within_deadline<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    let (sender, receiver) = mpsc::sync_channel(1);
    thread::spawn(move || {
        let _ = sender.send(work());
    });
    receiver.recv_timeout(DEADLINE).unwrap_or_else(|error| {
        Err(match error {
            mpsc::RecvTimeoutError::Timeout => {
                format!("the server did not answer in {} s", DEADLINE.as_secs())
            }
            mpsc::RecvTimeoutError::Disconnected => "the probe thread stopped".to_owned(),
        })
    })
}

#[test]
fn the_disposable_server_answers_a_read_only_query() -> TestResult {
    let config = server_config()?;
    let (one, read_only) = within_deadline(move || {
        let mut client = connect(&config, "connect")?;
        let mut transaction = client
            .build_transaction()
            .read_only(true)
            .start()
            .map_err(safe("begin read only"))?;
        let one: i32 = transaction
            .query_one("SELECT 1", &[])
            .map_err(safe("select"))?
            .get(0);
        let read_only: String = transaction
            .query_one("SHOW transaction_read_only", &[])
            .map_err(safe("show"))?
            .get(0);
        transaction.rollback().map_err(safe("rollback"))?;
        Ok((one, read_only))
    })?;
    assert_eq!(one, 1);
    assert!(read_only == "on", "the probe transaction is not read only");
    Ok(())
}

#[test]
fn a_server_that_is_not_local_is_refused_before_contact() {
    for raw in [
        "postgresql://fixture@192.0.2.10:5432/postgres",
        "postgresql://fixture@db.example.invalid/postgres",
        "host=localhost user=fixture",
        "host=/tmp hostaddr=192.0.2.10 user=fixture",
        "host=127.0.0.1,192.0.2.10 user=fixture",
        "user=fixture",
    ] {
        let error = local_config(raw).err();
        let message = error.as_deref().unwrap_or("accepted");
        assert_ne!(message, "accepted", "a nonlocal value was accepted");
        assert!(!message.contains("fixture"), "the error shows the value");
    }
    // Local values that cannot parse (an unclosed quote, a port that is not a
    // number). Each holds a fake password marker that must not show.
    for raw in [
        "host=127.0.0.1 user=fixture password='fixture-secret",
        "host=127.0.0.1 user=fixture password=fixture-secret port=fixture-port",
    ] {
        let message = local_config(raw).err().unwrap_or_default();
        assert_eq!(
            message,
            format!("{URL_VAR} is not a valid connection string"),
            "a malformed value did not fail to parse"
        );
        assert!(!message.contains("fixture"), "the error shows the value");
    }
    for (code, expected) in [
        ("40001", "SQLSTATE 40001"),
        ("57P01", "SQLSTATE 57P01"),
        ("4000", "an invalid SQLSTATE"),
        ("40001x", "an invalid SQLSTATE"),
        ("4000a", "an invalid SQLSTATE"),
        ("bad\ntext", "an invalid SQLSTATE"),
    ] {
        assert_eq!(sqlstate_text(code), expected);
    }
    for raw in [
        "postgresql://fixture@127.0.0.1:5432/postgres",
        "host=::1 user=fixture",
    ] {
        assert!(local_config(raw).is_ok(), "a local value was refused");
    }
    #[cfg(unix)]
    assert!(
        local_config("host=/tmp/fb-socket user=fixture").is_ok(),
        "a local Unix socket was refused"
    );
}
