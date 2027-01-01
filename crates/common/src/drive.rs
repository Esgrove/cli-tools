//! Network drive detection, free disk space queries, and offline mount checks.
//!
//! `is_network_path` recognizes UNC paths and mapped network drives, `is_unc_path` only the former,
//! and `try_available_disk_space` asks the platform for the space left on the volume of a path.
//! `is_definitively_missing` tells a deleted file from one on a drive that is not connected.

#[cfg(unix)]
use std::ffi::CString;
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

#[cfg(windows)]
use crate::utils::null_terminated_path;
#[cfg(any(unix, windows))]
use anyhow::Context;
use anyhow::Result;
#[cfg(windows)]
use windows_sys::Win32::Storage::FileSystem::{
    GetDiskFreeSpaceExW, GetDriveTypeW, GetVolumeInformationW, GetVolumePathNameW,
};

/// Windows API constant for remote/network drive type.
#[cfg(windows)]
const DRIVE_REMOTE: u32 = 4;

/// Windows API volume flag indicating a read-only filesystem.
#[cfg(windows)]
const FILE_READ_ONLY_VOLUME: u32 = 0x0008_0000;

/// Classification of a Windows path prefix for network drive detection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WindowsPathPrefix {
    /// A UNC network share path such as `\\server\share`, `//server/share`, or `\\?\UNC\server\share`.
    Unc,
    /// A drive letter path such as `C:\...` or `\\?\C:\...`, whose drive type must be queried.
    DriveLetter(u8),
    /// A local or device path that is not a UNC share or drive letter.
    Other,
}

/// Check if a path is on a network drive.
/// On Windows, detects mapped network drives and UNC paths.
/// On other platforms, always returns false.
#[cfg(windows)]
#[must_use]
pub fn is_network_path(path: &Path) -> bool {
    // A relative path lies on the drive of the current directory, which may itself be a network drive.
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let path_str = absolute.to_string_lossy();
    match classify_windows_path_prefix(&path_str) {
        WindowsPathPrefix::Unc => true,
        WindowsPathPrefix::DriveLetter(drive) => {
            let root: [u16; 4] = [u16::from(drive), u16::from(b':'), u16::from(b'\\'), 0];
            // SAFETY: GetDriveTypeW reads a valid null-terminated UTF-16 drive root string.
            #[expect(unsafe_code, reason = "querying the drive type through the Win32 API")]
            let drive_type = unsafe { GetDriveTypeW(root.as_ptr()) };
            drive_type == DRIVE_REMOTE
        }
        WindowsPathPrefix::Other => false,
    }
}

/// Check if a path is on a network drive.
/// On Windows, detects mapped network drives and UNC paths.
/// On other platforms, always returns false.
#[cfg(not(windows))]
#[must_use]
pub const fn is_network_path(_path: &Path) -> bool {
    false
}

/// Check if a path names a network share, such as `\\server\share` or `\\?\UNC\server\share`.
///
/// Every platform recognizes the backslash forms, since an index can hold paths of a Windows machine.
/// `//server/share` is a share only on Windows, as it is an ordinary absolute path elsewhere.
/// A verbatim or device path of a local drive, such as `\\?\C:\`, is not a share.
#[must_use]
pub fn is_unc_path(path: &Path) -> bool {
    let path_str = path.to_string_lossy();
    (cfg!(windows) || !path_str.starts_with('/')) && classify_windows_path_prefix(&path_str) == WindowsPathPrefix::Unc
}

/// Get the available disk space in bytes at `path`, returning an error when the probe fails.
///
/// On Windows, uses `GetDiskFreeSpaceExW`.
/// On Apple platforms, uses the 64-bit `statfs` interface so volumes above 16 TiB do not truncate.
/// On other Unix platforms, uses `statvfs` with `f_bavail * f_frsize`.
///
/// # Errors
/// Returns an error if `path` cannot be encoded for the OS or the system call fails.
#[cfg(windows)]
pub fn try_available_disk_space(path: &Path) -> Result<u64> {
    let wide = null_terminated_path(path);

    let mut free_bytes_available: u64 = 0;
    // SAFETY: GetDiskFreeSpaceExW reads the null-terminated path
    // and writes the number of free bytes available to the caller into the out-parameter.
    // The remaining out-parameters are null, which the API explicitly allows.
    #[expect(unsafe_code, reason = "querying free disk space through the Win32 API")]
    let result = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &raw mut free_bytes_available,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };

    if result == 0 {
        anyhow::bail!(
            "Failed to get disk space for {}. Error code: {}",
            path.display(),
            std::io::Error::last_os_error()
        );
    }

    Ok(free_bytes_available)
}

