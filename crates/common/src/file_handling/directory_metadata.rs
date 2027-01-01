//! The times and attributes of a directory, which a copy of its files does not keep.
//!
//! Every entry that arrives in a directory changes its modification time,
//! so a caller reads the metadata of the source first and applies it after the last file arrived.

use std::fs;
use std::io;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(windows)]
use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;

#[cfg(windows)]
use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_BACKUP_SEMANTICS, FILE_WRITE_ATTRIBUTES};

use super::staged_copy::copied_times;
#[cfg(windows)]
use super::windows_metadata::copy_attributes;

/// Permission bits that the owner of a directory needs for adding files to it.
#[cfg(unix)]
const OWNER_ACCESS: u32 = 0o700;

/// Give `directory` the modification time and the attributes that `metadata` describes.
///
/// On Windows these are also the creation time, and the read-only, hidden, system, and archive attributes.
/// Elsewhere they are the permissions, but the owner always keeps access,
/// so files can still be added to the copy of a directory without write permission.
///
/// # Errors
/// Returns an error if `metadata` has no times or the directory cannot be changed.
pub fn copy_directory_metadata(metadata: &fs::Metadata, directory: &Path) -> io::Result<()> {
    set_directory_times(directory, copied_times(metadata)?)?;
    #[cfg(windows)]
    copy_attributes(metadata, directory)?;
    #[cfg(unix)]
    {
        let mut permissions = metadata.permissions();
        permissions.set_mode(permissions.mode() | OWNER_ACCESS);
        fs::set_permissions(directory, permissions)?;
    }
    Ok(())
}

/// Set the times of a directory, which [`fs::File::open`] cannot open on Windows.
///
/// # Errors
/// Returns an error if the directory cannot be opened or changed.
pub fn set_directory_times(directory: &Path, times: fs::FileTimes) -> io::Result<()> {
    #[cfg(windows)]
    let opened = fs::OpenOptions::new()
        .access_mode(FILE_WRITE_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(directory)?;
    #[cfg(not(windows))]
    let opened = fs::File::open(directory)?;
    opened.set_times(times)
}

#[cfg(test)]
mod test_directory_metadata {
    #[cfg(windows)]
    use std::os::windows::fs::{FileTimesExt, MetadataExt};
    use std::time::{Duration, SystemTime};

    use super::*;
    use crate::test_support::TempTree;
    #[cfg(windows)]
    use crate::test_support::hide;

    /// The start of the year 2020.
    fn modified() -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_hours(438_288)
    }

    #[test]
    fn keeps_the_modification_time_of_directories_with_short_and_long_paths() {
        for length in [200, 300] {
            let tree = TempTree::with_entries(&["source/file.txt"]);
            let source = tree.join("source");
            set_directory_times(&source, fs::FileTimes::new().set_modified(modified())).unwrap();
            let file = tree.file_with_path_length("target", "file.txt", length, "");
            let target = file.parent().unwrap();

            copy_directory_metadata(&fs::metadata(&source).unwrap(), target).unwrap();

            assert_eq!(
                fs::metadata(target).unwrap().modified().unwrap(),
                modified(),
                "{length}"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn keeps_the_creation_time_and_the_attributes() {
        let tree = TempTree::with_entries(&["source/", "target/"]);
        let (source, target) = (tree.join("source"), tree.join("target"));
        let created = modified() - Duration::from_secs(1000);
        set_directory_times(&source, fs::FileTimes::new().set_created(created)).unwrap();
        hide(&source);
        let mut permissions = fs::metadata(&source).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&source, permissions).unwrap();
        let metadata = fs::metadata(&source).unwrap();

        // The second time the target is hidden and read-only already.
        for _ in 0..2 {
            copy_directory_metadata(&metadata, &target).unwrap();

            let copied = fs::metadata(&target).unwrap();
            assert_eq!(copied.created().unwrap(), created);
            assert_eq!(copied.file_attributes(), metadata.file_attributes());
        }
        // A read-only directory still takes files.
        fs::write(target.join("file.txt"), "").unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn keeps_the_permissions_and_leaves_the_owner_access() {
        let tree = TempTree::with_entries(&["source/", "target/"]);
        let (source, target) = (tree.join("source"), tree.join("target"));
        fs::set_permissions(&source, fs::Permissions::from_mode(0o550)).unwrap();

        copy_directory_metadata(&fs::metadata(&source).unwrap(), &target).unwrap();

        assert_eq!(fs::metadata(&target).unwrap().permissions().mode() & 0o777, 0o750);
        fs::write(target.join("file.txt"), "").unwrap();
    }

    #[test]
    fn a_missing_directory_is_an_error() {
        let tree = TempTree::new();
        let metadata = fs::metadata(tree.path()).unwrap();
        let error = copy_directory_metadata(&metadata, &tree.join("missing")).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }
}
