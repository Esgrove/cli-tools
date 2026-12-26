//! An output file that an external program writes under a temporary name before it is published.
//!
//! [`StagedFile`] creates an empty file with a name of its own in the output directory.
//! The suffix is free to choose, since a program such as ffmpeg picks the file format from the extension.
//! The file has the permissions any new file gets under the umask,
//! unlike the files of the tempfile crate, which only their owner can read.
//! A staged file that is never published is removed when it is dropped.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use super::copy::create_unique_file;
use super::{OverwritePolicy, RenameOutcome, remove_staging_path, safe_rename};

/// A temporary output file that is removed when it is dropped without being published.
#[derive(Debug)]
#[must_use = "a staged file is removed when it is dropped without being published"]
pub struct StagedFile {
    /// The temporary file.
    path: PathBuf,
    /// Whether the file still belongs to this guard and is removed on drop.
    is_owned: bool,
}

impl StagedFile {
    /// Create an empty file in `directory` whose name starts with `prefix` and ends with `suffix`.
    ///
    /// # Errors
    /// Returns an error if the file cannot be created.
    pub fn create_in(directory: &Path, prefix: &str, suffix: &str) -> io::Result<Self> {
        let (_, path) = create_unique_file(|counter| directory.join(format!("{prefix}{counter}{suffix}")), None)?;
        Ok(Self { path, is_owned: true })
    }

    /// Path of the temporary file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Give the file the permissions of `original`, for an output that takes the place of that file.
    ///
    /// Only Unix permissions are copied. On Windows a new file inherits the ones of its directory.
    ///
    /// # Errors
    /// Returns an error if the permissions cannot be read or set.
    #[cfg_attr(
        not(unix),
        expect(clippy::missing_const_for_fn, reason = "sets the permissions on Unix")
    )]
    pub fn copy_permissions_from(&self, original: &Path) -> io::Result<()> {
        #[cfg(unix)]
        fs::set_permissions(&self.path, fs::metadata(original)?.permissions())?;
        #[cfg(not(unix))]
        let _ = original;
        Ok(())
    }

    /// Rename the file to `target`, respecting `policy` for a file that already exists there.
    ///
    /// A target that is replaced passes its permissions on to the new file.
    ///
    /// # Errors
    /// Returns an error if the rename fails, or the target exists and the policy refuses to replace it.
    /// The temporary file is removed then.
    pub fn publish(self, target: &Path, policy: OverwritePolicy) -> io::Result<RenameOutcome> {
        if policy == OverwritePolicy::Overwrite {
            if fs::symlink_metadata(target).is_ok_and(|metadata| metadata.is_file()) {
                self.copy_permissions_from(target)?;
            }
        } else {
            // A hard link never replaces a file that appears at the target in the meantime.
            // The name of the temporary file is removed on drop.
            #[cfg(unix)]
            if fs::hard_link(&self.path, target).is_ok() {
                return Ok(RenameOutcome::Renamed);
            }
        }
        let outcome = safe_rename(&self.path, target, policy)?;
        if outcome != RenameOutcome::SkippedExisting {
            self.release();
        }
        Ok(outcome)
    }

    /// Give up the file without removing it, for a caller that has renamed it.
    pub fn release(mut self) {
        self.is_owned = false;
    }
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        if self.is_owned {
            remove_staging_path(&self.path);
        }
    }
}

#[cfg(test)]
mod test_staged_file {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::test_support::TempTree;

    #[test]
    fn an_unpublished_file_is_removed() {
        let tree = TempTree::new();
        let staged = StagedFile::create_in(tree.path(), ".tool-", ".mp4").unwrap();
        let other = StagedFile::create_in(tree.path(), ".tool-", ".mp4").unwrap();

        assert_ne!(staged.path(), other.path());
        let name = staged.path().file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with(".tool-"), "{name}");
        assert_eq!(staged.path().extension(), Some("mp4".as_ref()));
        assert_eq!(fs::read(staged.path()).unwrap(), b"");

        drop(staged);
        drop(other);
        assert_eq!(fs::read_dir(tree.path()).unwrap().count(), 0);
    }

    #[test]
    fn a_published_file_is_the_only_one_left() {
        for policy in [
            OverwritePolicy::Skip,
            OverwritePolicy::Error,
            OverwritePolicy::Overwrite,
        ] {
            let tree = TempTree::new();
            let staged = StagedFile::create_in(tree.path(), ".tool-", ".txt").unwrap();
            fs::write(staged.path(), "new").unwrap();

            let outcome = staged.publish(&tree.join("out.txt"), policy).unwrap();

            assert_eq!(outcome, RenameOutcome::Renamed);
            assert_eq!(fs::read_to_string(tree.join("out.txt")).unwrap(), "new");
            assert_eq!(fs::read_dir(tree.path()).unwrap().count(), 1);
        }
    }

    #[test]
    fn an_existing_target_follows_the_policy() {
        for (policy, expected) in [
            (OverwritePolicy::Skip, "old"),
            (OverwritePolicy::Error, "old"),
            (OverwritePolicy::Overwrite, "new"),
        ] {
            let tree = TempTree::new();
            let target = tree.file_with("out.txt", "old");
            let staged = StagedFile::create_in(tree.path(), ".tool-", ".txt").unwrap();
            fs::write(staged.path(), "new").unwrap();

            let result = staged.publish(&target, policy);

            assert_eq!(result.is_err(), policy == OverwritePolicy::Error);
            assert_eq!(fs::read_to_string(&target).unwrap(), expected);
            assert_eq!(fs::read_dir(tree.path()).unwrap().count(), 1);
        }
    }

    #[test]
    fn a_released_file_stays() {
        let tree = TempTree::new();
        let staged = StagedFile::create_in(tree.path(), ".tool-", ".txt").unwrap();
        let path = staged.path().to_path_buf();

        staged.release();

        assert!(path.is_file());
    }

    #[cfg(unix)]
    #[test]
    fn a_staged_file_has_the_mode_of_any_new_file() {
        let tree = TempTree::new();
        let plain = tree.join("plain.txt");
        fs::File::create(&plain).unwrap();
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;

        let staged = StagedFile::create_in(tree.path(), ".tool-", ".txt").unwrap();

        assert_eq!(mode(staged.path()), mode(&plain));
    }

    #[cfg(unix)]
    #[test]
    fn a_replaced_file_passes_its_mode_on() {
        let tree = TempTree::new();
        let target = tree.file_with("out.txt", "old");
        fs::set_permissions(&target, fs::Permissions::from_mode(0o640)).unwrap();
        let staged = StagedFile::create_in(tree.path(), ".tool-", ".txt").unwrap();

        staged.publish(&target, OverwritePolicy::Overwrite).unwrap();

        assert_eq!(fs::metadata(&target).unwrap().permissions().mode() & 0o777, 0o640);
    }
}