/// Get the available disk space in bytes at `path` using Apple's 64-bit `statfs`.
///
/// Apple's `statvfs` narrows block counts to 32-bit `fsblkcnt_t` fields,
/// which truncates free space on volumes with more than 16 TiB available.
/// Returns the space available to unprivileged processes (`f_bavail`, not `f_bfree`).
///
/// # Errors
/// Returns an error if `path` contains an interior NUL byte or `statfs` fails.
#[cfg(target_vendor = "apple")]
pub fn try_available_disk_space(path: &Path) -> Result<u64> {
    let path_cstr = CString::new(path.as_os_str().as_bytes())
        .with_context(|| format!("Path contains an interior NUL byte: {}", path.display()))?;
    // SAFETY: creating a zeroed `statfs` struct is valid because every field is plain data.
    #[expect(unsafe_code, reason = "zero initializing a plain C struct for statfs")]
    let mut stats: libc::statfs = unsafe { std::mem::zeroed() };

    // SAFETY: `path_cstr` is a valid NUL-terminated path and `stats` points to writable storage.
    #[expect(unsafe_code, reason = "calling statfs through libc")]
    let call_result = unsafe { libc::statfs(path_cstr.as_ptr(), &raw mut stats) };
    if call_result != 0 {
        anyhow::bail!(
            "Failed to get disk space for {}: {}",
            path.display(),
            std::io::Error::last_os_error()
        );
    }

    Ok(stats.f_bavail.saturating_mul(u64::from(stats.f_bsize)))
}

/// Get the available disk space in bytes at `path` using `statvfs`.
///
/// Returns the space available to unprivileged processes (`f_bavail`, not `f_bfree`).
///
/// # Errors
/// Returns an error if `path` contains an interior NUL byte or `statvfs` fails.
#[cfg(all(unix, not(target_vendor = "apple")))]
pub fn try_available_disk_space(path: &Path) -> Result<u64> {
    let path_cstr = CString::new(path.as_os_str().as_bytes())
        .with_context(|| format!("Path contains an interior NUL byte: {}", path.display()))?;
    // SAFETY: creating a zeroed `statvfs` struct is valid because every field is plain data.
    #[expect(unsafe_code, reason = "zero initializing a plain C struct for statvfs")]
    let mut stats: libc::statvfs = unsafe { std::mem::zeroed() };

    // SAFETY: `path_cstr` is a valid NUL-terminated path and `stats` points to writable storage.
    #[expect(unsafe_code, reason = "calling statvfs through libc")]
    let call_result = unsafe { libc::statvfs(path_cstr.as_ptr(), &raw mut stats) };
    if call_result != 0 {
        anyhow::bail!(
            "Failed to get disk space for {}: {}",
            path.display(),
            std::io::Error::last_os_error()
        );
    }

    // Field widths differ across Unix targets (u32 vs u64), so widen both explicitly.
    #[allow(
        clippy::useless_conversion,
        reason = "the statvfs field types are u64 on some platforms only"
    )]
    let available = u64::from(stats.f_bavail).saturating_mul(u64::from(stats.f_frsize));
    Ok(available)
}

/// Get the available disk space in bytes at `path` on unsupported platforms.
///
/// # Errors
/// Always returns an error on platforms that are neither Unix nor Windows.
#[cfg(not(any(unix, windows)))]
pub fn try_available_disk_space(path: &Path) -> Result<u64> {
    anyhow::bail!(
        "Disk space queries are not supported on this platform: {}",
        path.display()
    )
}

/// Get the available disk space in bytes for the volume containing the given path.
///
/// When `path` is a file or does not exist yet,
/// the space is measured for the volume of the nearest existing ancestor directory.
/// Returns `None` if the available space could not be determined.
#[must_use]
pub fn available_disk_space(path: &Path) -> Option<u64> {
    let directory = nearest_existing_directory(path);
    try_available_disk_space(&directory).ok()
}

