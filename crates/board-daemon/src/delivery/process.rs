//! Direct subprocess execution with bounded output and process-group cancellation.

use super::SendStop;
use crate::signal;
use board_core::SignalPid;
use nix::sys::signal::Signal;
use std::{
    os::unix::process::CommandExt as _,
    process::{ExitStatus, Stdio},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::{ChildStderr, ChildStdin, ChildStdout, Command},
    signal::unix::SignalKind,
};

const OUTPUT_CAP: usize = 64 * 1024;
const STDERR_CAP: usize = 8 * 1024;
/// The margin the worker's backstop adds after a channel's own deadline
/// (`attempt_timeout`). The post-exit drain is bounded by that deadline, so
/// it never reaches the backstop: a relay that already exited is never
/// retried because its output was slow.
pub(super) const DRAIN_GRACE: Duration = Duration::from_secs(1);

/// The longest time the own-child waiter sleeps between two reads of the
/// child's state when no SIGCHLD arrives.
const REAP_TICK: Duration = Duration::from_millis(100);

/// How long the worker waits, after an attempt, for the reaps of the
/// children that the attempt dropped, before it records any outcome.
/// Each such child got SIGKILL before its
/// reap started, so it exits at once, and the reap sees that within one
/// SIGCHLD or one [`REAP_TICK`]; only a process stuck in uninterruptible I/O
/// takes longer. 10 s is 100 ticks, far over a normal reap, and it still
/// keeps the worker's slot and the channel's lock for a short time. Past the
/// bound the worker records nothing and leaves the batch in flight.
pub(super) const REAP_BOUND: Duration = Duration::from_secs(10);

/// What one channel attempt started:
/// whether a delivery child was spawned, and the reaps that its dropped
/// children started. The worker runs each attempt inside [`REAP_SCOPE`] and
/// waits for these reaps ([`ReapScope::settle`]) before it records the
/// outcome, so a retry never overlaps a child that is not reaped.
#[derive(Debug, Default)]
pub(super) struct ReapScope(std::sync::Mutex<ScopeState>);

#[derive(Debug, Default)]
struct ScopeState {
    spawned: bool,
    reaps: Vec<tokio::task::JoinHandle<()>>,
}

tokio::task_local! {
    /// A transport attempt or fleet repoint lookup owns its own reap scope.
    pub(super) static REAP_SCOPE: std::sync::Arc<ReapScope>;
}

impl ReapScope {
    fn state(&self) -> std::sync::MutexGuard<'_, ScopeState> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Whether the attempt spawned a delivery child.
    pub(super) fn spawned(&self) -> bool {
        self.state().spawned
    }

    /// How many reaps the scope holds (tests).
    #[cfg(test)]
    pub(super) fn reaps(&self) -> usize {
        self.state().reaps.len()
    }

    /// A scope that holds the given reaps (tests).
    #[cfg(test)]
    pub(super) fn of(reaps: Vec<tokio::task::JoinHandle<()>>) -> Self {
        Self(std::sync::Mutex::new(ScopeState {
            spawned: true,
            reaps,
        }))
    }

    /// Waits for every reap in the scope, for at most [`REAP_BOUND`]. If one
    /// did not end by then, [`Overdue`] holds the reaps still running (async
    /// waits, never a blocking thread), and the caller records nothing.
    pub(super) async fn settle(&self) -> Result<(), Overdue> {
        let mut reaps = std::mem::take(&mut self.state().reaps).into_iter();
        let deadline = tokio::time::Instant::now() + reap_bound();
        while let Some(mut reap) = reaps.next() {
            match tokio::time::timeout_at(deadline, &mut reap).await {
                Ok(Ok(())) => {}
                // A failed reap task: its child is not known to be reaped.
                Ok(Err(_)) => {
                    return Err(Overdue {
                        reaps: reaps.collect(),
                        failed: true,
                    });
                }
                Err(_) => {
                    return Err(Overdue {
                        reaps: std::iter::once(reap).chain(reaps).collect(),
                        failed: false,
                    });
                }
            }
        }
        Ok(())
    }
}

/// The reaps of an attempt that did not end within [`REAP_BOUND`]. The
/// worker keeps the channel `Held` until [`Overdue::wait`] confirms them, so
/// no job of the channel can overlap a child that is not reaped.
#[derive(Debug)]
pub(super) struct Overdue {
    reaps: Vec<tokio::task::JoinHandle<()>>,
    /// A reap task of the attempt already failed (a panic or a
    /// cancellation) in the barrier, so the set can never be confirmed.
    failed: bool,
}

