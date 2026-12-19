//! Startup progress: each phase before readiness is
//! logged with its elapsed time and written to `run/starting` as
//! `<pid> <phase>`, so a client waiting for readiness can tell a slow but
//! progressing boardd from a hung one, and a failed wait can name the phase.

use std::path::{Path, PathBuf};
use std::time::Instant;

/// The file a starting boardd rewrites at each phase.
pub(crate) const FILE: &str = "starting";

/// The progress record of one starting boardd.
#[derive(Clone)]
pub(crate) struct Startup {
    path: PathBuf,
    began: Instant,
}

impl Startup {
    /// Starts the record and logs the first phase, `init`. Nothing is
    /// written before the run lock is held ([`Startup::phase`] after it): a
    /// boardd that then loses the lock must not overwrite the record of the
    /// one that is starting.
    pub(crate) fn begin(home: &Path) -> Self {
        let startup = Self {
            path: home.join("run").join(FILE),
            began: Instant::now(),
        };
        tracing::info!(phase = "init", elapsed_ms = 0_u64, "daemon.starting");
        startup
    }

    /// Records `phase` (only while this process holds the run lock). Errors
    /// are ignored: progress reporting must never stop a start.
    pub(crate) fn phase(&self, phase: &str) {
        let elapsed_ms = u64::try_from(self.began.elapsed().as_millis()).unwrap_or(u64::MAX);
        tracing::info!(phase, elapsed_ms, "daemon.starting");
        if let Some(run) = self.path.parent() {
            let _ = std::fs::create_dir_all(run);
        }
        let _ = std::fs::write(&self.path, format!("{} {phase}\n", std::process::id()));
    }

    /// Removes the record of a start that ends with an error. Call it
    /// only while this process holds the run lock.
    pub(crate) fn failed(&self) {
        let _ = std::fs::remove_file(&self.path);
    }

    /// Removes the record once discovery is published (readiness has its
    /// own record, `run/daemon.json`).
    pub(crate) fn ready(&self) {
        let elapsed_ms = u64::try_from(self.began.elapsed().as_millis()).unwrap_or(u64::MAX);
        tracing::info!(phase = "ready", elapsed_ms, "daemon.starting");
        let _ = std::fs::remove_file(&self.path);
    }
}