/// Return whether `path` resides on a read-only filesystem.
///
/// On Windows, queries `GetVolumeInformationW` for `FILE_READ_ONLY_VOLUME`.
/// `GetVolumePathNameW` resolves a volume even for a missing path,
/// so the path is checked first to fail like `statfs` and `statvfs` do on Unix.
///
/// # Errors
///
/// Returns an error if `path` does not exist or the volume for `path` cannot be queried.
#[cfg(windows)]
pub fn is_read_only_filesystem(path: &Path) -> Result<bool> {
    std::fs::metadata(path).with_context(|| format!("Failed to query filesystem flags for {}", path.display()))?;
    let wide = null_terminated_path(path);
    let mut volume_root = vec![0_u16; wide.len().max(260)];

    // SAFETY: GetVolumePathNameW reads the null-terminated path and writes up to `volume_root.len()` UTF-16 code units.
    #[expect(unsafe_code, reason = "resolving the volume root through the Win32 API")]
    let path_ok = unsafe {
        GetVolumePathNameW(
            wide.as_ptr(),
            volume_root.as_mut_ptr(),
            u32::try_from(volume_root.len()).unwrap_or(u32::MAX),
        )
    };
    if path_ok == 0 {
        anyhow::bail!(
            "Failed to determine volume root for {}: {}",
            path.display(),
            std::io::Error::last_os_error()
        );
    }

    let mut flags: u32 = 0;
    // SAFETY: `volume_root` is null-terminated by GetVolumePathNameW and unused out-parameters are explicitly null.
    #[expect(unsafe_code, reason = "querying volume flags through the Win32 API")]
    let info_ok = unsafe {
        GetVolumeInformationW(
            volume_root.as_ptr(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &raw mut flags,
            std::ptr::null_mut(),
            0,
        )
    };
    if info_ok == 0 {
        anyhow::bail!(
            "Failed to read volume flags for {}: {}",
            path.display(),
            std::io::Error::last_os_error()
        );
    }

    Ok((flags & FILE_READ_ONLY_VOLUME) != 0)
}

/// Return whether `path` resides on a read-only filesystem using Apple's `statfs`.
///
/// # Errors
///
/// Returns an error if `path` contains an interior NUL byte or `statfs` fails.
#[cfg(target_vendor = "apple")]
pub fn is_read_only_filesystem(path: &Path) -> Result<bool> {
    let path_cstr = CString::new(path.as_os_str().as_bytes())
        .with_context(|| format!("Path contains an interior NUL byte: {}", path.display()))?;
    // SAFETY: creating a zeroed `statfs` struct is valid because every field is plain data.
    #[expect(unsafe_code, reason = "zero initializing a plain C struct for statfs")]
    let mut stats: libc::statfs = unsafe { std::mem::zeroed() };

    // SAFETY: `path_cstr` is a valid NUL-terminated path and `stats` points to writable storage.
    #[expect(unsafe_code, reason = "calling statfs through libc")]
    let call_result = unsafe { libc::statfs(path_cstr.as_ptr(), &raw mut stats) };
    if call_result != 0 {
        anyhow::bail!(
            "Failed to query filesystem flags for {}: {}",
            path.display(),
            std::io::Error::last_os_error()
        );
    }

    Ok((stats.f_flags & (libc::MNT_RDONLY as u32)) != 0)
}

/// Return whether `path` resides on a read-only filesystem using `statvfs`.
///
/// # Errors
///
/// Returns an error if `path` contains an interior NUL byte or `statvfs` fails.
#[cfg(all(unix, not(target_vendor = "apple")))]
pub fn is_read_only_filesystem(path: &Path) -> Result<bool> {
    let path_cstr = CString::new(path.as_os_str().as_bytes())
        .with_context(|| format!("Path contains an interior NUL byte: {}", path.display()))?;
    // SAFETY: creating a zeroed `statvfs` struct is valid because every field is plain data.
    #[expect(unsafe_code, reason = "zero initializing a plain C struct for statvfs")]
    let mut stats: libc::statvfs = unsafe { std::mem::zeroed() };

    // SAFETY: `path_cstr` is a valid NUL-terminated path and `stats` points to writable storage.
    #[expect(unsafe_code, reason = "calling statvfs through libc")]
    let call_result = unsafe { libc::statvfs(path_cstr.as_ptr(), &raw mut stats) };
    if call_result != 0 {
        anyhow::bail!(
            "Failed to query filesystem flags for {}: {}",
            path.display(),
            std::io::Error::last_os_error()
        );
    }

    Ok((stats.f_flag & libc::ST_RDONLY) != 0)
}

/// Return whether `path` resides on a read-only filesystem on unsupported platforms.
///
/// # Errors
///
/// Always returns an error on platforms that are neither Unix nor Windows.
#[cfg(not(any(unix, windows)))]
pub fn is_read_only_filesystem(path: &Path) -> Result<bool> {
    anyhow::bail!(
        "Filesystem flag queries are not supported on this platform: {}",
        path.display()
    )
}

/// Return whether `path` is confirmed missing on a currently mounted volume.
///
/// Paths on unmounted external/network volumes
/// or paths whose existence check fails with a transient permission/IO error return `false`
/// so valid cache entries are not wiped.
#[must_use]
pub fn is_definitively_missing(path: &Path) -> bool {
    if !mount_root_is_available(path) {
        return false;
    }
    matches!(path.try_exists(), Ok(false))
}

/// Return whether the drive or mount root containing `path` appears to be online/mounted.
#[must_use]
pub fn mount_root_is_available(path: &Path) -> bool {
    let Some(mount_root) = volume_mount_root(path) else {
        return true;
    };
    matches!(mount_root.try_exists(), Ok(true))
}

/// Walk up from `path` to find the nearest existing directory on disk.
#[must_use]
pub fn nearest_existing_directory(path: &Path) -> PathBuf {
    let mut current = if path.is_dir() {
        path.to_path_buf()
    } else {
        path.parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map_or_else(|| PathBuf::from("."), Path::to_path_buf)
    };

    while !current.is_dir() {
        match current.parent() {
            Some(parent) if !parent.as_os_str().is_empty() && parent != current => {
                current = parent.to_path_buf();
            }
            _ => return PathBuf::from("."),
        }
    }
    current
}

/// Extract the mount root for removable/network volumes so offline mounts can be detected.
///
/// Returns `None` for a path on no separate volume, such as a relative path.
#[must_use]
pub fn volume_mount_root(path: &Path) -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        let mut components = path.components();
        if matches!(components.next(), Some(std::path::Component::RootDir))
            && matches!(components.next(), Some(std::path::Component::Normal(name)) if name == "Volumes")
            && let Some(std::path::Component::Normal(volume)) = components.next()
        {
            return Some(Path::new("/Volumes").join(volume));
        }
        None
    }
    #[cfg(target_os = "linux")]
    {
        let mut components = path.components();
        if matches!(components.next(), Some(std::path::Component::RootDir))
            && let Some(std::path::Component::Normal(first)) = components.next()
        {
            if first == "mnt"
                && let Some(std::path::Component::Normal(mount)) = components.next()
            {
                return Some(Path::new("/mnt").join(mount));
            }
            if first == "media"
                && let Some(std::path::Component::Normal(user)) = components.next()
                && let Some(std::path::Component::Normal(mount)) = components.next()
            {
                return Some(Path::new("/media").join(user).join(mount));
            }
        }
        None
    }
    #[cfg(windows)]
    {
        let mut components = path.components();
        if let Some(std::path::Component::Prefix(prefix)) = components.next() {
            let mut root = PathBuf::from(prefix.as_os_str());
            root.push(std::path::MAIN_SEPARATOR_STR);
            return Some(root);
        }
        None
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        let _ = path;
        None
    }
}

