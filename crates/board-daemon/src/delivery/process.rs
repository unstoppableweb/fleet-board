//! Direct subprocess execution with bounded output and process-group cancellation.

use crate::signal;
use board_core::SignalPid;
use nix::sys::signal::Signal;
use std::{process::Stdio, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
    signal::unix::SignalKind,
};

const OUTPUT_CAP: usize = 64 * 1024;
const STDERR_CAP: usize = 8 * 1024;
/// The margin the worker's backstop adds after a channel's own deadline
/// (`attempt_timeout`). The post-exit drain is bounded by that deadline, so
/// it never reaches the backstop: a relay that already exited is never
/// retried because its output was slow.
pub(super) const DRAIN_GRACE: Duration = Duration::from_secs(1);

/// Why a process gave no exit status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RunError {
    /// It could not start (or its pipes could not be set up).
    Spawn,
    /// It ran past its deadline and was killed.
    Timeout,
    /// A comment delete or purge began after the channel's check: stdin
    /// closed without the payload.
    Stale,
}

/// The bytes that a run writes to the child's stdin, and the redaction check
/// that runs after the start, right before each write of them, with no
/// await between the check and the write (ARCHITECTURE §5 "Buffered
/// copies").
#[derive(Clone, Copy)]
pub(super) struct Input<'a> {
    bytes: &'a [u8],
    current: Option<&'a (dyn Fn() -> bool + Sync)>,
}

impl<'a> Input<'a> {
    /// Bytes that hold no stored text: no check.
    pub(super) const fn plain(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            current: None,
        }
    }

    /// Bytes whose `current` check runs right before the write.
    pub(super) const fn checked(bytes: &'a [u8], current: &'a (dyn Fn() -> bool + Sync)) -> Self {
        Self {
            bytes,
            current: Some(current),
        }
    }

    /// Whether the bytes are still current. No await.
    fn is_current(self) -> bool {
        self.current.is_none_or(|current| current())
    }
}

/// How a run's input went to the child's stdin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Feed {
    /// No check failed: all the bytes went, or the child closed its stdin.
    Current,
    /// The check failed before the first byte: the child got nothing.
    Stale,
    /// The check failed after some bytes went: the child can act on them.
    Cut,
}

/// Writes `input` to `writer` and runs its check right before each write
/// that hands bytes to the pipe, with no await between them: a full pipe
/// takes part of the bytes and waits for the rest. When the check fails,
/// the rest of the bytes are not written.
pub(super) async fn write_checked(
    writer: &mut (impl tokio::io::AsyncWrite + Unpin),
    input: Input<'_>,
) -> std::io::Result<Feed> {
    let mut rest = input.bytes;
    std::future::poll_fn(|cx| {
        while !rest.is_empty() {
            if !input.is_current() {
                let feed = if rest.len() == input.bytes.len() {
                    Feed::Stale
                } else {
                    Feed::Cut
                };
                return std::task::Poll::Ready(Ok(feed));
            }
            match std::pin::Pin::new(&mut *writer).poll_write(cx, rest) {
                std::task::Poll::Ready(Ok(0)) => {
                    return std::task::Poll::Ready(Err(std::io::ErrorKind::WriteZero.into()));
                }
                std::task::Poll::Ready(Ok(written)) => rest = &rest[written..],
                std::task::Poll::Ready(Err(error)) => return std::task::Poll::Ready(Err(error)),
                std::task::Poll::Pending => return std::task::Poll::Pending,
            }
        }
        std::task::Poll::Ready(Ok(Feed::Current))
    })
    .await
}

/// The stdin driver of a run: writes `input` to `stdin` with
/// [`write_checked`], closes stdin, and waits for the child's `exit`, until
/// `deadline`. `None`: the deadline came first. Tests drive it with an
/// in-memory pipe and a scripted exit.
pub(super) async fn drive<S>(
    mut stdin: impl tokio::io::AsyncWrite + Unpin,
    input: Input<'_>,
    exit: impl std::future::Future<Output = std::io::Result<S>>,
    deadline: std::pin::Pin<&mut impl std::future::Future<Output = ()>>,
) -> (Option<std::io::Result<S>>, Feed) {
    let mut feed = Feed::Current;
    let fed = &mut feed;
    // The deadline covers writing the input and the child's exit, nothing
    // else: once the direct child has exited, its status is the outcome.
    let exited = tokio::select! {
        biased;
        status = async move {
            // A child may deliberately exit without reading input. BrokenPipe
            // must not hide its exit status (notably EX_TEMPFAIL).
            let write = async move {
                match write_checked(&mut stdin, input).await {
                    Ok(written) => *fed = written,
                    Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => {}
                    Err(error) => return Err(error),
                }
                drop(stdin);
                Ok(())
            };
            tokio::try_join!(write, exit).map(|((), status)| status)
        } => Some(status),
        () = deadline => None,
    };
    (exited, feed)
}

