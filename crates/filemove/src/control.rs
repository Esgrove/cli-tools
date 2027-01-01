//! Pausing, stopping, and changing the options of a job while it runs.
//!
//! The threads of a job call [`JobControl::checkpoint`] between chunks and [`JobControl::may_start`] between files,
//! and both hold still while the job is paused.
//! [`JobControl::stay_awake`] keeps the computer awake for as long as the job works.

use std::fmt::Debug;
use std::io;
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use cli_tools_common::PowerRequest;

use crate::options::TransferOptions;

/// The signals of one job, shared between its threads and whoever controls it.
#[derive(Debug)]
pub struct JobControl {
    /// What the job should do.
    state: Mutex<ControlState>,
    /// Wakes the threads that wait for a change.
    changed: Condvar,
}

/// Keeps the computer awake until it is dropped, except while the job is paused.
#[derive(Debug)]
#[must_use = "the computer may go to sleep again once this is dropped"]
pub struct StayAwake<'a> {
    /// The job that holds the request.
    control: &'a JobControl,
}

/// Asks the operating system to keep the computer awake. Dropping it ends the request.
pub trait WakeRequest: Debug + Send {
    /// Keep the computer awake, or let it go to sleep.
    ///
    /// # Errors
    /// Returns an error if the operating system refuses the change.
    fn set_active(&mut self, is_active: bool) -> io::Result<()>;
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
    /// Keeps the computer awake, while the job has threads that work.
    wake_request: Option<Box<dyn WakeRequest>>,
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
                wake_request: None,
            }),
            changed: Condvar::new(),
        }
    }

    /// Hold the job still, also in the middle of a file.
    pub fn pause(&self) {
        let mut state = self.lock();
        state.paused = true;
        // Nobody is left to tell about an error here, and the job does not depend on the request.
        let _ = state.update_wake_request();
    }

    /// Continue a paused job.
    pub fn resume(&self) {
        let mut state = self.lock();
        state.paused = false;
        let _ = state.update_wake_request();
        drop(state);
        self.changed.notify_all();
    }

    /// Finish the files in flight and start no others, also when the job is paused.
    pub fn drain(&self) {
        let mut state = self.lock();
        state.stop.get_or_insert(StopMode::Drain);
        let _ = state.update_wake_request();
        drop(state);
        self.changed.notify_all();
    }

    /// Stop the job in the middle of its files.
    pub fn cancel(&self) {
        let mut state = self.lock();
        state.stop = Some(StopMode::Cancel);
        let _ = state.update_wake_request();
        drop(state);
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

    /// Keep the computer awake with `request` until the result is dropped.
    ///
    /// A paused job lets it go to sleep, unless the job was also asked to stop and still has files in flight.
    ///
    /// # Errors
    /// Returns an error if the operating system refuses the request.
    pub fn stay_awake(&self, request: Box<dyn WakeRequest>) -> io::Result<StayAwake<'_>> {
        let stay_awake = StayAwake { control: self };
        let mut state = self.lock();
        state.wake_request = Some(request);
        let result = state.update_wake_request();
        // The guard locks the state when it is dropped after an error.
        drop(state);
        result.map(|()| stay_awake)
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

impl Drop for StayAwake<'_> {
    fn drop(&mut self) {
        self.control.lock().wake_request = None;
    }
}

impl ControlState {
    /// Pass on whether the job works, which needs the computer awake.
    fn update_wake_request(&mut self) -> io::Result<()> {
        let is_working = !self.paused || self.stop.is_some();
        self.wake_request
            .as_mut()
            .map_or(Ok(()), |request| request.set_active(is_working))
    }
}

impl WakeRequest for PowerRequest {
    fn set_active(&mut self, is_active: bool) -> io::Result<()> {
        Self::set_active(self, is_active)
    }
}

#[cfg(test)]
mod test_job_control {
    use std::sync::mpsc;
    use std::thread;
    use std::time::Instant;

    use super::*;
    use crate::test_support::WakeLog;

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
    fn a_paused_job_lets_the_computer_sleep_unless_it_has_to_stop() {
        let log = WakeLog::default();
        let control = control();
        let stay_awake = control.stay_awake(log.request()).unwrap();
        control.pause();
        control.resume();
        assert_eq!(log.changes(), [true, false, true]);
        control.pause();
        // The files in flight are finished now.
        control.drain();
        control.cancel();
        assert_eq!(log.changes(), [true, false, true, false, true, true]);
        drop(stay_awake);
        control.pause();
        assert_eq!(log.changes(), [true, false, true, false, true, true, false]);
    }

    #[test]
    fn a_job_that_starts_paused_lets_the_computer_sleep() {
        let log = WakeLog::default();
        let control = control();
        control.pause();
        let stay_awake = control.stay_awake(log.request()).unwrap();
        assert_eq!(log.changes(), [false]);
        control.resume();
        assert_eq!(log.changes(), [false, true]);
        drop(stay_awake);
    }

    #[test]
    fn the_request_of_the_operating_system_follows_the_job() {
        let mut request = PowerRequest::new("Filemove is being tested").unwrap();
        WakeRequest::set_active(&mut request, true).unwrap();
        assert!(request.is_active());
        WakeRequest::set_active(&mut request, false).unwrap();
        assert!(!request.is_active());
    }

    #[test]
    fn a_refused_request_is_not_kept() {
        let control = control();
        let error = control.stay_awake(WakeLog::refusing().request()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(control.lock().wake_request.is_none());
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
