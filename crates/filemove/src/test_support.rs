//! Test helpers that the tests of several modules and of the window share.

use std::io;
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, PoisonError};

use cli_tools_common::file_handling::{ChunkObserver, CopyOptions, CopyProgress, StagedCopy};
use cli_tools_common::{OverwritePolicy, RegularFileIdentity, RenameOutcome};

use crate::transfer::{SystemBackend, TransferBackend};

/// The real file operations on two volumes, with a hook before every copy.
pub struct HookedBackend {
    /// The hook. Its error fails the copy.
    before_copy: CopyHook,
}

/// Lets the copies wait until the test opens it.
#[derive(Default)]
pub struct Gate {
    /// Whether the copies go on.
    is_open: Mutex<bool>,
    /// Signals that it was opened.
    changed: Condvar,
}

/// Called with the path of every file that is about to be copied.
type CopyHook = Box<dyn Fn(&Path) -> io::Result<()> + Send + Sync>;

impl HookedBackend {
    /// Create a backend whose copies wait for the gate.
    #[must_use]
    pub fn behind_gate(gate: &Arc<Gate>) -> Self {
        let gate = Arc::clone(gate);
        Self::new(move |_| {
            gate.pass();
            Ok(())
        })
    }

    /// Create a backend that calls `before_copy` before every copy.
    pub fn new(before_copy: impl Fn(&Path) -> io::Result<()> + Send + Sync + 'static) -> Self {
        Self {
            before_copy: Box::new(before_copy),
        }
    }
}

impl TransferBackend for HookedBackend {
    fn rename(&self, _: &Path, _: &Path, _: OverwritePolicy) -> io::Result<RenameOutcome> {
        Err(io::ErrorKind::CrossesDevices.into())
    }

    fn stage(
        &self,
        source: &Path,
        target: &Path,
        options: CopyOptions,
        observe: Option<ChunkObserver<'_>>,
        progress: CopyProgress<'_>,
    ) -> io::Result<StagedCopy> {
        (self.before_copy)(source)?;
        SystemBackend::default().stage(source, target, options, observe, progress)
    }

    fn read_back(&self, path: &Path, observe: &mut dyn FnMut(&[u8]) -> bool) -> io::Result<u64> {
        SystemBackend::default().read_back(path, observe)
    }

    fn remove_source(&self, source: &Path, identity: Option<RegularFileIdentity>) -> io::Result<()> {
        SystemBackend::default().remove_source(source, identity)
    }
}

impl Gate {
    /// Let every copy go on, now and later.
    pub fn open(&self) {
        *self.is_open.lock().unwrap_or_else(PoisonError::into_inner) = true;
        self.changed.notify_all();
    }

    /// Wait until it is open.
    pub fn pass(&self) {
        let is_open = self.is_open.lock().unwrap_or_else(PoisonError::into_inner);
        drop(self.changed.wait_while(is_open, |is_open| !*is_open));
    }
}
