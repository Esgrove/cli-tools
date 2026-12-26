//! Handing the path changes of running jobs to the filefind index in batches.
//!
//! The library only collects the changes.
//! The front end passes a function that queues a batch, and [`IndexSync`] calls it from its own thread,
//! at most once per interval while changes arrive and once more at the end.

use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use cli_tools_common::PathChange;

/// Default time between two batches, which keeps the index about a second behind a running job.
pub const DEFAULT_INTERVAL: Duration = Duration::from_secs(1);

/// Collects changes and passes them on. Dropping it passes on the rest.
#[derive(Debug)]
pub struct IndexSync {
    /// Takes the changes to the thread. It is `None` only while the value is dropped.
    changes: Option<Sender<PathChange>>,
    /// Calls the function of the front end.
    thread: Option<JoinHandle<()>>,
}

impl IndexSync {
    /// Start passing changes to `queue`, at most once per `interval`.
    pub fn new(interval: Duration, queue: impl FnMut(&[PathChange]) + Send + 'static) -> Self {
        let (changes, receiver) = channel();
        Self {
            changes: Some(changes),
            thread: Some(thread::spawn(move || pass_on(&receiver, interval, queue))),
        }
    }

    /// Add a change.
    pub fn push(&self, change: PathChange) {
        if let Some(changes) = &self.changes {
            // The thread only ends early when the function of the front end panicked.
            let _ = changes.send(change);
        }
    }
}

impl Drop for IndexSync {
    fn drop(&mut self) {
        self.changes = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Collect changes for an interval after the first one, pass them on, and end when no more can come.
fn pass_on(changes: &Receiver<PathChange>, interval: Duration, mut queue: impl FnMut(&[PathChange])) {
    while let Ok(first) = changes.recv() {
        let mut batch = vec![first];
        let deadline = Instant::now() + interval;
        while let Ok(change) = changes.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            batch.push(change);
        }
        queue(&batch);
    }
}

#[cfg(test)]
mod test_index_sync {
    use std::sync::mpsc;

    use super::*;

    fn change(number: usize) -> PathChange {
        PathChange::removed_file(number.to_string())
    }

    #[test]
    fn dropping_passes_on_everything_in_order_without_waiting() {
        let (sender, batches) = mpsc::channel();
        let sync = IndexSync::new(Duration::from_secs(60), move |batch| {
            sender.send(batch.to_vec()).unwrap();
        });
        let started = Instant::now();
        for number in 0..100 {
            sync.push(change(number));
        }
        drop(sync);
        assert!(started.elapsed() < Duration::from_secs(30));
        let received: Vec<PathChange> = batches.iter().flatten().collect();
        assert_eq!(received, (0..100).map(change).collect::<Vec<_>>());
    }

    #[test]
    fn changes_are_passed_on_while_more_can_come() {
        let (sender, batches) = mpsc::channel();
        let sync = IndexSync::new(Duration::from_millis(1), move |batch| {
            sender.send(batch.to_vec()).unwrap();
        });
        sync.push(change(1));
        assert_eq!(batches.recv().unwrap(), [change(1)]);
        sync.push(change(2));
        assert_eq!(batches.recv().unwrap(), [change(2)]);
    }

    #[test]
    fn nothing_is_passed_on_without_changes() {
        let (sender, batches) = mpsc::channel::<Vec<PathChange>>();
        drop(IndexSync::new(Duration::ZERO, move |batch| {
            sender.send(batch.to_vec()).unwrap();
        }));
        assert!(batches.recv().is_err());
    }
}
