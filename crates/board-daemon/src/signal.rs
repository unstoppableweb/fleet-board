//! The only places in fleet-board's Rust code that send a signal.
//! Each takes a [`SignalPid`], a process id greater than
//! 1, so `kill(0)`, `kill(-1)`, `kill(1)` and a negative group cannot be
//! written. Callers never call `nix`'s `kill` or `killpg` themselves.
use board_core::SignalPid;
use nix::{
    errno::Errno,
    sys::{
        signal::{Signal, kill, killpg},
        wait::WaitStatus,
    },
    unistd::{Pid, getpgid},
};

/// Whether `getpgid` reads the group id of a zombie. Linux does; macOS
/// fails with `ESRCH` for a zombie as for a reaped process.
const ZOMBIE_GROUP_READABLE: bool = cfg!(any(target_os = "linux", target_os = "android"));

/// A process group that the caller made for its own child, the leader.
/// Only [`OwnGroup::check_at_spawn`] makes one, and only
/// [`kill_group`] signals it.
#[derive(Debug)]
pub(crate) struct OwnGroup {
    leader: SignalPid,
}

impl OwnGroup {
    /// Checks once, right after the spawn, that `child` leads a group of its
    /// own: its group id is its pid. The caller started `child` in a new
    /// group (`process_group(0)`) after the SIGCHLD handler was installed, so
    /// the kernel never reaps it by itself. `None` if the check fails.
    pub(crate) fn check_at_spawn(child: &tokio::process::Child) -> Option<Self> {
        let leader = child.id().and_then(SignalPid::from_u32)?;
        let pid = Pid::from_raw(leader.get());
        (getpgid(Some(pid)) == Ok(pid)).then_some(Self { leader })
    }

    /// The group id, which is the leader's pid.
    pub(crate) fn leader(&self) -> SignalPid {
        self.leader
    }
}

/// Sends `signal` to every process in `group`, but only while its leader is
/// ours and not yet reaped by us; the group id is checked at spawn.
///
/// `leader` is the handle of the group's leader, the child that
/// [`OwnGroup::check_at_spawn`] checked. Only this crate calls this, and it
/// takes the group and the handle, so a caller cannot skip a condition.
/// Right before the signal, with nothing between them, this reads three
/// things and sends nothing (`ESRCH`) unless all pass:
/// - our own bookkeeping: tokio still gives the leader's pid, so no `wait`
///   or `try_wait` on its handle has returned an exit status (we have not
///   reaped it). With the SIGCHLD handler installed, the kernel has not
///   reaped it either;
/// - on Linux, an extra check: `waitid` with `WNOWAIT` reads the leader's
///   state without reaping it, and fails (`ECHILD`) for a pid that is not
///   our unreaped child. Running or a zombie both pass. macOS has no such
///   read in `nix`;
/// - the leader's group id (`getpgid`): it must be the leader's own pid.
///   macOS cannot read it for a zombie (`ESRCH`); there the bookkeeping
///   above is the proof that the group is still ours.
///
/// An unreaped leader, running or a zombie, holds its pid, so no other
/// process can get that pid or start a group with that id. If the leader
/// dies between the reads and the signal, it is such a zombie (nothing
/// reaps it before this returns), so the id cannot name another group at
/// the signal.
pub(crate) fn kill_group(
    group: &OwnGroup,
    leader: &tokio::process::Child,
    signal: Signal,
) -> nix::Result<()> {
    let pid = Pid::from_raw(group.leader.get());
    let unreaped = leader.id().and_then(SignalPid::from_u32) == Some(group.leader);
    if !may_signal_group(
        pid,
        unreaped,
        leader_state(pid),
        getpgid(Some(pid)),
        ZOMBIE_GROUP_READABLE,
    ) {
        return Err(Errno::ESRCH);
    }
    killpg(pid, signal)
}

