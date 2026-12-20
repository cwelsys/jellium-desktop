//! The app's shutdown: requested once by whoever ends the app, then followed
//! by the teardown of every subsystem.
//!
//! A failure that ends the app travels as an event to the process entry point,
//! which logs it as it arrives.

use jfn_platform_abi::PlatformError;
use tokio::sync::{mpsc, watch};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Phase {
    Running,
    Requested,
    TearingDown,
}

/// Why the app ends.
#[derive(Debug)]
pub enum Failure {
    /// The log cannot be trusted to carry this one.
    Log(PlatformError),
    Platform(PlatformError),
}

/// The shutdown every subsystem of one app shares. Every clone names the same
/// shutdown, and any thread may request it.
#[derive(Clone, Debug)]
pub struct Shutdown {
    phase: watch::Sender<Phase>,
    failures: mpsc::UnboundedSender<Failure>,
}

impl Shutdown {
    /// The shutdown of a running app, and the failures that will end it.
    #[must_use]
    pub fn new() -> (Self, mpsc::UnboundedReceiver<Failure>) {
        let (failures, failed) = mpsc::unbounded_channel();
        let shutdown = Self {
            phase: watch::Sender::new(Phase::Running),
            failures,
        };
        (shutdown, failed)
    }

    /// Asks the app to shut down; later requests change nothing.
    pub fn request(&self) {
        self.reach(Phase::Requested);
    }

    /// Reports why the app ends and asks it to shut down.
    pub fn fail(&self, error: PlatformError) {
        self.end_with(Failure::Platform(error));
    }

    /// Reports that the log failed and asks the app to shut down.
    pub fn fail_log(&self, error: PlatformError) {
        self.end_with(Failure::Log(error));
    }

    fn end_with(&self, failure: Failure) {
        if let Err(mpsc::error::SendError(Failure::Log(error) | Failure::Platform(error))) =
            self.failures.send(failure)
        {
            // The entry point has closed the log and is about to exit.
            eprintln!("{error}");
        }
        self.request();
    }

    #[must_use]
    pub fn is_requested(&self) -> bool {
        *self.phase.borrow() >= Phase::Requested
    }

    /// Resolves once the shutdown has been requested.
    pub async fn requested(&self) {
        self.reached(Phase::Requested).await;
    }

    /// Tells every subsystem to end.
    pub fn tear_down(&self) {
        self.reach(Phase::TearingDown);
    }

    /// Resolves once subsystems have been told to end.
    pub async fn teardown(&self) {
        self.reached(Phase::TearingDown).await;
    }

    fn reach(&self, next: Phase) {
        self.phase.send_if_modified(|phase| {
            let moved = *phase < next;
            if moved {
                *phase = next;
            }
            moved
        });
    }

    async fn reached(&self, awaited: Phase) {
        let mut phase = self.phase.subscribe();
        while *phase.borrow_and_update() < awaited {
            if phase.changed().await.is_err() {
                return;
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct WindowClose {
    requests: mpsc::UnboundedSender<()>,
    shutdown: Shutdown,
}

impl WindowClose {
    #[must_use]
    pub fn new(shutdown: Shutdown) -> (Self, mpsc::UnboundedReceiver<()>) {
        let (requests, requested) = mpsc::unbounded_channel();
        (Self { requests, shutdown }, requested)
    }

    pub fn request(&self) {
        if self.requests.send(()).is_err() {
            self.shutdown.request();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_close_goes_to_whoever_decides_on_it() {
        let shutdown = Shutdown::new().0;
        let (close, mut requested) = WindowClose::new(shutdown.clone());
        close.request();
        assert_eq!(requested.try_recv(), Ok(()));
        assert!(!shutdown.is_requested());
    }

    #[test]
    fn a_close_nobody_decides_on_shuts_the_app_down() {
        let shutdown = Shutdown::new().0;
        let (close, requested) = WindowClose::new(shutdown.clone());
        drop(requested);
        close.request();
        assert!(shutdown.is_requested());
    }
}
