//! The workspace lock: one holder for each schema, for every role,
//! and a release that frees the schema immediately.

use std::{
    error::Error,
    future::Future,
    io::{Read, Write},
    net::{Shutdown, TcpListener, TcpStream},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use board_store_postgres::{
    Endpoint, LockError, MigrateError, RuntimeOpenError, TlsMode, WriteFence, lock_key,
    lock_probe_sql,
};
use postgres::config::Host;

use crate::{connect::url_of, fixture::Workspace, harness::TestResult};

fn endpoint(config: &postgres::Config) -> Result<Endpoint, Box<dyn std::error::Error>> {
    Ok(Endpoint::new(&url_of(config)?, TlsMode::Disable, None)?)
}

#[test]
fn a_fenced_open_requires_the_workspace_key() -> TestResult {
    let workspace = Workspace::new()?;
    endpoint(&workspace.migrator_config())?.migrate(&workspace.schema)?;
    workspace.grant_store_access()?;
    let runtime = endpoint(&workspace.runtime_config())?;
    let other = runtime.lock_workspace(&format!("{}_b", workspace.schema))?;
    let errors = [WriteFence::new(), other.fence().clone()].map(|fence| {
        runtime
            .open_store_with_fence(&workspace.schema, None, fence)
            .err()
    });
    assert_eq!(errors, [Some(RuntimeOpenError::WorkspaceLockMismatch); 2]);
    Ok(())
}

#[test]
fn one_holder_for_each_schema_and_a_release_frees_it() -> TestResult {
    let workspace = Workspace::new()?;
    let runtime = endpoint(&workspace.runtime_config())?;
    let owner = endpoint(&workspace.migrator_config())?;
    let tokio = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let first = runtime.lock_workspace(&workspace.schema)?;
    // A second holder is refused, also as another role: the lock is per
    // database. `boardd migrate` meets a running daemon.
    assert_eq!(
        runtime.lock_workspace(&workspace.schema).unwrap_err(),
        LockError::Held
    );
    assert_eq!(
        owner.lock_workspace(&workspace.schema).unwrap_err(),
        LockError::Held
    );
    // Another schema in the same database is free.
    let other = format!("{}_b", workspace.schema);
    let second = runtime.lock_workspace(&other)?;
    assert!(
        !tokio.block_on(first.release()),
        "a normal release is no loss"
    );
    let third = runtime.lock_workspace(&workspace.schema)?;
    assert_eq!(
        runtime.lock_workspace("Not-A-Name").unwrap_err(),
        LockError::InvalidSchemaName
    );
    // Drop ends the session and frees the schema, as a killed process
    // does.
    drop(third);
    let mut again = None;
    for _ in 0..100 {
        match owner.lock_workspace(&workspace.schema) {
            Ok(lock) => {
                again = Some(lock);
                break;
            }
            Err(LockError::Held) => std::thread::sleep(std::time::Duration::from_millis(50)),
            Err(error) => return Err(error.into()),
        }
    }
    assert!(again.is_some(), "a dropped lock was never freed");
    tokio.block_on(second.release());
    Ok(())
}

/// `release` ends the session and frees the lock before it returns, and
/// it does not use the blocking pool of the runtime: here the only
/// blocking thread is busy.
#[test]
fn release_frees_the_lock_before_it_returns() -> TestResult {
    let workspace = Workspace::new()?;
    let runtime = endpoint(&workspace.runtime_config())?;
    let tokio = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()?;
    let (free, wait) = std::sync::mpsc::channel::<()>();
    drop(tokio.spawn_blocking(move || {
        let _ = wait.recv();
    }));
    let mut lock = runtime.lock_workspace(&workspace.schema)?;
    for _ in 0..3 {
        // The lock is taken before the release.
        assert_eq!(
            runtime.lock_workspace(&workspace.schema).unwrap_err(),
            LockError::Held
        );
        let released = tokio.block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(10), lock.release()).await
        });
        assert!(released.is_ok(), "release waited for the blocking pool");
        // The first try takes the lock: no polling.
        lock = runtime.lock_workspace(&workspace.schema)?;
    }
    drop(free);
    Ok(())
}

