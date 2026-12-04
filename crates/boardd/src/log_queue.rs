//! The daemon's log writer: a bounded queue to one thread that writes stderr.
//!
//! A request never waits for stderr. When stderr is full or blocked, the
//! queue fills and later lines are dropped and counted; the writer thread
//! reports the count, never any text, in one line when stderr takes writes
//! again.

use std::{
    io::Write as _,
    sync::{
        OnceLock,
        atomic::{AtomicU64, Ordering},
        mpsc::{self, RecvTimeoutError, SyncSender, TrySendError},
    },
    time::{Duration, Instant},
};

/// Lines the queue holds before it drops new ones.
const CAPACITY: usize = 1024;

enum Entry {
    Line(Vec<u8>),
    /// Answered once every line queued before it has been written.
    Flush(SyncSender<()>),
}

static QUEUE: OnceLock<SyncSender<Entry>> = OnceLock::new();
static DROPPED: AtomicU64 = AtomicU64::new(0);

/// Starts the writer thread. The daemon does not start without it.
pub(crate) fn start() -> std::io::Result<()> {
    let (sender, receiver) = mpsc::sync_channel(CAPACITY);
    std::thread::Builder::new()
        .name("boardd-log".into())
        .spawn(move || {
            loop {
                // A timeout reports drops that no later line would wake.
                match receiver.recv_timeout(Duration::from_secs(1)) {
                    Ok(Entry::Line(line)) => {
                        write_stderr(&line);
                        report_dropped();
                    }
                    Ok(Entry::Flush(done)) => {
                        report_dropped();
                        let _ = std::io::stderr().flush();
                        let _ = done.send(());
                    }
                    Err(RecvTimeoutError::Timeout) => report_dropped(),
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
        })?;
    let _ = QUEUE.set(sender);
    Ok(())
}

/// Waits at most `wait` for the lines queued so far to be written. A blocked
/// stderr never holds the exit for longer.
pub(crate) fn flush(wait: Duration) {
    let Some(queue) = QUEUE.get() else {
        let _ = std::io::stderr().flush();
        return;
    };
    let deadline = Instant::now() + wait;
    let (done, written) = mpsc::sync_channel(1);
    let mut entry = Entry::Flush(done);
    loop {
        match queue.try_send(entry) {
            Ok(()) => break,
            Err(TrySendError::Full(back)) if Instant::now() < deadline => {
                entry = back;
                let left = deadline.saturating_duration_since(Instant::now());
                std::thread::sleep(Duration::from_millis(10).min(left));
            }
            Err(_) => return,
        }
    }
    let _ = written.recv_timeout(deadline.saturating_duration_since(Instant::now()));
}

/// Ignores write errors: a closed or broken stderr never stops the daemon.
fn write_stderr(bytes: &[u8]) -> bool {
    std::io::stderr().write_all(bytes).is_ok()
}

/// Writes the count of dropped lines; keeps the count when the write fails.
fn report_dropped() {
    let count = DROPPED.swap(0, Ordering::Relaxed);
    if count > 0
        && !write_stderr(format!("WARN boardd: log.lines_dropped count={count}\n").as_bytes())
    {
        DROPPED.fetch_add(count, Ordering::Relaxed);
    }
}

/// The log layer's writer: queues each formatted line without blocking.
#[derive(Debug)]
pub(crate) struct QuietStderr;

impl std::io::Write for QuietStderr {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let queued = QUEUE
            .get()
            .is_some_and(|queue| queue.try_send(Entry::Line(buf.to_vec())).is_ok());
        if !queued {
            DROPPED.fetch_add(1, Ordering::Relaxed);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
