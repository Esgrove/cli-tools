//! Test helpers that the tests of several modules and of the window share.

use std::io;
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, PoisonError};

use cli_tools_common::file_handling::{ChunkObserver, CopyOptions, CopyProgress, StagedCopy};
#[cfg(windows)]
use cli_tools_common::test_support::TempTree;
use cli_tools_common::{OverwritePolicy, RegularFileIdentity, RenameOutcome};
#[cfg(windows)]
use windows_registry::CURRENT_USER;

use crate::control::WakeRequest;
#[cfg(windows)]
use crate::explorer::ExplorerIntegration;
use crate::transfer::{SystemBackend, TransferBackend};

/// The real file operations on two volumes, with a hook before every copy.
pub struct HookedBackend {
    /// The hook. Its error fails the copy.
    before_copy: CopyHook,
    /// Records the requests to keep the computer awake, which are not made without it.
    wake_log: Option<WakeLog>,
}

/// Records when jobs keep the computer awake, without asking the operating system. Clones share the record.
#[derive(Debug, Default, Clone)]
pub struct WakeLog {
    /// Every change, in order. The end of a request counts as one that lets the computer sleep.
    changes: Arc<Mutex<Vec<bool>>>,
    /// Whether the requests fail.
    is_refused: bool,
}

/// Lets the copies wait until the test opens it.
#[derive(Default)]
pub struct Gate {
    /// Whether the copies go on.
    is_open: Mutex<bool>,
    /// Signals that it was opened.
    changed: Condvar,
}

/// A registration in Explorer below a key that Explorer does not read, which is deleted with the value.
#[cfg(windows)]
pub struct TemporaryExplorer {
    /// The registration of empty files with the names of the programs.
    pub integration: ExplorerIntegration,
    /// The directory of the programs.
    pub tree: TempTree,
    /// Key of the user that holds everything.
    root: String,
}

/// A request that only changes its log.
#[derive(Debug)]
struct LoggedWakeRequest(WakeLog);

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
            wake_log: None,
        }
    }

    /// Record the requests to keep the computer awake.
    #[must_use]
    pub fn with_wake_log(mut self, log: WakeLog) -> Self {
        self.wake_log = Some(log);
        self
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

    fn wake_request(&self) -> io::Result<Option<Box<dyn WakeRequest>>> {
        Ok(self.wake_log.as_ref().map(WakeLog::request))
    }
}

impl WakeLog {
    /// Create a log whose requests fail.
    #[must_use]
    pub fn refusing() -> Self {
        Self {
            is_refused: true,
            ..Self::default()
        }
    }

    /// Create a request that is recorded here.
    #[must_use]
    pub fn request(&self) -> Box<dyn WakeRequest> {
        Box::new(LoggedWakeRequest(self.clone()))
    }

    /// Whether the computer was kept awake, after every change so far.
    #[must_use]
    pub fn changes(&self) -> Vec<bool> {
        self.changes.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Add a change.
    fn push(&self, is_active: bool) {
        let mut changes = self.changes.lock().unwrap_or_else(PoisonError::into_inner);
        changes.push(is_active);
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

#[cfg(windows)]
impl TemporaryExplorer {
    /// Create an empty registration. The name keeps the tests of a process apart.
    #[must_use]
    pub fn new(name: &str) -> Self {
        let root = format!(r"Software\filemove-test-{}-{name}", std::process::id());
        let tree = TempTree::new();
        tree.file("two words/filemove-gui.exe");
        tree.file("two words/filemove_shell.dll");
        Self {
            integration: ExplorerIntegration::below(&root, &tree.join("two words")),
            tree,
            root,
        }
    }

    /// The stored bypass key, while the shell extension is on.
    #[must_use]
    pub fn bypass_key(&self) -> Option<u32> {
        self.integration.shell_settings().map(|settings| settings.bypass_key)
    }
}

#[cfg(windows)]
impl Drop for TemporaryExplorer {
    fn drop(&mut self) {
        let _ = CURRENT_USER.remove_tree(&self.root);
    }
}

impl WakeRequest for LoggedWakeRequest {
    fn set_active(&mut self, is_active: bool) -> io::Result<()> {
        if self.0.is_refused {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        self.0.push(is_active);
        Ok(())
    }
}

impl Drop for LoggedWakeRequest {
    fn drop(&mut self) {
        self.0.push(false);
    }
}
