//! The disposable server check: the CI-only server answers a read-only
//! query. The fixture refuses a server that is not on this machine before
//! it connects.

use std::{error::Error, net::IpAddr, time::Duration};

use postgres::{Config, NoTls, config::Host};

/// The CI-only connection. Only the `postgres` CI job sets it. No runtime
/// code reads it.
const URL_VAR: &str = "BOARD_TEST_POSTGRES_URL";

type TestResult = Result<(), Box<dyn Error>>;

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
fn local_config(raw: &str) -> Result<Config, String> {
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
fn safe(step: &'static str) -> impl FnOnce(postgres::Error) -> String {
    move |error| {
        let cause = error.code().map_or_else(
            || {
                error
                    .source()
                    .and_then(|source| source.downcast_ref::<std::io::Error>())
                    .map_or_else(|| "no SQLSTATE".to_owned(), |io| format!("{:?}", io.kind()))
            },
            |code| format!("SQLSTATE {}", code.code()),
        );
        format!("{step} failed ({cause})")
    }
}

#[test]
fn the_disposable_server_answers_a_read_only_query() -> TestResult {
    // A missing variable fails the case: the feature is the opt-in, so a
    // run with it never passes without a server.
    let raw = std::env::var(URL_VAR)
        .map_err(|_| format!("{URL_VAR} is not set: this binary needs a disposable server"))?;
    let mut config = local_config(&raw)?;
    config.connect_timeout(Duration::from_secs(10));
    // NoTls only for this disposable fixture: `local_config` refused every
    // server that is not on this machine.
    let mut client = config.connect(NoTls).map_err(safe("connect"))?;
    let mut transaction = client
        .build_transaction()
        .read_only(true)
        .start()
        .map_err(safe("begin read only"))?;
    let one: i32 = transaction
        .query_one("SELECT 1", &[])
        .map_err(safe("select"))?
        .get(0);
    assert_eq!(one, 1);
    let read_only: String = transaction
        .query_one("SHOW transaction_read_only", &[])
        .map_err(safe("show"))?
        .get(0);
    assert_eq!(read_only, "on");
    transaction.rollback().map_err(safe("rollback"))?;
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
        "not a connection string = =",
    ] {
        let error = local_config(raw).err();
        let message = error.as_deref().unwrap_or("accepted");
        assert_ne!(message, "accepted", "a nonlocal value was accepted");
        assert!(!message.contains("fixture"), "the error shows the value");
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