/// A run's outcome once its child is gone: `Stale` when the check failed
/// before the first byte, also after a timeout, so the worker reloads the
/// payload at once. Otherwise the child's own outcome, also after a cut
/// input: the child can have acted on the part it got, so it is never
/// retried as stale. A normal failure retry can still send the whole payload
/// again; a follow-up change closes that.
pub(super) fn settle(
    feed: Feed,
    outcome: Result<ProcessOutput, RunError>,
) -> Result<ProcessOutput, RunError> {
    if feed == Feed::Stale {
        return Err(RunError::Stale);
    }
    outcome.map(|output| ProcessOutput {
        cut: feed == Feed::Cut,
        ..output
    })
}

pub(super) struct ProcessOutput {
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    /// Part of the input went to stdin, then the check failed ([`Feed::Cut`]):
    /// the outcome is the child's own, and the caller sends nothing more.
    pub cut: bool,
}

/// Installs tokio's SIGCHLD handler (once for the process; it stays after
/// the returned stream drops).
pub(super) fn install_child_handler() -> std::io::Result<()> {
    tokio::signal::unix::signal(SignalKind::child()).map(drop)
}

/// The program that pins a delivery child's process group: `cat` reading a
/// pipe whose write end only this guard holds, writing nothing.
const PIN_PROGRAM: &str = "/bin/cat";

/// A delivery child's process group, led by a pin.
///
/// The guard starts the pin first, in a new process group of its own
/// (`process_group(0)`), so the group id is the pin's pid. The delivery
/// child then joins that group at its spawn (`process_group(leader)`), and
/// its descendants inherit it. The guard kills the whole group, to stop
/// descendants that keep the inherited pipes open after the direct child
/// has exited.
///
/// The guard sends a group signal only while the pin is ours and not yet
/// reaped by us; the group id is checked at spawn.
/// Right after the pin starts, [`signal::OwnGroup::check_at_spawn`] checks
/// once that the group id is the pin's pid, or there is no pin. The guard
/// never reaps the pin before the signal, and right before the signal, with
/// nothing between them, [`signal::kill_group`] checks that tokio still
/// gives the pin's pid (no `wait` or `try_wait` returned its status) and
/// reads its group id again where it can, and else sends nothing. A pin
/// that died first is a zombie until the guard reaps it: it still holds its
/// pid and its group id, so the guard still kills the group, on Linux and
/// on macOS. So the reap of the delivery child changes nothing: the group
/// is the pin's.
///
/// The kernel must not reap the pin either: it does that by itself when
/// SIGCHLD is ignored, and boardd can inherit an ignored SIGCHLD. So before
/// the pin starts, the guard installs tokio's SIGCHLD handler (once for the
/// process, never removed), after which the kernel keeps every exited child
/// as a zombie until its own handle reaps it. If the handler cannot be
/// installed, the attempt fails before any spawn.
///
/// The pin's life is tied to boardd: it
/// reads `feed`, a pipe whose write end only this guard holds, and exits at
/// its end of file. So when boardd stops or crashes, the pin exits at once
/// instead of outliving it. The guard keeps `feed` open until after the
/// group signal, and reaps the pin only after that.
///
/// With no pin (it could not start, or the check at spawn failed), the
/// delivery child runs in a new group of its own and no group signal is
/// sent: the child's own handle (`start_kill` on a timeout, then
/// `kill_on_drop`) still kills the direct child, and only its descendants
/// can outlive it. If the delivery child
/// cannot join the pin's group, the guard is unpinned with no group signal
/// ([`ProcessGroup::unpin`]) and the attempt fails without a second spawn.
#[derive(Debug)]
pub(super) struct ProcessGroup {
    pin: Option<Pin>,
}

#[derive(Debug)]
struct Pin {
    process: tokio::process::Child,
    /// The pin's group, checked once at spawn.
    group: signal::OwnGroup,
    /// The write end of the pin's stdin; dropping it ends the pin.
    feed: Option<tokio::process::ChildStdin>,
}

impl ProcessGroup {
    /// Starts the pin, the leader of a new process group. An error means
    /// the SIGCHLD handler could not be installed: the attempt then fails
    /// before any spawn.
    pub(super) fn start(kind: &'static str) -> std::io::Result<Self> {
        Self::start_with(kind, PIN_PROGRAM, install_child_handler)
    }