/// The session of the lock of `schema`, as the administrator sees it in
/// `pg_locks`. Other cases run on the same server: the key finds it.
fn lock_pid(admin: &mut postgres::Client, schema: &str) -> Result<i32, Box<dyn Error>> {
    let row = admin.query_one(
        "SELECT pid FROM pg_catalog.pg_locks WHERE locktype = 'advisory' \
         AND objsubid = 1 AND ((classid::bigint << 32) | objid::bigint) = $1",
        &[&lock_key(schema)],
    )?;
    Ok(row.try_get(0)?)
}

/// A session that the server ends is seen within two ticks, and a live
/// one is never reported as ended.
#[test]
fn an_ended_lock_session_is_seen_within_two_ticks() -> TestResult {
    let workspace = Workspace::new()?;
    let runtime = endpoint(&workspace.runtime_config())?;
    let tick = Duration::from_millis(100);
    let lock = runtime.lock_workspace_with_tick(&workspace.schema, tick)?;
    let mut watch = lock.lost();
    thread::sleep(tick * 6);
    assert!(!*watch.borrow(), "a live session was reported as ended");
    let mut admin = workspace.admin()?;
    let pid = lock_pid(&mut admin, &workspace.schema)?;
    let ended: bool = admin
        .query_one("SELECT pg_terminate_backend($1)", &[&pid])?
        .try_get(0)?;
    assert!(ended);
    let tokio = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let bound = tick * 2 + Duration::from_millis(500);
    let seen =
        tokio.block_on(async { tokio::time::timeout(bound, watch.wait_for(|ended| *ended)).await });
    assert!(seen.is_ok(), "the ended session was not seen in time");
    // The lock is free, and release says that the session ended.
    assert!(
        tokio.block_on(lock.release()),
        "release did not see the end"
    );
    tokio.block_on(runtime.lock_workspace(&workspace.schema)?.release());
    Ok(())
}

