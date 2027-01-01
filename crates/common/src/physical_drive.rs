//! The physical drive behind a path, for deciding what may read and write at the same time.
//!
//! [`physical_drive`] tells which disks hold a local volume, or which share a network path is on,
//! together with the names a user knows the drive by and what can be detected about its speed.
//! Two volumes on one disk share a [`DriveId`], and so do a mapped drive letter and its UNC path.
//! Nothing here touches the contents of a drive, but resolving a path on an offline share can still take a while.

use std::io;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::Path;

#[cfg(windows)]
mod windows;

#[cfg(windows)]
use windows::local_volume;
#[cfg(windows)]
pub use windows::mapped_share;

/// The drive that holds a path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhysicalDrive {
    /// What the drive consists of. A volume that spans several disks has one entry for each.
    pub ids: Vec<DriveId>,
    /// Names of the drive, such as "C:", or both "Z:" and `\\server\share` for a mapped share.
    ///
    /// Drive letters are uppercase and shares are lowercase, so [`normalize_drive_name`] makes a name comparable.
    pub names: Vec<String>,
    /// Whether every disk is on an `NVMe` bus, or `None` when it cannot be detected.
    pub is_nvme: Option<bool>,
    /// Whether any disk has to move a head to seek, or `None` when it cannot be detected.
    pub has_seek_penalty: Option<bool>,
}

/// One piece of hardware or one share that transfers compete for.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum DriveId {
    /// A physical disk, by its number in Windows.
    Disk(u32),
    /// A network share as `\\server\share` in lowercase.
    Share(String),
    /// A volume whose disks are not known.
    Volume(String),
}

impl PhysicalDrive {
    /// A drive known only by its share.
    #[cfg(any(windows, test))]
    fn from_share(share: String, letter: Option<String>) -> Self {
        Self {
            ids: vec![DriveId::Share(share.clone())],
            names: letter.into_iter().chain([share]).collect(),
            is_nvme: None,
            has_seek_penalty: None,
        }
    }
}

/// Find the drive that holds `path`, which does not need to exist yet.
///
/// # Errors
/// Returns an error if the path cannot be made absolute or its volume cannot be found.
#[cfg(windows)]
pub fn physical_drive(path: &Path) -> io::Result<PhysicalDrive> {
    let absolute = crate::without_verbatim_prefix(&std::path::absolute(path)?);
    let text = absolute.to_string_lossy();
    if let Some(share) = share_of_unc_path(&text) {
        return Ok(PhysicalDrive::from_share(share, None));
    }
    if let Some(letter) = drive_letter_name(&text)
        && let Some(remote) = mapped_share(&letter)
        && let Some(share) = share_of_unc_path(&remote)
    {
        return Ok(PhysicalDrive::from_share(share, Some(letter)));
    }
    local_volume(&absolute)
}

/// Find the drive that holds `path`, which does not need to exist yet.
///
/// # Errors
/// Returns an error if no directory above the path exists.
#[cfg(unix)]
pub fn physical_drive(path: &Path) -> io::Result<PhysicalDrive> {
    let absolute = std::path::absolute(path)?;
    let metadata = absolute
        .ancestors()
        .find_map(|ancestor| std::fs::metadata(ancestor).ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("No drive holds {}", path.display())))?;
    let volume = format!("device {}", metadata.dev());
    Ok(PhysicalDrive {
        ids: vec![DriveId::Volume(volume.clone())],
        names: vec![volume],
        is_nvme: None,
        has_seek_penalty: None,
    })
}

/// Bring the name of a drive from a config file into the form of [`PhysicalDrive::names`].
///
/// "c", "C:", and `C:\` become "C:", and `\\Server\Share\` and `//server/share` become `\\server\share`.
/// Any other name only loses its surrounding spaces and trailing separators.
#[must_use]
pub fn normalize_drive_name(name: &str) -> String {
    let trimmed = name.trim();
    if let Some(share) = share_of_unc_path(trimmed) {
        return share;
    }
    let trimmed = trimmed.trim_end_matches(['\\', '/']);
    let mut characters = trimmed.chars();
    match (characters.next(), characters.next(), characters.next()) {
        (Some(letter), None | Some(':'), None) if letter.is_ascii_alphabetic() => {
            format!("{}:", letter.to_ascii_uppercase())
        }
        _ => trimmed.to_string(),
    }
}

/// The lowercase `\\server\share` that a UNC path starts with, or `None` for any other path.
fn share_of_unc_path(path: &str) -> Option<String> {
    let rest = path.strip_prefix(r"\\").or_else(|| path.strip_prefix("//"))?;
    let mut components = rest.split(['\\', '/']);
    let server = components.next().filter(|server| !matches!(*server, "" | "?" | "."))?;
    let share = components.next().filter(|share| !share.is_empty())?;
    Some(format!(r"\\{server}\{share}").to_lowercase())
}

