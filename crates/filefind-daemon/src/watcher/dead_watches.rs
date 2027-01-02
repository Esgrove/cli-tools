//! Watches that the operating system refused or ended, such as those of a share that was disconnected.
//!
//! The callback of `notify` records them here while the daemon registers paths,
//! and the lock of [`DeadWatches`] is never held during a call into `notify`,
//! since that waits for the thread the callback runs on.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use tracing::{debug, warn};

/// The dead watches among the watched paths.
#[derive(Debug, Default)]
pub(super) struct DeadWatches {
    state: Mutex<State>,
}

/// The paths that [`DeadWatches`] tracks.
#[derive(Debug, Default)]
struct State {
    /// Paths whose watch was refused or ended, and was not registered again.
    dead: HashSet<PathBuf>,
    /// Paths whose watch ended and has not delivered an event since then.
    ///
    /// A share that rejects change notifications accepts every new watch and ends it at once.
    /// Such a path stays here, so only its first failure is a warning and asks for a scan.
    unproven: HashSet<PathBuf>,
}

impl DeadWatches {
    /// Record that the watches of `paths` ended, and return whether changes may have been missed because of it.
    pub(super) fn bury<'a>(&self, paths: impl IntoIterator<Item = &'a PathBuf>, reason: &str) -> bool {
        let mut state = self.lock();
        let mut is_news = false;
        for path in paths {
            state.dead.insert(path.clone());
            if state.unproven.insert(path.clone()) {
                warn!("Watch ended, will register again: {}: {reason}", path.display());
                is_news = true;
            } else {
                debug!("Watch ended again: {}: {reason}", path.display());
            }
        }
        is_news
    }

    /// Record that the watch of the root of `path` delivers events.
    pub(super) fn prove(&self, path: &Path) {
        self.lock().unproven.retain(|root| !path.starts_with(root));
    }

    /// Whether the watch of `path` ended.
    pub(super) fn contains(&self, path: &Path) -> bool {
        self.lock().dead.contains(path)
    }

    /// Forget a dead watch, right before its path is registered again.
    pub(super) fn revive(&self, path: &Path) {
        self.lock().dead.remove(path);
    }

    /// Number of dead watches.
    pub(super) fn count(&self) -> usize {
        self.lock().dead.len()
    }

    /// Lock the state.
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}