impl Overdue {
    /// Counts unconfirmed reaps, including the barrier's first failure.
    /// Zero confirms that every reap succeeded.
    pub(super) async fn wait(self) -> u64 {
        let mut unresolved = u64::from(self.failed);
        for reap in self.reaps {
            unresolved += u64::from(reap.await.is_err());
        }
        unresolved
    }

    /// An overdue set of the given reaps (tests).
    #[cfg(test)]
    pub(super) fn of(reaps: Vec<tokio::task::JoinHandle<()>>) -> Self {
        Self {
            reaps,
            failed: false,
        }
    }
}

/// Notes in the running attempt's scope that a delivery child was spawned.
fn note_spawn() {
    let _ = REAP_SCOPE.try_with(|scope| scope.state().spawned = true);
}

/// The reap barrier's bound: [`REAP_BOUND`], or a test's.
fn reap_bound() -> Duration {
    #[cfg(test)]
    if let Ok(Some(bound)) = SEAMS.try_with(|seams| seams.bound) {
        return bound;
    }
    REAP_BOUND
}

/// Test seams of the stop and the reap (tests only; set with
/// [`SEAMS`]`.scope` around the code under test).
#[cfg(test)]
#[derive(Debug, Clone, Default)]
pub(super) struct Seams {
    /// A delay in [`Attempt::stop`] after the kill and before the reap.
    pub(super) stop_delay: Duration,
    /// Holds each reap that a dropped child started until it reads `true`.
    pub(super) reap_hold: Option<tokio::sync::watch::Receiver<bool>>,
    /// How many reaps wait on `reap_hold`.
    pub(super) held: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    /// The reap barrier's bound, in place of [`REAP_BOUND`].
    pub(super) bound: Option<Duration>,
    /// How many reads of a dropped child's reap fail with a recoverable
    /// error before the real reads.
    pub(super) reap_errors: usize,
    /// The worker's reservation cap, in place of `MAX_RESERVATIONS`.
    pub(super) cap: Option<usize>,
    /// When set, the worker pauses once between its due query and its wait.
    pub(super) gap: Option<Gap>,
    /// When set, the worker pauses once in its maintenance await, at a pass
    /// where a waiting manual probe can start.
    pub(super) maintenance: Option<Gap>,
    /// When set, the worker pauses once before it reads the cursor for a late
    /// probe whose caller still waits.
    pub(super) late_answer: Option<Gap>,
    /// Sets the shutdown flag after each manual or recovery probe starts.
    pub(super) shutdown_after_probe_start: Option<tokio::sync::watch::Sender<bool>>,
    /// Pauses once before the wait when all manual probe slots are occupied.
    pub(super) full_probe_wait: Option<Gap>,
    /// Gets one message when the reap of a dropped child has ended.
    pub(super) reaped: Option<tokio::sync::mpsc::UnboundedSender<()>>,
    /// Records `claims` at the start of claims, `nudge` for each nudge served
    /// in the pass, `recovery` at each recovery start, and `probe` for each
    /// manual probe counted in the pass's budget.
    pub(super) steps: Option<std::sync::mpsc::Sender<&'static str>>,
    pub(super) lookup_timeout: Option<Duration>,
    pub(super) lookup_reap:
        Option<std::sync::Arc<tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>>>,
    pub(super) credential_read: Option<Gap>,
    pub(super) probe_pause: Option<std::sync::Arc<super::SendPause>>,
    pub(super) probe_elapsed: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// When set, a manual probe reads this instant as its now, so a deadline
    /// check does not depend on the time that passed.
    pub(super) probe_now: Option<tokio::time::Instant>,
    /// When set, the timeouts of an attempt do not fire: its process runs
    /// until it ends.
    pub(super) hold_attempt_timeout: bool,
    pub(super) scheduler: Option<std::sync::Arc<super::tests::SchedulerSeed>>,
    /// Records each wait delay and wake arm of the scheduler loop.
    pub(super) waits: Option<tokio::sync::mpsc::UnboundedSender<WaitEvent>>,
    /// Overrides the maintenance period in milliseconds (default `60_000`).
    pub(super) maintenance_interval_ms: Option<i64>,
    /// Overrides the skipped-head wait duration (default 1 s).
    pub(super) skipped_wait: Option<Duration>,
}

