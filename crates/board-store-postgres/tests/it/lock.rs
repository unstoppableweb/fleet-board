//! The workspace lock: one holder for each schema, for every role,
//! and a release that frees the schema immediately.

use board_store_postgres::{Endpoint, LockError, TlsMode, lock_key};

use crate::{connect::url_of, fixture::Workspace, harness::TestResult};

fn endpoint(config: &postgres::Config) -> Result<Endpoint, Box<dyn std::error::Error>> {
    Ok(Endpoint::new(&url_of(config)?, TlsMode::Disable, None)?)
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
    tokio.block_on(first.release());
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