/// The probe counts the row of its own session only. The session that
/// has the key counts 1. Another session counts 0, also while a third
/// session waits for the key with no grant.
#[test]
fn the_probe_counts_only_the_row_of_its_own_session() -> TestResult {
    let workspace = Workspace::new()?;
    let (key, probe) = (
        lock_key(&workspace.schema),
        lock_probe_sql(lock_key(&workspace.schema)),
    );
    let count = |client: &mut postgres::Client| -> Result<i64, Box<dyn Error>> {
        Ok(client.query_one(&probe, &[])?.try_get(0)?)
    };
    let (mut holder, mut other, mut waiter) =
        (workspace.admin()?, workspace.admin()?, workspace.admin()?);
    holder.execute("SELECT pg_advisory_lock($1)", &[&key])?;
    assert_eq!((count(&mut holder)?, count(&mut other)?), (1, 0));
    let waiting = thread::spawn(move || waiter.execute("SELECT pg_advisory_lock($1)", &[&key]));
    let ungranted = "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' AND NOT granted \
                     AND ((classid::bigint << 32) | objid::bigint) = $1";
    for _ in 0..200 {
        if other.query_one(ungranted, &[&key])?.try_get::<_, i64>(0)? == 1 {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!((count(&mut holder)?, count(&mut other)?), (1, 0));
    holder.execute("SELECT pg_advisory_unlock($1)", &[&key])?;
    waiting.join().map_err(|_| "the waiter panicked")??;
    Ok(())
}

/// The real check loop, driven through failure, success, failure and
/// failure: the lock ends at the second failure in a row, not before.
#[test]
fn the_check_loop_ends_the_lock_at_the_second_failure_in_a_row() -> TestResult {
    let workspace = Workspace::new()?;
    let runtime = endpoint(&workspace.runtime_config())?;
    let (key, checks) = (lock_key(&workspace.schema), Arc::new(AtomicU32::new(0)));
    let (seen, gate) = (Arc::clone(&checks), Arc::new(AtomicBool::new(false)));
    let open = Arc::clone(&gate);
    let tick = Duration::from_millis(100);
    let lock = runtime.lock_workspace_with_probe(&workspace.schema, tick, move |n| {
        seen.store(n, Ordering::SeqCst);
        // Check 4 waits for the test, which asserts on check 3 first.
        let began = Instant::now();
        while n == 4 && !open.load(Ordering::SeqCst) && began.elapsed() < Duration::from_secs(10) {
            thread::sleep(Duration::from_millis(5));
        }
        if matches!(n, 1 | 3 | 4) {
            "SELECT 1 / 0".to_owned()
        } else {
            lock_probe_sql(key)
        }
    })?;
    let mut watch = lock.lost();
    let began = Instant::now();
    while checks.load(Ordering::SeqCst) < 4 {
        assert!(
            began.elapsed() < Duration::from_secs(5),
            "check 4 never ran"
        );
        let changed = watch.has_changed().map_err(|_| "the watch closed")?;
        assert!(
            !changed && !*watch.borrow(),
            "the lock ended before check 4"
        );
        thread::sleep(Duration::from_millis(10));
    }
    gate.store(true, Ordering::SeqCst);
    let tokio = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let ended = tokio
        .block_on(async { tokio::time::timeout(Duration::from_secs(3), watch.changed()).await });
    assert!(matches!(ended, Ok(Ok(()))), "no loss at the second failure");
    assert!(*watch.borrow(), "the watch changed with no loss");
    assert_eq!(
        checks.load(Ordering::SeqCst),
        4,
        "the lock ended at check 4"
    );
    Ok(())
}

/// A lock session that ends during the migration stops it: the result
/// is `LockEnded` in under 4 seconds, not the lock wait timeout of 5
/// seconds. The same holds for a migration after the lock ended.
#[test]
fn a_migration_ends_with_the_lock_session() -> TestResult {
    let workspace = Workspace::new()?;
    let owner = endpoint(&workspace.migrator_config())?;
    let mut admin = workspace.admin()?;
    admin.batch_execute(&format!(
        "BEGIN; LOCK TABLE {}.migration_lock IN ACCESS EXCLUSIVE MODE",
        workspace.schema
    ))?;
    let lock = owner.lock_workspace_with_tick(&workspace.schema, Duration::from_millis(100))?;
    let pid = lock_pid(&mut admin, &workspace.schema)?;
    let begun = Instant::now();
    let result = thread::scope(|scope| -> Result<_, Box<dyn Error>> {
        let migrating = scope.spawn(|| owner.migrate_watched(&workspace.schema, &lock));
        thread::sleep(Duration::from_millis(500));
        admin.execute("SELECT pg_terminate_backend($1)", &[&pid])?;
        Ok(migrating.join().map_err(|_| "the migration panicked")?)
    })?;
    assert!(matches!(result, Err(MigrateError::LockEnded)), "{result:?}");
    assert!(
        begun.elapsed() < Duration::from_secs(4),
        "the migration waited"
    );
    admin.batch_execute("ROLLBACK")?;
    let again = owner.migrate_watched(&workspace.schema, &lock);
    assert!(matches!(again, Err(MigrateError::LockEnded)), "{again:?}");
    // The migration made nothing: it never started.
    let made = format!(
        "SELECT pg_catalog.to_regclass('{}.meta') IS NOT NULL",
        workspace.schema
    );
    assert!(
        !admin.query_one(&made, &[])?.try_get::<_, bool>(0)?,
        "it ran"
    );
    Ok(())
}

/// `release` says that the lock was gone after a loss that no check
/// saw: the tick is too long for a check to run.
#[test]
fn release_says_so_after_a_loss_that_no_check_saw() -> TestResult {
    let workspace = Workspace::new()?;
    let runtime = endpoint(&workspace.runtime_config())?;
    let tick = Duration::from_secs(3600);
    let lock = runtime.lock_workspace_with_tick(&workspace.schema, tick)?;
    let mut admin = workspace.admin()?;
    let pid = lock_pid(&mut admin, &workspace.schema)?;
    admin.execute("SELECT pg_terminate_backend($1)", &[&pid])?;
    for _ in 0..200 {
        if lock_pid(&mut admin, &workspace.schema).is_err() {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    let tokio = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    assert!(
        tokio.block_on(lock.release()),
        "an unseen loss read as clean"
    );
    Ok(())
}

/// A role whose search path has a schema with its own `<<` operator
/// before `pg_catalog` gets the right count: the probe qualifies each
/// name. The lock is not reported as ended.
#[test]
fn a_shadowing_search_path_does_not_change_the_probe() -> TestResult {
    let workspace = Workspace::new()?;
    let runtime = endpoint(&workspace.runtime_config())?;
    let (mut admin, config) = (workspace.admin()?, workspace.runtime_config());
    let role = config.get_user().ok_or("no runtime user")?;
    let shadow = format!("{}_shadow", workspace.schema);
    admin.batch_execute(&format!(
        "CREATE SCHEMA {shadow}; \
         CREATE FUNCTION {shadow}.zero(bigint, integer) RETURNS bigint \
             LANGUAGE sql AS 'SELECT 0::bigint'; \
         CREATE OPERATOR {shadow}.<< (LEFTARG = bigint, RIGHTARG = integer, \
             FUNCTION = {shadow}.zero); \
         GRANT USAGE ON SCHEMA {shadow} TO {role}; \
         ALTER ROLE {role} SET search_path = {shadow}, pg_catalog"
    ))?;
    let tick = Duration::from_millis(100);
    let lock = runtime.lock_workspace_with_tick(&workspace.schema, tick)?;
    thread::sleep(tick * 6);
    let ended = *lock.lost().borrow();
    drop(lock);
    admin.batch_execute(&format!(
        "ALTER ROLE {role} RESET search_path; DROP SCHEMA {shadow} CASCADE"
    ))?;
    assert!(!ended, "a shadowing operator changed the probe");
    Ok(())
}

/// A TCP proxy to the fixture server. While `stall` is set, it drops
/// what both sides send and keeps the sockets open: a peer that never
/// answers.
struct Proxy {
    port: u16,
    stall: Arc<AtomicBool>,
}

impl Proxy {
    fn start(server: &postgres::Config) -> Result<Self, Box<dyn Error>> {
        let (Some(Host::Tcp(host)), Some(port)) =
            (server.get_hosts().first(), server.get_ports().first())
        else {
            return Err("the server has no TCP host".into());
        };
        let server = (host.clone(), *port);
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        let stall = Arc::new(AtomicBool::new(false));
        let proxy = Self {
            port: listener.local_addr()?.port(),
            stall: Arc::clone(&stall),
        };
        thread::spawn(move || {
            for client in listener.incoming().flatten() {
                let Ok(upstream) = TcpStream::connect(&server) else {
                    continue;
                };
                let pairs = [
                    (client.try_clone(), upstream.try_clone()),
                    (Ok(upstream), Ok(client)),
                ];
                for (from, to) in pairs {
                    let (Ok(mut from), Ok(mut to)) = (from, to) else {
                        continue;
                    };
                    let stall = Arc::clone(&stall);
                    thread::spawn(move || {
                        let mut buffer = [0_u8; 4096];
                        while let Ok(count @ 1..) = from.read(&mut buffer) {
                            let sent = stall.load(Ordering::SeqCst)
                                || to.write_all(&buffer[..count]).is_ok();
                            if !sent {
                                break;
                            }
                        }
                        let _ = to.shutdown(Shutdown::Both);
                    });
                }
            }
        });
        Ok(proxy)
    }
}

/// Runs `work` on a new thread and gives up after `bound`.
fn within<T: Send + 'static>(
    bound: Duration,
    work: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let (done, result) = mpsc::channel();
    thread::spawn(move || {
        let _ = done.send(work());
    });
    result.recv_timeout(bound).ok()
}

/// A server that stops answering never holds a call of the lock session
/// past its deadline: not the connect, not a probe, not the unlock.
#[test]
fn a_stalled_server_ends_each_call_of_the_lock_session_at_its_deadline() -> TestResult {
    let workspace = Workspace::new()?;
    let proxy = Proxy::start(&workspace.runtime_config())?;
    let real = workspace.runtime_config();
    let (Some(port), Some(_)) = (real.get_ports().first(), real.get_hosts().first()) else {
        return Err("the server has no port".into());
    };
    let url = url_of(&real)?.replacen(&format!(":{port}/"), &format!(":{}/", proxy.port), 1);
    let url = format!("{url}?connect_timeout=1");
    let through = || Endpoint::new(&url, TlsMode::Disable, None);
    let tokio = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    // 1. A server that accepts and never answers: the connect ends.
    proxy.stall.store(true, Ordering::SeqCst);
    let schema = workspace.schema.clone();
    let endpoint = through()?;
    let taken = within(Duration::from_secs(8), move || {
        endpoint.lock_workspace(&schema).map(drop)
    });
    assert_eq!(
        taken,
        Some(Err(LockError::Connect(RuntimeOpenError::Unreachable)))
    );
    // 2. A probe that never answers ends the session and the lock.
    proxy.stall.store(false, Ordering::SeqCst);
    let tick = Duration::from_millis(100);
    let lock = through()?.lock_workspace_with_tick(&format!("{}_b", workspace.schema), tick)?;
    let mut watch = lock.lost();
    proxy.stall.store(true, Ordering::SeqCst);
    let seen = tokio.block_on(async {
        tokio::time::timeout(Duration::from_secs(8), watch.wait_for(|ended| *ended)).await
    });
    assert!(seen.is_ok(), "the stalled probe never ended");
    tokio.block_on(lock.release());
    // 3. An unlock that never answers ends at the deadline.
    proxy.stall.store(false, Ordering::SeqCst);
    let lock = through()?.lock_workspace(&format!("{}_c", workspace.schema))?;
    proxy.stall.store(true, Ordering::SeqCst);
    let released = tokio
        .block_on(async { tokio::time::timeout(Duration::from_secs(8), lock.release()).await });
    assert!(released.is_ok(), "the unlock hung");
    Ok(())
}

#[test]
fn the_lock_key_is_stable_and_positive() {
    // Guards the lock namespace across versions: two boardd
    // versions must compute the same key for one schema name.
    assert_eq!(lock_key("workspace"), 0x4807_2111_b016_12e9);
    assert_ne!(lock_key("workspace"), lock_key("workspace2"));
    for name in ["a", "workspace", "fbt_1_2_3", "zz_99"] {
        assert!(lock_key(name) >= 0, "{name}: the key is not negative");
    }
}

/// Lock loss trips the write fence and arms the exit watchdog.
#[test]
fn lock_loss_trips_the_fence_and_arms_the_watchdog() -> TestResult {
    let workspace = Workspace::new()?;
    let tick = Duration::from_millis(100);
    let runtime = endpoint(&workspace.runtime_config())?;
    let lock = runtime.lock_workspace_with_tick(&workspace.schema, tick)?;
    let fence = lock.fence().clone();
    let fence_wait = fence.clone();
    let (arm, armed) = mpsc::channel::<()>();
    lock.attach_arm(arm);
    let mut admin = workspace.admin()?;
    let pid = lock_pid(&mut admin, &workspace.schema)?;
    let (sub_tx, sub_rx) = mpsc::channel::<()>();
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let tokio = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    thread::spawn(move || {
        tokio.block_on(async move {
            let mut fut = std::pin::pin!(fence_wait.wait());
            let mut signalled = false;
            std::future::poll_fn(|cx| {
                let poll = fut.as_mut().poll(cx);
                if poll.is_pending() && !signalled {
                    signalled = true;
                    let _ = sub_tx.send(());
                }
                poll
            })
            .await;
            let _ = done_tx.send(());
        });
    });
    assert!(
        sub_rx.recv_timeout(Duration::from_secs(5)).is_ok(),
        "fence waiter did not reach Pending"
    );
    admin.execute("SELECT pg_terminate_backend($1)", &[&pid])?;
    let fence_ok = done_rx.recv_timeout(Duration::from_secs(5)).is_ok();
    assert!(fence_ok, "fence waiter not unblocked");
    assert!(fence.is_tripped(), "fence not tripped after lock loss");
    let arm_ok = armed.recv_timeout(Duration::from_secs(5)).is_ok();
    assert!(arm_ok, "watchdog not armed");
    // Late attach on an already-tripped lock fires immediately.
    let (late_arm, late_armed) = mpsc::channel::<()>();
    lock.attach_arm(late_arm);
    assert!(
        late_armed.recv_timeout(Duration::from_secs(1)).is_ok(),
        "late arm did not fire"
    );
    Ok(())
}