/// One scheduler wait observation (tests only).
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WaitEvent {
    Delay(Duration),
    Wake(&'static str),
}

#[cfg(test)]
pub(super) fn wait_event(event: WaitEvent) {
    if let Some(waits) = seams().waits {
        let _ = waits.send(event);
    }
}

#[cfg(test)]
pub(super) async fn attach_lookup_reap() {
    if let Some(reap) = seams().lookup_reap
        && let Some(reap) = reap.lock().await.take()
    {
        let _ = REAP_SCOPE.try_with(|scope| scope.state().reaps.push(reap));
    }
}

/// A pause of the worker (tests): the worker takes the pair at the pass the
/// seam names, sends on the sender when it pauses, and goes on when the
/// receiver ends.
#[cfg(test)]
pub(super) type Gap = std::sync::Arc<
    std::sync::Mutex<
        Option<(
            tokio::sync::oneshot::Sender<()>,
            tokio::sync::oneshot::Receiver<()>,
        )>,
    >,
>;

/// The test seams of the running task, or none (tests).
#[cfg(test)]
pub(super) fn seams() -> Seams {
    SEAMS.try_with(Clone::clone).unwrap_or_default()
}

#[cfg(test)]
tokio::task_local! {
    pub(super) static SEAMS: Seams;
}

/// Why a process gave no exit status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RunError {
    /// It did not start: `std::process::Command::spawn` failed, so no
    /// program runs.
    Spawn,
    /// It may have started (a pipe setup, stdin write or wait error after
    /// the spawn), or the check stopped the input after a prefix and the
    /// child exited with zero. It was killed and reaped before this
    /// returned, so a retry does not overlap it.
    MaybeStarted,
    /// The transport or command reached its deadline.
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
    pub(super) can_deliver: bool,
    bytes: &'a [u8],
    current: Option<&'a super::SendCheck<'a>>,
    deadline: Option<tokio::time::Instant>,
}

impl<'a> Input<'a> {
    pub(super) const PREFLIGHT: Self = Self {
        can_deliver: false,
        ..Self::plain(&[])
    };

    /// Bytes that hold no stored text: no check.
    pub(super) const fn plain(bytes: &'a [u8]) -> Self {
        Self {
            can_deliver: true,
            bytes,
            current: None,
            deadline: None,
        }
    }

    /// Bytes whose `current` check runs right before the write.
    pub(super) const fn checked(bytes: &'a [u8], current: &'a super::SendCheck<'a>) -> Self {
        Self {
            can_deliver: true,
            bytes,
            current: Some(current),
            deadline: None,
        }
    }

    pub(super) const fn with_deadline(mut self, deadline: tokio::time::Instant) -> Self {
        self.deadline = Some(deadline);
        self
    }
}