/// The decision of [`kill_group`] from its reads: the leader is not reaped
/// by us (`unreaped`), its state read passes (any state: running, or exited
/// or killed but not reaped), and its group id is its own pid. Where a
/// zombie's group id cannot be read (`zombie_group_readable` is false),
/// `ESRCH` from that read means a zombie, because we have not reaped the
/// leader. Anything else fails closed.
fn may_signal_group(
    leader: Pid,
    unreaped: bool,
    state: nix::Result<WaitStatus>,
    group: nix::Result<Pid>,
    zombie_group_readable: bool,
) -> bool {
    unreaped
        && state.is_ok()
        && match group {
            Ok(id) => id == leader,
            Err(Errno::ESRCH) => !zombie_group_readable,
            Err(_) => false,
        }
}

/// The leader's state, without reaping it.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn leader_state(leader: Pid) -> nix::Result<WaitStatus> {
    use nix::sys::wait::{Id, WaitPidFlag, waitid};
    waitid(
        Id::Pid(leader),
        WaitPidFlag::WEXITED | WaitPidFlag::WNOHANG | WaitPidFlag::WNOWAIT,
    )
}

/// `nix` has no `waitid` on macOS; there our own bookkeeping (the leader is
/// not reaped by us) is the proof, and this read passes.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
#[expect(clippy::unnecessary_wraps, reason = "the signature of the Linux read")]
fn leader_state(_leader: Pid) -> nix::Result<WaitStatus> {
    Ok(WaitStatus::StillAlive)
}

/// Whether a process with this id exists. It sends no signal
/// (`kill(pid, 0)`); `EPERM` means it exists under another user.
#[must_use]
pub fn exists(pid: SignalPid) -> bool {
    !matches!(kill(Pid::from_raw(pid.get()), None), Err(Errno::ESRCH))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A group signal only while the leader is
    /// ours and not yet reaped by us, running or a zombie, and leads its own
    /// group. These cases read nothing and signal nothing.
    #[test]
    fn a_group_signal_needs_an_unreaped_leader_of_its_own_group() {
        let leader = Pid::from_raw(4242);
        let other = Pid::from_raw(4243);
        let running = || Ok(WaitStatus::StillAlive);
        let exited = || Ok(WaitStatus::Exited(leader, 0));
        let killed = || Ok(WaitStatus::Signaled(leader, Signal::SIGKILL, false));
        for readable in [true, false] {
            assert!(may_signal_group(
                leader,
                true,
                running(),
                Ok(leader),
                readable
            ));
            // The leader died first and is not reaped by us (a zombie): it
            // still holds its pid and its group id (Linux reads the group).
            assert!(may_signal_group(
                leader,
                true,
                exited(),
                Ok(leader),
                readable
            ));
            assert!(may_signal_group(
                leader,
                true,
                killed(),
                Ok(leader),
                readable
            ));
            // Reaped by us: never, whatever the reads say.
            assert!(!may_signal_group(
                leader,
                false,
                running(),
                Ok(leader),
                readable
            ));
            assert!(!may_signal_group(
                leader,
                false,
                exited(),
                Err(Errno::ESRCH),
                readable
            ));
            // Not our unreaped child for the kernel (Linux `ECHILD`).
            assert!(!may_signal_group(
                leader,
                true,
                Err(Errno::ECHILD),
                Ok(leader),
                readable
            ));
            // Another group, or another read error.
            assert!(!may_signal_group(
                leader,
                true,
                running(),
                Ok(other),
                readable
            ));
            assert!(!may_signal_group(
                leader,
                true,
                running(),
                Err(Errno::EPERM),
                readable
            ));
        }
        // A zombie on macOS: no group read, and the bookkeeping is the proof.
        assert!(may_signal_group(
            leader,
            true,
            exited(),
            Err(Errno::ESRCH),
            false
        ));
        // On Linux a zombie's group reads, so `ESRCH` means not ours.
        assert!(!may_signal_group(
            leader,
            true,
            exited(),
            Err(Errno::ESRCH),
            true
        ));
    }
}
