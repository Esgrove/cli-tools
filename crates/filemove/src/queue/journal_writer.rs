//! The thread that stores the changes of the queue, so its commands do not wait for the drive.

use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread;

use crate::journal::Journal;

/// Changes the journal on a thread of its own, since every change waits for the drive.
pub(super) struct JournalWriter {
    /// Records the files, which their workers wait for.
    pub(super) journal: Journal,
    /// Takes the changes to the thread, which ends with it.
    tasks: Sender<JournalTask>,
}

/// Changes the journal on its thread.
type JournalTask = Box<dyn FnOnce(&Journal) + Send>;

impl JournalWriter {
    /// Start the thread.
    pub(super) fn new(journal: Journal) -> Self {
        let (tasks, receiver): (Sender<JournalTask>, Receiver<JournalTask>) = channel();
        let writer = Self {
            journal: journal.clone(),
            tasks,
        };
        thread::spawn(move || {
            for task in receiver {
                task(&journal);
            }
        });
        writer
    }

    /// Add a change.
    pub(super) fn send(&self, task: impl FnOnce(&Journal) + Send + 'static) {
        let _ = self.tasks.send(Box::new(task));
    }

    /// Wait until every change so far is written.
    pub(super) fn flush(&self) {
        let (sender, receiver) = channel::<()>();
        self.send(move |_| drop(sender));
        // The other end closes when the task is done.
        let _ = receiver.recv();
    }
}

#[cfg(test)]
mod test_journal_writer {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use cli_tools_common::test_support::TempTree;

    use super::*;

    #[test]
    fn flushing_waits_for_every_change() {
        let tree = TempTree::new();
        let writer = JournalWriter::new(Journal::open_at(&tree.join("journal.redb")).unwrap());
        let is_written = Arc::new(AtomicBool::new(false));
        let written = Arc::clone(&is_written);
        writer.send(move |_| {
            thread::sleep(Duration::from_millis(100));
            written.store(true, Ordering::SeqCst);
        });
        writer.flush();
        assert!(is_written.load(Ordering::SeqCst));
    }
}
