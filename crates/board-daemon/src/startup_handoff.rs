//! Who ends the start of the daemon: the startup signal watcher or the run
//! itself.
//!
//! One compare-and-swap from open decides the owner; the watcher that loses
//! keeps its signal, and the run reads it once.

use std::sync::atomic::{AtomicU8, Ordering};

const OPEN: u8 = 0;
const WATCHER: u8 = 1;
const RUN: u8 = 2;

/// A signal that the startup watcher takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartupSignal {
    Interrupt,
    Terminate,
}

impl StartupSignal {
    /// The name that the log shows for this signal.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Interrupt => "SIGINT",
            Self::Terminate => "SIGTERM",
        }
    }

    const fn code(self) -> u8 {
        match self {
            Self::Interrupt => 1,
            Self::Terminate => 2,
        }
    }

    fn from_code(code: u8) -> Option<Self> {
        match code {
            1 => Some(Self::Interrupt),
            2 => Some(Self::Terminate),
            _ => None,
        }
    }
}

/// The owner of the start and the signal the watcher kept.
#[derive(Debug)]
pub struct StartupHandoff {
    owner: AtomicU8,
    kept: AtomicU8,
}

impl StartupHandoff {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            owner: AtomicU8::new(OPEN),
            kept: AtomicU8::new(0),
        }
    }

    /// The watcher took `signal`. True: the watcher owns the exit and ends the
    /// process. False: the run owns the start; the signal is kept for it.
    pub fn watcher_takes(&self, signal: StartupSignal) -> bool {
        if self.claim(WATCHER) {
            return true;
        }
        self.kept.swap(signal.code(), Ordering::AcqRel);
        false
    }

    /// The run takes the start. True: the watcher can no longer end the
    /// process, so the caller cancels it. False: the watcher already owns the
    /// exit.
    pub fn run_takes(&self) -> bool {
        self.claim(RUN)
    }

    /// The signal the watcher kept, read once. Call it after the cancelled
    /// watcher has finished, so a store in flight is complete.
    pub fn take_kept(&self) -> Option<StartupSignal> {
        StartupSignal::from_code(self.kept.swap(0, Ordering::AcqRel))
    }

    fn claim(&self, owner: u8) -> bool {
        self.owner
            .compare_exchange(OPEN, owner, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
}

impl Default for StartupHandoff {
    fn default() -> Self {
        Self::new()
    }
}