/// Classify a Windows path string as a UNC share, a drive letter, or another local path.
///
/// Verbatim local paths (`\\?\C:\...`) and device paths (`\\.\...`)
/// are distinguished from UNC network shares (`\\server\share`, `//server/share`, and `\\?\UNC\server\share`).
fn classify_windows_path_prefix(path_str: &str) -> WindowsPathPrefix {
    let bytes = path_str.as_bytes();
    let starts_with_double_sep = bytes.get(..2).is_some_and(|prefix| prefix == br"\\" || prefix == b"//");

    if starts_with_double_sep {
        let rest = path_str.get(2..).unwrap_or_default();
        if let Some(after_prefix) = rest
            .strip_prefix(r"?\")
            .or_else(|| rest.strip_prefix("?/"))
            .or_else(|| rest.strip_prefix(r".\"))
            .or_else(|| rest.strip_prefix("./"))
        {
            if after_prefix
                .get(..4)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(r"unc\") || prefix.eq_ignore_ascii_case("unc/"))
            {
                return WindowsPathPrefix::Unc;
            }
            if let Some(drive) = extract_drive_letter(after_prefix) {
                return WindowsPathPrefix::DriveLetter(drive);
            }
            return WindowsPathPrefix::Other;
        }
        return WindowsPathPrefix::Unc;
    }

    if let Some(drive) = extract_drive_letter(path_str) {
        return WindowsPathPrefix::DriveLetter(drive);
    }

    WindowsPathPrefix::Other
}

/// Extract an ASCII drive letter from a path beginning with `X:`.
fn extract_drive_letter(text: &str) -> Option<u8> {
    let bytes = text.as_bytes();
    let first = *bytes.first()?;
    let second = *bytes.get(1)?;
    (first.is_ascii_alphabetic() && second == b':').then_some(first.to_ascii_uppercase())
}

#[cfg(test)]
mod network_path_tests {
    use super::*;

    #[test]
    #[cfg(windows)]
    fn detects_unc_path() {
        let path = Path::new(r"\\server\share\file.txt");
        assert!(is_network_path(path));
    }

    #[test]
    #[cfg(windows)]
    fn local_path_is_not_network() {
        let path = Path::new(r"C:\Users\test\file.txt");
        // Local drives should not be detected as network paths
        // (unless they are actually mapped network drives)
        assert!(!is_network_path(path));
    }

    #[test]
    fn classifies_verbatim_local_device_and_unc_prefixes() {
        assert_eq!(
            classify_windows_path_prefix(r"\\server\share\file.txt"),
            WindowsPathPrefix::Unc
        );
        assert_eq!(
            classify_windows_path_prefix("//server/share/file.txt"),
            WindowsPathPrefix::Unc
        );
        assert_eq!(
            classify_windows_path_prefix(r"\\?\UNC\server\share\file.txt"),
            WindowsPathPrefix::Unc
        );
        assert_eq!(
            classify_windows_path_prefix(r"\\?\C:\Users\test\file.txt"),
            WindowsPathPrefix::DriveLetter(b'C')
        );
        assert_eq!(
            classify_windows_path_prefix(r"\\.\C:\Users\test\file.txt"),
            WindowsPathPrefix::DriveLetter(b'C')
        );
        assert_eq!(
            classify_windows_path_prefix(r"\\.\PhysicalDrive0"),
            WindowsPathPrefix::Other
        );
        assert_eq!(
            classify_windows_path_prefix(r"d:\Media\video.mp4"),
            WindowsPathPrefix::DriveLetter(b'D')
        );
    }

    #[test]
    fn unc_paths_are_recognized_on_every_platform() {
        for path in [r"\\server\share", r"\\server", r"\\", r"\\?\UNC\server\share"] {
            assert!(is_unc_path(Path::new(path)), "{path}");
        }
        for path in [
            "",
            "relative",
            r"\single",
            r"C:\Users",
            r"\\?\C:\Users",
            r"\\.\PhysicalDrive0",
            "/home",
        ] {
            assert!(!is_unc_path(Path::new(path)), "{path}");
        }
        assert_eq!(is_unc_path(Path::new("//server/share")), cfg!(windows));
    }

    #[test]
    #[cfg(windows)]
    fn detects_forward_slash_and_verbatim_unc_paths() {
        assert!(is_network_path(Path::new("//server/share/file.txt")));
        assert!(is_network_path(Path::new(r"\\?\UNC\server\share\file.txt")));
    }

    #[test]
    #[cfg(windows)]
    fn local_relative_and_temporary_paths_are_not_network() {
        let temp = tempfile::tempdir().unwrap();
        assert!(!is_network_path(temp.path()));
        assert!(!is_network_path(&temp.path().join("missing").join("file.txt")));
        let current = std::env::current_dir().unwrap();
        if !is_network_path(&current) {
            assert!(!is_network_path(Path::new("relative/file.txt")));
            assert!(!is_network_path(Path::new("file.txt")));
        }
    }

    #[test]
    #[cfg(windows)]
    fn verbatim_local_path_is_not_network() {
        let temp = tempfile::tempdir().unwrap();
        let canonical = std::fs::canonicalize(temp.path()).unwrap();
        assert!(canonical.to_string_lossy().starts_with(r"\\?\"));
        assert!(!is_network_path(&canonical));
    }

    #[test]
    #[cfg(not(windows))]
    fn non_windows_always_false() {
        let path = Path::new("/home/user/file.txt");
        assert!(!is_network_path(path));
    }
}

#[cfg(test)]
mod test_try_available_disk_space {
    use tempfile::tempdir;

    use super::*;
    use crate::test_support::TempTree;

    #[test]
    fn probes_existing_directory_and_fails_on_missing_path() {
        let temp = tempdir().unwrap();
        let bytes = try_available_disk_space(temp.path()).unwrap();
        assert!(bytes > 0);

        let missing = temp.path().join("does-not-exist").join("nested");
        assert!(try_available_disk_space(&missing).is_err());
        assert!(available_disk_space(&missing).is_some_and(|space| space > 0));
    }

    #[test]
    fn probes_a_directory_with_a_long_path() {
        for length in [246, 255, 300, 400] {
            let tree = TempTree::new();
            let file = tree.file_with_path_length(&["nested"; 20].join("/"), "file.txt", length, "");
            let directory = file.parent().unwrap();
            assert!(try_available_disk_space(directory).unwrap() > 0, "{length}");
        }
    }
}

#[cfg(test)]
mod test_is_read_only_filesystem {
    use tempfile::tempdir;

    use super::*;
    use crate::test_support::TempTree;

    #[test]
    fn temp_directory_is_writable_and_missing_path_fails() {
        let temp = tempdir().unwrap();
        assert!(!is_read_only_filesystem(temp.path()).unwrap());

        let missing = temp.path().join("does-not-exist");
        assert!(is_read_only_filesystem(&missing).is_err());
    }

    #[test]
    fn a_directory_with_a_long_path_is_writable() {
        for length in [246, 255, 300, 400] {
            let tree = TempTree::new();
            let file = tree.file_with_path_length(&["nested"; 20].join("/"), "file.txt", length, "");
            assert!(!is_read_only_filesystem(file.parent().unwrap()).unwrap(), "{length}");
        }
    }
}

#[cfg(test)]
mod test_offline_mounts {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn unmounted_macos_volume_is_not_treated_as_missing() {
        let offline = Path::new("/Volumes/DefinitelyUnmountedTestDrive99999/movie.mkv");
        assert!(!mount_root_is_available(offline));
        assert!(!is_definitively_missing(offline));
    }

    #[cfg(windows)]
    #[test]
    fn volume_mount_root_is_the_drive_or_share_root() {
        assert_eq!(
            volume_mount_root(Path::new(r"D:\Media\movie.mkv")),
            Some(PathBuf::from(r"D:\"))
        );
        assert_eq!(
            volume_mount_root(Path::new(r"\\server\share\Media\movie.mkv")),
            Some(PathBuf::from(r"\\server\share\"))
        );
        assert_eq!(volume_mount_root(Path::new(r"Media\movie.mkv")), None);
        assert_eq!(volume_mount_root(Path::new("/home/user/movie.mkv")), None);
    }

    #[cfg(windows)]
    #[test]
    fn volume_mount_root_is_equal_for_both_cases_of_a_drive_letter() {
        assert_eq!(
            volume_mount_root(Path::new(r"d:\media\video.mkv")),
            volume_mount_root(Path::new(r"D:\media\video.mkv"))
        );
    }

    #[cfg(windows)]
    #[test]
    fn unmapped_windows_drive_is_not_treated_as_missing() {
        let Some(letter) = (b'D'..=b'Z')
            .rev()
            .map(char::from)
            .find(|letter| !Path::new(&format!(r"{letter}:\")).exists())
        else {
            return;
        };
        let offline = PathBuf::from(format!(r"{letter}:\Media\movie.mkv"));
        assert!(!mount_root_is_available(&offline));
        assert!(!is_definitively_missing(&offline));
    }

    #[cfg(windows)]
    #[test]
    fn missing_file_on_a_local_drive_is_definitively_missing() {
        let directory = tempfile::tempdir().unwrap();
        let missing = directory.path().join("movie.mkv");
        assert!(mount_root_is_available(&missing));
        assert!(is_definitively_missing(&missing));
    }
}

#[cfg(test)]
mod test_available_disk_space {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn available_disk_space_returns_positive_bytes_on_unix_and_windows() {
        let dir = tempdir().unwrap();
        let space = available_disk_space(dir.path());
        assert!(
            space.is_some_and(|bytes| bytes > 0),
            "expected disk space, got {space:?}"
        );

        let nested_missing = dir.path().join("missing_parent").join("file.mp4");
        let nested_space = available_disk_space(&nested_missing);
        assert!(
            nested_space.is_some_and(|bytes| bytes > 0),
            "expected disk space via existing ancestor, got {nested_space:?}"
        );
    }
}