/// The drive letter with its colon that an absolute path starts with.
#[cfg(any(windows, test))]
fn drive_letter_name(path: &str) -> Option<String> {
    let mut characters = path.chars();
    let letter = characters.next().filter(char::is_ascii_alphabetic)?;
    (characters.next() == Some(':')).then(|| format!("{}:", letter.to_ascii_uppercase()))
}

#[cfg(test)]
mod test_drive_names {
    use super::*;

    #[test]
    fn normalizes_letters_and_shares() {
        for (name, expected) in [
            ("c", "C:"),
            ("C:", "C:"),
            (r"d:\", "D:"),
            (" e:/ ", "E:"),
            (r"\\NAS\Backup", r"\\nas\backup"),
            (r"\\nas\backup\", r"\\nas\backup"),
            ("//Nas/Backup/movies", r"\\nas\backup"),
            (r"C:\mnt\disk\", r"C:\mnt\disk"),
            ("", ""),
            ("1:", "1:"),
        ] {
            assert_eq!(normalize_drive_name(name), expected, "{name}");
        }
    }

    #[test]
    fn finds_the_share_of_unc_paths_only() {
        assert_eq!(
            share_of_unc_path(r"\\Server\Share\directory\file.txt").as_deref(),
            Some(r"\\server\share")
        );
        for path in [
            r"\\server",
            r"\\server\",
            r"\\?\C:\file",
            r"\\.\PhysicalDrive0",
            r"C:\file",
            "",
            r"\\",
        ] {
            assert_eq!(share_of_unc_path(path), None, "{path}");
        }
    }

    #[test]
    fn finds_the_letter_of_a_path() {
        assert_eq!(drive_letter_name(r"c:\file").as_deref(), Some("C:"));
        for path in ["file", r"\\server\share", ":", "", "1:"] {
            assert_eq!(drive_letter_name(path), None, "{path}");
        }
    }

    #[test]
    fn a_mapped_letter_and_its_share_are_the_same_drive() {
        let share = r"\\nas\media".to_string();
        let mapped = PhysicalDrive::from_share(share.clone(), Some("Z:".to_string()));
        let direct = PhysicalDrive::from_share(share, None);
        assert_eq!(mapped.ids, direct.ids);
        assert_eq!(mapped.names, ["Z:", r"\\nas\media"]);
        assert_eq!(direct.names, [r"\\nas\media"]);
    }
}

#[cfg(test)]
mod test_physical_drive {
    use super::*;
    use crate::test_support::TempTree;

    #[test]
    fn a_path_that_does_not_exist_is_on_the_drive_of_its_parent() {
        let tree = TempTree::with_entries(&["existing/"]);
        let existing = physical_drive(&tree.join("existing")).unwrap();
        let missing = physical_drive(&tree.join("missing/nested/file.txt")).unwrap();
        assert_eq!(existing, missing);
        assert_ne!(existing.ids, []);
        assert_ne!(existing.names, Vec::<String>::new());
    }

    #[test]
    fn a_long_path_is_on_the_drive_of_its_parents() {
        for length in [246, 255, 300, 400] {
            let tree = TempTree::new();
            let file = tree.file_with_path_length(&["nested"; 20].join("/"), "file.txt", length, "");
            let directory = file.parent().unwrap();
            assert_eq!(
                physical_drive(directory).unwrap(),
                physical_drive(tree.path()).unwrap(),
                "{length}"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn the_temporary_directory_is_on_a_detected_local_disk() {
        let drive = physical_drive(&std::env::temp_dir()).unwrap();
        assert!(drive.ids.iter().all(|id| matches!(id, DriveId::Disk(_))), "{drive:?}");
        assert!(drive.is_nvme.is_some(), "{drive:?}");
    }

    #[cfg(windows)]
    #[test]
    fn a_unc_path_is_a_share_without_asking_the_server() {
        let drive = physical_drive(Path::new(r"\\Missing-Server\Share\directory\file.txt")).unwrap();
        assert_eq!(drive.ids, [DriveId::Share(r"\\missing-server\share".to_string())]);
        let verbatim = physical_drive(Path::new(r"\\?\UNC\missing-server\share\file.txt")).unwrap();
        assert_eq!(verbatim, drive);
    }

    /// Runs only when `CLI_TOOLS_TEST_NETWORK_PATH` names a directory on a mapped network drive.
    #[cfg(windows)]
    #[test]
    fn a_mapped_drive_has_the_identity_of_its_share() {
        let Some(path) = std::env::var_os("CLI_TOOLS_TEST_NETWORK_PATH") else {
            return;
        };
        let mapped = physical_drive(Path::new(&path)).unwrap();
        let share = mapped.names.last().unwrap();
        let direct = physical_drive(Path::new(share)).unwrap();
        assert_eq!(mapped.ids, direct.ids);
        assert_eq!(mapped.names.len(), 2);
    }
}