    /// [`ProcessGroup::start`] with another pin program and SIGCHLD
    /// installer (tests: a pin that cannot start, an install that fails).
    pub(super) fn start_with(
        kind: &'static str,
        program: &str,
        install: impl FnOnce() -> std::io::Result<()>,
    ) -> std::io::Result<Self> {
        // Keeps the kernel from reaping the pin by itself
        // (an inherited ignored SIGCHLD). Fail closed: no pin, no spawn.
        install()?;
        let pin = Command::new(program)
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| {
                tracing::warn!(kind, error_class = ?error.kind(), "delivery.group_unpinned");
            })
            .ok()
            .and_then(|mut process| {
                let Some(group) = signal::OwnGroup::check_at_spawn(&process) else {
                    // Its own handle (`kill_on_drop`, one pid) ends it.
                    tracing::warn!(kind, error_class = "group", "delivery.group_unpinned");
                    return None;
                };
                let feed = process.stdin.take();
                feed.map(|feed| Pin {
                    process,
                    group,
                    feed: Some(feed),
                })
            });
        Ok(Self { pin })
    }

    /// The pin's pid, which is the group id, checked at spawn; a child joins
    /// the group with `process_group(leader)`. `None` with no pin.
    pub(super) fn leader(&self) -> Option<SignalPid> {
        self.pin.as_ref().map(|pin| pin.group.leader())
    }

    /// Ends the pin with no group signal: the group then holds no delivery
    /// child (it could not join). Closing the feed ends the pin, and its own
    /// handle (`kill_on_drop`, one pid) kills it if it still runs; tokio
    /// then reaps it.
    pub(super) fn unpin(&mut self) {
        drop(self.pin.take());
    }

    /// Kills the pin early through its own handle (one pid), without
    /// reaping it (tests: a pin that died first is a zombie).
    #[cfg(test)]
    pub(super) fn kill_pin_early(&mut self) -> std::io::Result<()> {
        match self.pin.as_mut() {
            Some(pin) => pin.process.start_kill(),
            None => Err(std::io::Error::other("no pin")),
        }
    }

    /// Closes the pin's feed as a stopped boardd would, and returns its
    /// handle, unpinning the group (tests: the pin must then exit by itself).
    #[cfg(test)]
    pub(super) fn close_feed(&mut self) -> Option<tokio::process::Child> {
        self.pin.take().map(|mut pin| {
            drop(pin.feed.take());
            pin.process
        })
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        // No unsafe pre_exec hook or shell is involved.
        if let Some(Pin {
            process,
            group,
            feed,
        }) = self.pin.take()
        {
            // The pin is ours and not reaped by us, and its feed is still
            // open, so the group is still the pin's. `kill_group` checks this
            // right before the signal, and else sends nothing.
            let _ = signal::kill_group(&group, &process, Signal::SIGKILL);
            // Only now close the feed, then let tokio reap the killed pin.
            drop(feed);
            drop(process);
        }
    }
}

async fn capture(mut pipe: impl AsyncRead + Unpin, cap: usize) -> std::io::Result<Vec<u8>> {
    let mut retained = Vec::new();
    // Keep the two capture buffers out of the async state machine (clippy
    // measured the inline version at over 17 KiB per process future).
    let mut buffer = Box::new([0_u8; 8192]);
    loop {
        let read = pipe.read(&mut *buffer).await?;
        if read == 0 {
            break;
        }
        let keep = read.min(cap.saturating_sub(retained.len()));
        retained.extend_from_slice(&buffer[..keep]);
        // Continue draining after the cap: a verbose child cannot deadlock on
        // a full pipe, and retained memory remains bounded.
    }
    Ok(retained)
}

/// Runs `command` for a channel of `kind` (`exec` or `fleet`; logged, with
/// no path or text) within `timeout`.
pub(super) async fn run(
    kind: &'static str,
    command: Command,
    input: Input<'_>,
    timeout: Duration,
) -> Result<ProcessOutput, RunError> {
    // The deadline is absolute and taken before the spawn:
    // a slow spawn counts against the timeout, so the attempt
    // still ends before the worker's backstop.
    let deadline = tokio::time::Instant::now() + timeout;
    run_until(kind, command, input, async move {
        tokio::time::sleep_until(deadline).await;
    })
    .await
}

/// Runs against a deadline signal. Production supplies a timer; tests can fire
/// the identical cleanup path only after the descendant-start handshake.
pub(super) async fn run_until(
    kind: &'static str,
    command: Command,
    input: Input<'_>,
    deadline: impl std::future::Future<Output = ()>,
) -> Result<ProcessOutput, RunError> {
    run_in_group(kind, command, input, deadline, ProcessGroup::start(kind)).await
}

