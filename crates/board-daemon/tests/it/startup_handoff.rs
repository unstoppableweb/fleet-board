//! The startup handoff keeps a signal that the watcher took after the run won the start.
use board_daemon::startup_handoff::{StartupHandoff, StartupSignal};

#[test]
fn a_signal_the_watcher_took_after_the_run_won_is_kept_once() {
    let handoff = StartupHandoff::new();
    // The run wins the start first; the watcher then takes a signal.
    assert!(handoff.run_takes());
    assert!(!handoff.watcher_takes(StartupSignal::Terminate));
    // The run reads the kept signal once, after the watcher is finished.
    assert_eq!(handoff.take_kept(), Some(StartupSignal::Terminate));
    assert_eq!(handoff.take_kept(), None);
}

#[test]
fn the_watcher_that_wins_owns_the_exit_and_the_run_waits() {
    let handoff = StartupHandoff::new();
    assert!(handoff.watcher_takes(StartupSignal::Interrupt));
    assert!(!handoff.run_takes());
    assert_eq!(handoff.take_kept(), None);
}

#[test]
fn no_signal_leaves_nothing_kept() {
    let handoff = StartupHandoff::new();
    assert!(handoff.run_takes());
    assert_eq!(handoff.take_kept(), None);
}

#[test]
fn two_claims_never_both_win() {
    for _ in 0..200 {
        let handoff = std::sync::Arc::new(StartupHandoff::new());
        let watcher = {
            let handoff = std::sync::Arc::clone(&handoff);
            std::thread::spawn(move || handoff.watcher_takes(StartupSignal::Terminate))
        };
        let run = handoff.run_takes();
        let watcher = watcher.join().expect("the watcher thread ends");
        assert!(watcher ^ run, "exactly one side owns the start");
        // A signal is never lost: the watcher exits, or the run holds it.
        assert_eq!(
            handoff.take_kept().is_some(),
            run,
            "a lost watcher keeps its signal for the run"
        );
    }
}
