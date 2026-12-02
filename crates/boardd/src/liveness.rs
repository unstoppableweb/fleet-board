//! Liveness records, so a daemon that dies without logging (a `SIGKILL`, an
//! abort) leaves a trace: a heartbeat file in the run directory that a clean
//! shutdown removes. The next start finds a leftover record and logs
//! `daemon.previous_run_unclean` with the window in which the previous run
//! ended (after its last heartbeat, before this start).

use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use board_core::Timestamp;

/// File name of the heartbeat record inside the run directory.
pub(crate) const FILE: &str = "alive";

/// The current run's heartbeat record.
pub(crate) struct Liveness {
    path: PathBuf,
    pid: u32,
    started_at: Timestamp,
}

/// What a previous run left behind.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct PreviousRun {
    pub(crate) pid: Option<u32>,
    pub(crate) started_at: Option<i64>,
    pub(crate) last_alive: Option<i64>,
    /// The run stopped cleanly but couldn't remove its record.
    pub(crate) stopped: bool,
}

impl Liveness {
    pub(crate) fn new(run_dir: &Path, pid: u32, started_at: Timestamp) -> Self {
        Self {
            path: run_dir.join(FILE),
            pid,
            started_at,
        }
    }

    /// Reads and logs a record left by a run that ended without a clean
    /// stop. Call before the first heartbeat replaces it.
    pub(crate) fn report_previous(&self) {
        match std::fs::read_to_string(&self.path) {
            Ok(text) => {
                let previous = parse(&text);
                if previous.stopped {
                    tracing::info!(
                        previous_pid = ?previous.pid,
                        "daemon.previous_run_record_left"
                    );
                    return;
                }
                tracing::warn!(
                    previous_pid = ?previous.pid,
                    previous_started_at_ms = ?previous.started_at,
                    previous_last_alive_ms = ?previous.last_alive,
                    "daemon.previous_run_unclean"
                );
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => tracing::warn!(error = %error, "daemon.liveness_read_failed"),
        }
    }

    /// Writes the record with the current time, atomically (a temporary file
    /// renamed over the record), so a reader never sees half a record.
    pub(crate) fn beat(&self) -> std::io::Result<()> {
        let temporary = self.path.with_extension("tmp");
        {
            let mut file = std::fs::File::create(&temporary)?;
            write!(
                file,
                "pid={}\nstarted_at={}\nlast_alive={}\n",
                self.pid,
                self.started_at.0,
                Timestamp::now().0
            )?;
        }
        std::fs::rename(&temporary, &self.path)
    }

    /// Removes the record on a clean stop. If it can't be removed (a
    /// read-only run directory), marks it stopped in place instead, so the
    /// next start doesn't report a clean stop as an unclean end.
    pub(crate) fn clear(&self) {
        match std::fs::remove_file(&self.path) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => {
                tracing::warn!(error = %error, "daemon.liveness_clear_failed");
                let marked = std::fs::OpenOptions::new()
                    .write(true)
                    .truncate(true)
                    .open(&self.path)
                    .and_then(|mut file| write!(file, "pid={}\nstopped=1\n", self.pid));
                if let Err(error) = marked {
                    tracing::warn!(error = %error, "daemon.liveness_mark_failed");
                }
            }
        }
    }
}

/// Removes the record at `path` only if `pid` wrote it. A daemon refused the
/// run-dir lock never owns the record, so a signal to it must leave the
/// running daemon's record alone.
pub(crate) fn remove_if_owned(path: &Path, pid: u32) {
    if let Ok(text) = std::fs::read_to_string(path)
        && parse(&text).pid == Some(pid)
    {
        let _ = std::fs::remove_file(path);
    }
}

/// Parses a record leniently: unknown or malformed lines are skipped, so a
/// record from another build still reports what it can.
fn parse(text: &str) -> PreviousRun {
    let mut previous = PreviousRun {
        pid: None,
        started_at: None,
        last_alive: None,
        stopped: false,
    };
    for line in text.lines() {
        match line.split_once('=') {
            Some(("pid", value)) => previous.pid = value.parse().ok(),
            Some(("started_at", value)) => previous.started_at = value.parse().ok(),
            Some(("last_alive", value)) => previous.last_alive = value.parse().ok(),
            Some(("stopped", value)) => previous.stopped = value == "1",
            _ => {}
        }
    }
    previous
}
