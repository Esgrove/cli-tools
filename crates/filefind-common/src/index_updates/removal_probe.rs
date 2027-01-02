//! Checking on disk whether a path that a tool removed exists again.
//!
//! A tool can remove a file and publish a new one at the same path before its queued changes are applied.
//! [`RemovalProbe`] finds such a path, so the entry of the new file is kept.
//! The check runs inside the write transaction of the index,
//! so a volume that does not answer is asked only once for as long as the probe lives, which is one drain of the queue.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::Path;

/// Windows error codes of a server and a share that cannot be reached, which the standard library maps to `NotFound`.
#[cfg(windows)]
const UNREACHABLE_SHARE_ERRORS: [i32; 2] = [53, 67];

/// Checks removed paths on disk and remembers the volumes that did not answer.
#[derive(Debug, Default)]
pub struct RemovalProbe {
    /// Database ids of the volumes that are not asked again.
    unreachable_volumes: HashSet<i64>,
}

impl RemovalProbe {
    /// Return whether `path` exists as the kind of entry that was removed.
    ///
    /// A path that cannot be checked counts as gone.
    pub(super) fn exists_again(&mut self, volume_id: i64, path: &Path, is_directory: bool) -> bool {
        self.exists_again_with(volume_id, is_directory, || {
            fs::symlink_metadata(path).map(|metadata| metadata.is_dir())
        })
    }

    /// Return whether the entry that `is_directory_on_disk` looks up exists as the kind that was removed.
    fn exists_again_with(
        &mut self,
        volume_id: i64,
        is_directory: bool,
        is_directory_on_disk: impl FnOnce() -> io::Result<bool>,
    ) -> bool {
        if self.unreachable_volumes.contains(&volume_id) {
            return false;
        }
        match is_directory_on_disk() {
            Ok(found_directory) => found_directory == is_directory,
            Err(error) => {
                if is_unreachable_volume(&error) {
                    self.unreachable_volumes.insert(volume_id);
                }
                false
            }
        }
    }
}

/// Return whether `error` says that the volume does not answer, and not only that this path cannot be read.
///
/// A path below a file, or below a directory that may not be read, still got an answer of its volume.
fn is_unreachable_volume(error: &io::Error) -> bool {
    #[cfg(windows)]
    if error
        .raw_os_error()
        .is_some_and(|code| UNREACHABLE_SHARE_ERRORS.contains(&code))
    {
        return true;
    }
    !matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory | io::ErrorKind::PermissionDenied
    )
}

#[cfg(test)]
mod test_removal_probe {
    use super::*;

    #[test]
    fn a_volume_that_does_not_answer_is_asked_once() {
        let mut probe = RemovalProbe::default();
        assert!(!probe.exists_again_with(1, false, || Err(io::ErrorKind::TimedOut.into())));
        assert!(!probe.exists_again_with(1, false, || panic!("the volume is asked again")));
        assert!(probe.exists_again_with(2, false, || Ok(false)));
    }

    #[test]
    fn an_error_of_one_path_does_not_stop_the_checks_of_its_volume() {
        for kind in [
            io::ErrorKind::NotFound,
            io::ErrorKind::NotADirectory,
            io::ErrorKind::PermissionDenied,
        ] {
            let mut probe = RemovalProbe::default();
            assert!(!probe.exists_again_with(1, false, || Err(kind.into())), "{kind}");
            assert!(probe.exists_again_with(1, true, || Ok(true)), "{kind}");
            assert!(!probe.exists_again_with(1, true, || Ok(false)), "{kind}");
        }
    }

    #[test]
    fn a_path_below_a_file_leaves_its_volume_reachable() {
        let temp = tempfile::TempDir::new().unwrap();
        let file = temp.path().join("file.txt");
        fs::write(&file, "text").unwrap();
        let mut probe = RemovalProbe::default();

        assert!(!probe.exists_again(1, &file.join("gone.txt"), false));
        assert!(probe.exists_again(1, &file, false));
    }

    #[test]
    #[cfg(windows)]
    fn an_unreachable_share_is_not_a_missing_path() {
        for code in UNREACHABLE_SHARE_ERRORS {
            let error = io::Error::from_raw_os_error(code);
            assert_eq!(error.kind(), io::ErrorKind::NotFound);
            assert!(is_unreachable_volume(&error));
        }
        assert!(!is_unreachable_volume(&io::Error::from_raw_os_error(2)));
        assert!(!is_unreachable_volume(&io::Error::from_raw_os_error(3)));
    }
}