/// [`run_until`] with the pin's start result (tests: an install that fails).
pub(super) async fn run_in_group(
    kind: &'static str,
    mut command: Command,
    input: Input<'_>,
    deadline: impl std::future::Future<Output = ()>,
    group: std::io::Result<ProcessGroup>,
) -> Result<ProcessOutput, RunError> {
    tokio::pin!(deadline);
    // Without the SIGCHLD handler the kernel could reap the pin by itself,
    // so the attempt fails here, before any spawn.
    let group = group.map_err(|error| {
        tracing::warn!(kind, error_class = ?error.kind(), "delivery.spawn_failed");
        RunError::Spawn
    })?;
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    // The pin starts first and leads the group; the child joins it.
    // Declared before `child`, so on an early return or a
    // cancellation the guard drops after it and still signals the group.
    let mut group = Some(group);
    let spawned = match group.as_ref().and_then(ProcessGroup::leader) {
        Some(leader) => command
            .process_group(leader.get())
            .spawn()
            .inspect_err(|_| {
                // The child could not join the pin's group. Fail closed: no
                // group signal, and no second spawn in this attempt, because a
                // spawn error can come after the OS started the program (tokio
                // sets up the pipes after the start), so a retry could run the
                // command twice. The worker retries the delivery later.
                if let Some(group) = group.as_mut() {
                    group.unpin();
                }
            }),
        None => command.process_group(0).spawn(),
    };
    // A failed start was retried with no trace: log its
    // class (for example `NotFound`, `PermissionDenied`), never the path.
    let mut child = spawned.map_err(|error| {
        tracing::warn!(kind, error_class = ?error.kind(), "delivery.spawn_failed");
        RunError::Spawn
    })?;
    let setup_failed = || {
        tracing::warn!(kind, error_class = "setup", "delivery.spawn_failed");
        RunError::Spawn
    };
    let stdin = child.stdin.take().ok_or_else(setup_failed)?;
    let stdout = child.stdout.take().ok_or_else(setup_failed)?;
    let stderr = child.stderr.take().ok_or_else(setup_failed)?;
    // Drain both pipes from the start, so a verbose child never blocks on a
    // full pipe; the readers are tasks so they outlive the deadline race.
    let mut stdout_task = tokio::spawn(capture(stdout, OUTPUT_CAP));
    let mut stderr_task = tokio::spawn(capture(stderr, STDERR_CAP));
    // The redaction check runs after the start, right before each write to
    // stdin. A stale payload is not written further: stdin closes, and
    // `settle` decides the outcome once the child is gone.
    let (exited, feed) = drive(stdin, input, child.wait(), deadline.as_mut()).await;
    let timed_out = exited.is_none();
    let result = match exited {
        Some(Ok(status)) => {
            // A background descendant in the group can hold the pipes open
            // forever. Kill the group now (it was killed after a fixed 1 s
            // drain before, which dropped the child's output when a helper
            // or a late reader held the pipes): what was
            // written stays readable, and the pipes then close. Only a
            // process that left the group (`setsid`) can hold them longer,
            // and the attempt's own deadline bounds that.
            drop(group.take());
            let drained = tokio::select! {
                biased;
                both = async { ((&mut stdout_task).await, (&mut stderr_task).await) } => Some(both),
                () = &mut deadline => None,
            };
            let (stdout, stderr) = if let Some((Ok(Ok(stdout)), Ok(Ok(stderr)))) = drained {
                (stdout, stderr)
            } else {
                // The exit status still decides the outcome.
                tracing::warn!(
                    kind,
                    exit_code = status.code(),
                    "delivery.output_dropped: the pipes stayed open past the attempt's deadline"
                );
                (Vec::new(), Vec::new())
            };
            tracing::debug!(exit_code = status.code(), "delivery.exec.finished");
            Some(ProcessOutput {
                code: status.code(),
                stdout,
                stderr,
                cut: false,
            })
        }
        _ => None,
    };
    stdout_task.abort();
    stderr_task.abort();
    // On timeout or cancellation the guard kills the entire group, including
    // grandchildren. The direct child is reaped before returning normally.
    drop(group);
    if let Some(output) = result {
        settle(feed, Ok(output))
    } else {
        // The child's own handle (tokio sends nothing once it is reaped):
        // with no pin, the guard sent no group signal, and a child still
        // running would make this wait unbounded.
        let _ = child.start_kill();
        let _ = child.wait().await;
        // A wait error after the start is reported as a start failure.
        settle(
            feed,
            Err(if timed_out {
                RunError::Timeout
            } else {
                tracing::warn!(kind, error_class = "wait", "delivery.spawn_failed");
                RunError::Spawn
            }),
        )
    }
}