/// How a run's input went to the child's stdin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Feed {
    /// No check failed: all the bytes went, or the child closed its stdin.
    Current,
    /// The check failed before the first byte: the child got nothing.
    Stopped(SendStop),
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
            if let Some(check) = input.current
                && let Err(stop) = check.payload(check.disable, input.deadline)
            {
                let feed = if rest.len() == input.bytes.len() {
                    Feed::Stopped(stop)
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

/// Feeds the input and returns the child's outcome.
pub(super) fn settle(
    feed: Feed,
    outcome: Result<ProcessOutput, RunError>,
) -> Result<ProcessOutput, RunError> {
    if let Feed::Stopped(stop) = feed {
        return Err(match stop {
            SendStop::Stale => RunError::Stale,
            SendStop::Timeout => RunError::Timeout,
        });
    }
    // A stop after a prefix with exit zero is maybe_started.
    if feed == Feed::Cut && matches!(&outcome, Ok(output) if output.code == Some(0)) {
        return Err(RunError::MaybeStarted);
    }
    outcome.map(|output| ProcessOutput {
        cut: feed == Feed::Cut,
        ..output
    })
}

pub(super) struct ProcessOutput {
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stdout_complete: bool,
    pub stderr: Vec<u8>,
    /// The check stopped the input.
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
/// sent: the child's own handle ([`OwnChild`], one pid) still kills the
/// direct child, and only its descendants can outlive it. If the delivery
/// child cannot start (std's spawn fails, so no program runs), the guard is
/// unpinned with no group signal ([`ProcessGroup::unpin`]) and the attempt
/// fails without a second spawn.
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
        // The pin runs with an empty environment.
        let mut command = Command::new(program);
        command.env_clear();
        let pin = command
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

    /// Closes the pin's feed as a stopped boardd would, unpinning the group,
    /// and waits for the pin to exit by itself. Only its status leaves the
    /// guard, never its handle (tests).
    #[cfg(test)]
    pub(super) async fn close_feed_and_wait(&mut self) -> std::io::Result<ExitStatus> {
        let mut pin = self
            .pin
            .take()
            .ok_or_else(|| std::io::Error::other("no pin"))?;
        drop(pin.feed.take());
        pin.process.wait().await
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

async fn capture(
    mut pipe: impl AsyncRead + Unpin,
    cap: usize,
    require_complete: bool,
) -> std::io::Result<Option<Vec<u8>>> {
    let mut retained = Vec::new();
    let mut truncated = false;
    // Keep the two capture buffers out of the async state machine (clippy
    // measured the inline version at over 17 KiB per process future).
    let mut buffer = Box::new([0_u8; 8192]);
    loop {
        let read = pipe.read(&mut *buffer).await?;
        if read == 0 {
            break;
        }
        let keep = read.min(cap.saturating_sub(retained.len()));
        truncated |= keep != read;
        retained.extend_from_slice(&buffer[..keep]);
        // Continue draining after the cap: a verbose child cannot deadlock on
        // a full pipe, and retained memory remains bounded.
    }
    Ok((!require_complete || !truncated).then_some(retained))
}

/// The delivery child, ours from its spawn to its reap.
///
/// It holds the std `Child` that `std::process::Command::spawn` returned,
/// so no step after the spawn can lose the child. Only [`reap`] reaps it
/// ([`OwnChild::wait`], or the drop's reap task), through this pid alone
/// (`waitpid` on the child's pid; never `waitpid(-1)`, `0` or a negative
/// pid). Only [`kill_own`] signals it, through std's `Child::kill` (one
/// positive pid, and std sends nothing once it has reaped the child). A drop before
/// the reap (a cancelled attempt) kills the child and gives it to an async
/// reap that joins the attempt's [`REAP_SCOPE`].
#[derive(Debug)]
struct OwnChild {
    /// `None` once reaped, or once a read said it is not our child any more.
    child: Option<std::process::Child>,
}

impl OwnChild {
    /// Kills the child while we have not reaped it; else does nothing.
    fn kill(&mut self) {
        if let Some(child) = self.child.as_mut() {
            kill_own(child);
        }
    }

    /// Waits for the child's exit and reaps it ([`reap`]).
    async fn wait(&mut self) -> std::io::Result<ExitStatus> {
        reap(&mut self.child, 0).await
    }
}

/// Sends SIGKILL to our own unreaped child (std's `Child::kill`, one
/// positive pid). A failure is logged as a clean-up failure, with a fixed
/// class and no path or text.
fn kill_own(child: &mut std::process::Child) {
    if child.kill().is_err() {
        tracing::warn!(error_class = "kill", "delivery.cleanup_failed");
    }
}

/// Waits for our own child's exit and reaps it, through its pid alone
/// (`try_wait`: `waitpid` on that pid; never `waitpid(-1)`, `0` or a
/// negative pid). `slot` is `None` once the child is reaped, or once a read
/// said it is not our child any more (`ECHILD`), so it never gets a signal
/// from us after that. It returns only then: any other read error is
/// recoverable and read again, so a return confirms that the child is gone.
/// The SIGCHLD listener is registered before the first read, so each exit
/// wakes a wait; the tick bounds a missed signal. If the listener cannot register (or its stream
/// ends), the tick alone paces the reads: never a blocking wait. `faults`
/// reads fail with a recoverable error first (tests; 0 in production).
pub(super) async fn reap(
    slot: &mut Option<std::process::Child>,
    mut faults: usize,
) -> std::io::Result<ExitStatus> {
    let mut sigchld = tokio::signal::unix::signal(SignalKind::child()).ok();
    loop {
        let child = slot
            .as_mut()
            .ok_or_else(|| std::io::Error::other("the child is already reaped"))?;
        let read = if faults > 0 {
            faults -= 1;
            Err(std::io::Error::from_raw_os_error(
                nix::errno::Errno::EINTR as i32,
            ))
        } else {
            child.try_wait()
        };
        match read {
            Ok(Some(status)) => {
                *slot = None;
                return Ok(status);
            }
            Ok(None) => {}
            Err(error) if error.raw_os_error() == Some(nix::errno::Errno::ECHILD as i32) => {
                *slot = None;
                return Err(error);
            }
            Err(_) => tracing::warn!(error_class = "wait", "delivery.reap_retried"),
        }
        let tick = tokio::time::sleep(REAP_TICK);
        let ended = if let Some(listener) = sigchld.as_mut() {
            tokio::select! {
                got = listener.recv() => got.is_none(),
                () = tick => false,
            }
        } else {
            tick.await;
            false
        };
        if ended {
            sigchld = None;
        }
    }
}

impl Drop for OwnChild {
    /// A drop before the reap (a cancelled attempt, for example cut by the
    /// worker's backstop): kill the child, then reap it in an async task
    /// that joins the attempt's [`REAP_SCOPE`], so the worker waits for it
    /// before it records the outcome.
    fn drop(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        kill_own(&mut child);
        // With no runtime boardd is exiting: do not wait.
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        #[cfg(test)]
        let seams = seams();
        let task = runtime.spawn(async move {
            #[cfg(test)]
            if let Some(mut hold) = seams.reap_hold {
                seams.held.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let _ = hold.wait_for(|go| *go).await;
            }
            #[cfg(test)]
            let faults = seams.reap_errors;
            #[cfg(not(test))]
            let faults = 0;
            let _ = reap(&mut Some(child), faults).await;
            #[cfg(test)]
            if let Some(reaped) = seams.reaped {
                let _ = reaped.send(());
            }
        });
        // Outside a scope the task runs on its own.
        let _ = REAP_SCOPE.try_with(move |scope| scope.state().reaps.push(task));
    }
}

/// One attempt's group and child. The fields drop in this order, so on a
/// cancellation the group is killed first, then the child.
#[derive(Debug)]
struct Attempt {
    group: Option<ProcessGroup>,
    child: OwnChild,
}

impl Attempt {
    /// Stops the child before the attempt returns an error: the pin guard's
    /// group kill, then the child's own kill, then its reap. The reap waits
    /// at most [`REAP_BOUND`]; past that the child stays in [`OwnChild`],
    /// whose drop gives it to a reap in the attempt's scope.
    async fn stop(&mut self) {
        drop(self.group.take());
        self.child.kill();
        #[cfg(test)]
        if let Ok(delay) = SEAMS.try_with(|seams| seams.stop_delay) {
            tokio::time::sleep(delay).await;
        }
        let _ = tokio::time::timeout(REAP_BOUND, self.child.wait()).await;
    }
}

/// The delivery child's pipes, converted for tokio.
pub(super) struct Pipes {
    pub(super) stdin: ChildStdin,
    pub(super) stdout: ChildStdout,
    pub(super) stderr: ChildStderr,
}

impl Pipes {
    /// Takes the child's three pipes; an error if one is missing or cannot
    /// be registered with tokio.
    pub(super) fn take(child: &mut std::process::Child) -> std::io::Result<Self> {
        let missing = || std::io::Error::other("a pipe of the child is missing");
        Ok(Self {
            stdin: ChildStdin::from_std(child.stdin.take().ok_or_else(missing)?)?,
            stdout: ChildStdout::from_std(child.stdout.take().ok_or_else(missing)?)?,
            stderr: ChildStderr::from_std(child.stderr.take().ok_or_else(missing)?)?,
        })
    }
}

/// Runs `command` for a channel of `kind` (`exec` or `fleet`; logged, with
/// no path or text) within `timeout`.
pub(super) async fn run(
    kind: &'static str,
    command: Command,
    input: Input<'_>,
    timeout: Duration,
) -> Result<ProcessOutput, RunError> {
    #[cfg(test)]
    if seams().hold_attempt_timeout {
        return run_until(kind, command, input, std::future::pending()).await;
    }
    // The deadline is absolute and taken before the spawn:
    // a slow spawn counts against the timeout, so the attempt
    // still ends before the worker's backstop.
    let deadline = tokio::time::Instant::now() + timeout;
    run_until(kind, command, input.with_deadline(deadline), async move {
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
    command: Command,
    input: Input<'_>,
    deadline: impl std::future::Future<Output = ()>,
    group: std::io::Result<ProcessGroup>,
) -> Result<ProcessOutput, RunError> {
    run_with_pipes(kind, command, input, deadline, group, Pipes::take).await
}

/// [`run_in_group`] with the step that takes the child's pipes after the
/// spawn (tests: a conversion that fails after the program started).
pub(super) async fn run_with_pipes(
    kind: &'static str,
    command: Command,
    input: Input<'_>,
    deadline: impl std::future::Future<Output = ()>,
    group: std::io::Result<ProcessGroup>,
    pipes: impl FnOnce(&mut std::process::Child) -> std::io::Result<Pipes>,
) -> Result<ProcessOutput, RunError> {
    tokio::pin!(deadline);
    // Without the SIGCHLD handler the kernel could reap the pin by itself,
    // so the attempt fails here, before any spawn.
    let mut group = group.map_err(|error| {
        tracing::warn!(kind, error_class = ?error.kind(), "delivery.spawn_failed");
        RunError::Spawn
    })?;
    // std spawns the child, so we hold it from the start; the pipes are
    // converted for tokio only after the spawn, and an error there stops and
    // reaps the child.
    let mut command = command.into_std();
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // The pin starts first and leads the group; the child joins it. With no
    // pin, the child leads a group of its own.
    command.process_group(group.leader().map_or(0, SignalPid::get));
    let child = command.spawn().map_err(|error| {
        // std reports an exec or `setpgid` error only after it reaped the
        // child, and `posix_spawn` only where that call itself reports the
        // exec error: no program runs (docs/ARCHITECTURE.md §8.5). So the
        // group holds no delivery child: end the pin with no group signal.
        group.unpin();
        // A failed start was retried with no trace: log its
        // class (for example `NotFound`, `PermissionDenied`), never the path.
        tracing::warn!(kind, error_class = ?error.kind(), "delivery.spawn_failed");
        RunError::Spawn
    })?;
    if input.can_deliver {
        note_spawn();
    }
    let mut attempt = Attempt {
        group: Some(group),
        child: OwnChild { child: Some(child) },
    };
    let taken = attempt
        .child
        .child
        .as_mut()
        .map_or_else(|| Err(std::io::Error::other("no child")), pipes);
    let Ok(Pipes {
        stdin,
        stdout,
        stderr,
    }) = taken
    else {
        tracing::warn!(kind, error_class = "setup", "delivery.maybe_started");
        attempt.stop().await;
        return Err(RunError::MaybeStarted);
    };
    // Drain both pipes from the start, so a verbose child never blocks on a
    // full pipe; the readers are tasks so they outlive the deadline race.
    let complete = kind == "fleet";
    let mut stdout_task = tokio::spawn(capture(stdout, OUTPUT_CAP, complete));
    let mut stderr_task = tokio::spawn(capture(stderr, STDERR_CAP, complete));
    // The redaction check runs after the start, right before each write to
    // stdin. A stale payload is not written further: stdin closes,
    // and `settle` decides the outcome once the child is reaped. The exit is
    // our own child's waiter.
    let (exited, feed) = drive(stdin, input, attempt.child.wait(), deadline.as_mut()).await;
    let result = match exited {
        Some(Ok(status)) => {
            // A background descendant in the group can hold the pipes open
            // forever. Kill the group now (it was killed after a fixed 1 s
            // drain before, which dropped the child's output when a helper
            // or a late reader held the pipes): what was
            // written stays readable, and the pipes then close. Only a
            // process that left the group (`setsid`) can hold them longer,
            // and the attempt's own deadline bounds that.
            drop(attempt.group.take());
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
                (None, None)
            };
            tracing::debug!(exit_code = status.code(), "delivery.exec.finished");
            Ok(ProcessOutput {
                code: status.code(),
                stdout_complete: stdout.is_some(),
                stdout: stdout.unwrap_or_default(),
                stderr: stderr.unwrap_or_default(),
                cut: false,
            })
        }
        Some(Err(_)) => {
            // A stdin write or wait error after the start: the program may
            // have run.
            tracing::warn!(kind, error_class = "io", "delivery.maybe_started");
            Err(RunError::MaybeStarted)
        }
        None => Err(RunError::Timeout),
    };
    stdout_task.abort();
    stderr_task.abort();
    // On a timeout or an error the group is killed (grandchildren too), then
    // the direct child, which is reaped before this returns, so a retry
    // never overlaps it. On a cancellation `Attempt`'s drop does the same,
    // and the worker waits for that reap (`ReapScope::settle`) before it
    // records the outcome. After a normal exit the child is reaped.
    if result.is_err() {
        attempt.stop().await;
    }
    settle(feed, result)
}
