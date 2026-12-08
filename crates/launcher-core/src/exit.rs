//! The progress of the app's exit flow, which stops every node before Zeal
//! quits.

use std::sync::atomic::{AtomicBool, Ordering};

/// Records the progress of the exit flow. Atomics only: the flow runs on the
/// event loop thread and in one task.
#[derive(Debug, Default)]
pub struct ExitGuard {
    pub started: AtomicBool,
    pub finished: AtomicBool,
}

/// What launching Zeal again does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Relaunch {
    /// Zeal runs: show its window.
    ShowWindow,
    /// Zeal is quitting, so its window is about to go: restart once the
    /// nodes stopped.
    RestartAfterExit,
}

impl ExitGuard {
    /// What launching Zeal again does at this point of the exit flow.
    pub fn relaunch(&self) -> Relaunch {
        if self.started.load(Ordering::SeqCst) {
            Relaunch::RestartAfterExit
        } else {
            Relaunch::ShowWindow
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launching_again_while_quitting_restarts_after_the_exit() {
        let guard = ExitGuard::default();
        assert_eq!(guard.relaunch(), Relaunch::ShowWindow);
        // Quit from the tray: the exit request is prevented and the nodes stop.
        guard.started.store(true, Ordering::SeqCst);
        assert_eq!(guard.relaunch(), Relaunch::RestartAfterExit);
        // The nodes stopped and the process is exiting.
        guard.finished.store(true, Ordering::SeqCst);
        assert_eq!(guard.relaunch(), Relaunch::RestartAfterExit);
    }
}
