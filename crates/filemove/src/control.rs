//! Pausing, stopping, and changing the options of a job while it runs.
//!
//! The threads of a job call [`JobControl::checkpoint`] between chunks and [`JobControl::may_start`] between files,
//! and both hold still while the job is paused.

use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use crate::options::TransferOptions;

/// The signals of one job, shared between its threads and whoever controls it.
#[derive(Debug)]
pub struct JobControl {
    /// What the job should do.
    state: Mutex<ControlState>,
    /// Wakes the threads that wait for a change.
    changed: Condvar,
}

/// What a job should do.
#[derive(Debug)]
struct ControlState {
    /// Whether the job holds still.
    paused: bool,
    /// How the job stops, once it was asked to.
    stop: Option<StopMode>,
    /// The options for the files that start next.
    options: TransferOptions,
}

/// How a job stops before every file was handled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopMode {
    /// Finish the files in flight and start no others.
    Drain,
    /// Stop the files in flight too. They leave nothing behind and their sources are kept.
    Cancel,
}

impl JobControl {
    /// Create the control of a job that runs with the given options.
    #[must_use]
    pub const fn new(options: TransferOptions) -> Self {
        Self {
            state: Mutex::new(ControlState {
                paused: false,
                stop: None,
                options,
            }),
            changed: Condvar::new(),
        }
    }

    /// Hold the job still, also in the middle of a file.
    pub fn pause(&self) {
        self.lock().paused = true;
    }

    /// Continue a paused job.
    pub fn resume(&self) {
        self.lock().paused = false;
        self.changed.notify_all();
    }

    /// Finish the files in flight and start no others, also when the job is paused.
    pub fn drain(&self) {
        self.lock().stop.get_or_insert(StopMode::Drain);
        self.changed.notify_all();
    }

    /// Stop the job in the middle of its files.
    pub fn cancel(&self) {
        self.lock().stop = Some(StopMode::Cancel);
        self.changed.notify_all();
    }

    /// Whether the job is held still.
    #[must_use]
    pub fn is_paused(&self) -> bool {
        self.lock().paused
    }

    /// How the job was asked to stop, if it was.
    #[must_use]
    pub fn stop_mode(&self) -> Option<StopMode> {
        self.lock().stop
    }

    /// The options for the files that start next.
    #[must_use]
    pub fn options(&self) -> TransferOptions {
        self.lock().options
    }

    /// Change the options for the files that start next.
    pub fn set_options(&self, options: TransferOptions) {
        self.lock().options = options;
    }

    /// Wait while the job is paused, and return whether the file in flight should continue.
    pub fn checkpoint(&self) -> bool {
        self.wait_while_paused() != Some(StopMode::Cancel)
    }

    /// Wait while the job is paused, and return whether another file may start.
    pub fn may_start(&self) -> bool {
        self.wait_while_paused().is_none()
    }

    /// Wait before another attempt, and return false at once when the job is cancelled.
    pub fn sleep(&self, duration: Duration) -> bool {
        self.changed
            .wait_timeout_while(self.lock(), duration, |state| state.stop != Some(StopMode::Cancel))
            .unwrap_or_else(PoisonError::into_inner)
            .1
            .timed_out()
    }

    /// Wait until the job is not paused or has to stop, and return how it stops.
    fn wait_while_paused(&self) -> Option<StopMode> {
        self.changed
            .wait_while(self.lock(), |state| state.paused && state.stop.is_none())
            .unwrap_or_else(PoisonError::into_inner)
            .stop
    }

    /// Lock the state. A panic in another thread does not make it unusable.
    fn lock(&self) -> MutexGuard<'_, ControlState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod test_job_control {
    use std::sync::mpsc;
    use std::thread;
    use std::time::Instant;

    use super::*;

    /// Long enough for a thread to pass a checkpoint that does not hold it.
    const SETTLE: Duration = Duration::from_millis(50);

    fn control() -> JobControl {
        JobControl::new(TransferOptions::default())
    }

    #[test]
    fn a_running_job_passes_every_check() {
        let control = control();
        assert!(control.checkpoint());
        assert!(control.may_start());
        assert!(control.sleep(Duration::ZERO));
        assert_eq!(control.stop_mode(), None);
    }

    #[test]
    fn a_paused_job_waits_until_it_is_resumed() {
        let control = control();
        control.pause();
        assert!(control.is_paused());
        let (sender, receiver) = mpsc::channel();
        thread::scope(|scope| {
            scope.spawn(|| sender.send(control.checkpoint()).unwrap());
            receiver.recv_timeout(SETTLE).unwrap_err();
            control.resume();
            assert!(receiver.recv().unwrap());
        });
        assert!(!control.is_paused());
    }

    #[test]
    fn draining_finishes_files_and_starts_none_even_when_paused() {
        let control = control();
        control.pause();
        control.drain();
        assert!(control.checkpoint());
        assert!(!control.may_start());
    }

    #[test]
    fn cancelling_wins_over_draining_in_either_order() {
        let first = control();
        first.drain();
        first.cancel();
        assert_eq!(first.stop_mode(), Some(StopMode::Cancel));
        let second = control();
        second.cancel();
        second.drain();
        assert_eq!(second.stop_mode(), Some(StopMode::Cancel));
        assert!(!second.checkpoint());
        assert!(!second.may_start());
    }

    #[test]
    fn cancelling_ends_a_wait() {
        let control = control();
        let started = Instant::now();
        thread::scope(|scope| {
            let sleeping = scope.spawn(|| control.sleep(Duration::from_secs(60)));
            thread::sleep(SETTLE);
            control.cancel();
            assert!(!sleeping.join().unwrap());
        });
        assert!(started.elapsed() < Duration::from_secs(30));
    }

    #[test]
    fn options_can_change_while_the_job_runs() {
        let control = control();
        let options = TransferOptions {
            unattended: true,
            ..control.options()
        };
        control.set_options(options);
        assert_eq!(control.options(), options);
    }
}
