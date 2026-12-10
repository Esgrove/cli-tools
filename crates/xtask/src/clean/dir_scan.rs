//! Fast platform-aware directory entry enumeration for `xtask clean`.
//!
//! Reads direct children of a directory without following symbolic links,
//! passing borrowed file names, directory flags, byte sizes, and modification times to a caller callback
//! so regular files never allocate a [`PathBuf`].
//! On macOS, uses `getattrlistbulk` with a reusable thread-local buffer to fetch names,
//! object types, logical sizes, and modification times in bulk per directory.
//! On other Unix targets,
//! uses `open`/`fdopendir`/`fstatat` against the open directory descriptor to avoid full-path resolution.
//! On Windows and any filesystem that does not support bulk attributes,
//! falls back to `std::fs::read_dir`, which already reuses `FindNextFileW` metadata on Windows.

#[cfg(target_os = "macos")]
use std::cell::RefCell;
#[cfg(unix)]
use std::ffi::CString;
use std::ffi::OsStr;
use std::fs;
use std::io;
#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::OnceLock;
use std::time::SystemTime;
#[cfg(unix)]
use std::time::{Duration, UNIX_EPOCH};

/// Maximum worker threads for filesystem discovery and metadata scanning.
///
/// On macOS APFS, running more than about six concurrent `getattrlistbulk`
/// or `read_dir` workers saturates kernel metadata locks and degrades wall-clock throughput.
#[cfg(target_os = "macos")]
const MAX_SCAN_THREADS: usize = 6;

/// Maximum worker threads for filesystem discovery and metadata scanning on non-macOS platforms.
#[cfg(not(target_os = "macos"))]
const MAX_SCAN_THREADS: usize = 16;

/// Shared bounded `rayon` pool used by clean discovery and target scanning.
static SCAN_THREAD_POOL: OnceLock<Option<rayon::ThreadPool>> = OnceLock::new();

/// Size of the reusable `getattrlistbulk` buffer in 64-bit words (64 KiB, 8-byte aligned).
#[cfg(target_os = "macos")]
const BULK_BUFFER_WORDS: usize = 8192;

/// `ATTR_CMN_ERROR` bit from macOS `<sys/attr.h>`, placed immediately after `ATTR_CMN_RETURNED_ATTRS`.
#[cfg(target_os = "macos")]
const ATTR_CMN_ERROR: libc::attrgroup_t = 0x2000_0000;

/// `VDIR` enumerator value from macOS `<sys/vnode.h>`.
#[cfg(target_os = "macos")]
const VNODE_TYPE_DIR: u32 = 2;

/// Number of nanoseconds in one second for `timespec` conversion.
#[cfg(unix)]
const NANOS_PER_SECOND: u32 = 1_000_000_000;

#[cfg(target_os = "macos")]
thread_local! {
    /// Reusable 64 KiB aligned buffer per worker thread for `getattrlistbulk`.
    static BULK_ATTR_BUFFER: RefCell<Vec<u64>> = RefCell::new(vec![0_u64; BULK_BUFFER_WORDS]);
}

/// Metadata for a single direct child entry inside a directory.
#[derive(Clone, Copy, Debug)]
pub(super) struct DirEntryInfo<'name> {
    /// File name component of the entry (never `.` or `..`).
    pub name: &'name OsStr,
    /// Whether the entry is a real directory rather than a regular file or symbolic link.
    pub is_dir: bool,
    /// Logical byte size of the entry (`0` for directories).
    pub size: u64,
    /// Last modification time of the entry, when available and requested.
    pub modified: Option<SystemTime>,
}

/// Decoded `attribute_set_t` returned for each `getattrlistbulk` entry.
#[cfg(target_os = "macos")]
#[derive(Clone, Copy, Debug)]
struct ReturnedAttrSet {
    common: u32,
    file: u32,
}

/// RAII wrapper around a POSIX `DIR` handle that closes it on drop.
#[cfg(all(unix, not(target_os = "macos")))]
struct DirStream {
    raw: *mut libc::DIR,
}

#[cfg(all(unix, not(target_os = "macos")))]
impl DirStream {
    /// Take ownership of an open directory descriptor as a `DIR` stream.
    fn from_fd(fd: OwnedFd) -> io::Result<Self> {
        let raw_fd = std::os::fd::IntoRawFd::into_raw_fd(fd);
        // SAFETY: `raw_fd` is a valid open directory descriptor whose ownership transfers to `fdopendir` on success.
        #[expect(unsafe_code, reason = "wrapping an open directory descriptor with fdopendir")]
        let raw = unsafe { libc::fdopendir(raw_fd) };
        if raw.is_null() {
            let error = io::Error::last_os_error();
            // SAFETY: `fdopendir` failed, so `raw_fd` is still owned by us and must be closed.
            #[expect(unsafe_code, reason = "closing directory descriptor after failed fdopendir")]
            unsafe {
                libc::close(raw_fd);
            }
            return Err(error);
        }
        Ok(Self { raw })
    }

    /// Return the underlying directory file descriptor for `fstatat` calls.
    fn dir_fd(&self) -> libc::c_int {
        // SAFETY: `self.raw` is a live `DIR` handle for the duration of `&self`.
        #[expect(unsafe_code, reason = "reading directory descriptor via dirfd")]
        unsafe {
            libc::dirfd(self.raw)
        }
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
impl Drop for DirStream {
    fn drop(&mut self) {
        // SAFETY: `self.raw` was returned by `fdopendir` and is closed exactly once on drop.
        #[expect(unsafe_code, reason = "closing DIR stream with closedir")]
        unsafe {
            libc::closedir(self.raw);
        }
    }
}

/// Execute `work` on the bounded clean I/O thread pool so recursive `rayon` walks avoid filesystem lock contention.
pub(super) fn run_in_scan_pool<T: Send>(work: impl FnOnce() -> T + Send) -> T {
    let pool = SCAN_THREAD_POOL.get_or_init(|| {
        let threads = configured_scan_threads();
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|index| format!("xtask-clean-{index}"))
            .build()
            .ok()
    });
    if let Some(pool) = pool {
        pool.install(work)
    } else {
        work()
    }
}

/// Visit every direct child entry of `dir` without following symbolic links.
///
/// When `need_dir_mtime` is `false`,
/// implementations may omit `modified` for real directories to avoid unnecessary metadata queries.
///
/// # Errors
///
/// Returns an error if `dir` cannot be opened or read.
pub(super) fn visit_dir_entries(
    dir: &Path,
    need_dir_mtime: bool,
    visit: &mut impl FnMut(DirEntryInfo<'_>),
) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        visit_dir_entries_macos(dir, need_dir_mtime, visit)
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        visit_dir_entries_unix(dir, need_dir_mtime, visit)
    }
    #[cfg(not(unix))]
    {
        visit_dir_entries_std(dir, need_dir_mtime, visit)
    }
}

/// Determine the worker count for [`SCAN_THREAD_POOL`], honoring an explicit `RAYON_NUM_THREADS` override.
fn configured_scan_threads() -> usize {
    if let Ok(value) = std::env::var("RAYON_NUM_THREADS")
        && let Ok(parsed) = value.trim().parse::<usize>()
        && parsed > 0
    {
        return parsed;
    }
    let available = std::thread::available_parallelism().map_or(4, std::num::NonZeroUsize::get);
    available.clamp(1, MAX_SCAN_THREADS)
}

/// Portable directory visitor built on [`std::fs::read_dir`].
fn visit_dir_entries_std(dir: &Path, need_dir_mtime: bool, visit: &mut impl FnMut(DirEntryInfo<'_>)) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let Ok(entry) = entry else {
            continue;
        };
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let name = entry.file_name();
        if file_type.is_dir() {
            let modified = if need_dir_mtime {
                entry.metadata().ok().and_then(|meta| meta.modified().ok())
            } else {
                None
            };
            visit(DirEntryInfo {
                name: name.as_os_str(),
                is_dir: true,
                size: 0,
                modified,
            });
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        visit(DirEntryInfo {
            name: name.as_os_str(),
            is_dir: false,
            size: meta.len(),
            modified: meta.modified().ok(),
        });
    }
    Ok(())
}

/// Open `dir` as a read-only directory file descriptor without following symlinks on the final component.
#[cfg(unix)]
fn open_directory_fd(dir: &Path) -> io::Result<OwnedFd> {
    let c_path = CString::new(dir.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains an interior NUL byte"))?;
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW;
    // SAFETY: `c_path` is a valid NUL-terminated path string.
    #[expect(unsafe_code, reason = "opening a directory descriptor with open(2)")]
    let raw_fd = unsafe { libc::open(c_path.as_ptr(), flags) };
    if raw_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw_fd` is a newly opened descriptor owned exclusively by this `OwnedFd`.
    #[expect(unsafe_code, reason = "wrapping newly opened directory descriptor in OwnedFd")]
    let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    Ok(owned)
}

/// Query exact size and modification time for one entry via `fstatat(..., AT_SYMLINK_NOFOLLOW)`.
#[cfg(unix)]
fn fstatat_entry(dir_fd: libc::c_int, name_cstr: &std::ffi::CStr) -> Option<(bool, u64, Option<SystemTime>)> {
    // SAFETY: `libc::stat` is a plain C data struct and zero-initialization is valid.
    #[expect(unsafe_code, reason = "zero-initializing libc::stat for fstatat")]
    let mut stat_buf: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `dir_fd` is an open directory fd, `name_cstr` is NUL-terminated, and `stat_buf` is writable.
    #[expect(unsafe_code, reason = "calling fstatat with AT_SYMLINK_NOFOLLOW")]
    let rc = unsafe { libc::fstatat(dir_fd, name_cstr.as_ptr(), &raw mut stat_buf, libc::AT_SYMLINK_NOFOLLOW) };
    if rc != 0 {
        return None;
    }
    let is_dir = (stat_buf.st_mode & libc::S_IFMT) == libc::S_IFDIR;
    let size = if is_dir {
        0
    } else {
        u64::try_from(stat_buf.st_size).unwrap_or(0)
    };
    #[allow(
        clippy::useless_conversion,
        reason = "stat mtime field widths differ across Unix targets"
    )]
    let modified = timespec_to_system_time(i64::from(stat_buf.st_mtime), i64::from(stat_buf.st_mtime_nsec));
    Some((is_dir, size, modified))
}

/// Convert a POSIX `(seconds, nanoseconds)` pair into a [`SystemTime`], preserving pre-epoch timestamps.
#[cfg(unix)]
fn timespec_to_system_time(seconds: i64, nanoseconds: i64) -> Option<SystemTime> {
    let nanos = u32::try_from(nanoseconds).ok()?;
    if nanos >= NANOS_PER_SECOND {
        return None;
    }
    if seconds >= 0 {
        let secs = u64::try_from(seconds).ok()?;
        UNIX_EPOCH.checked_add(Duration::new(secs, nanos))
    } else {
        let abs_secs = seconds.unsigned_abs();
        if nanos == 0 {
            UNIX_EPOCH.checked_sub(Duration::from_secs(abs_secs))
        } else {
            let sub_secs = abs_secs.checked_sub(1)?;
            let sub_nanos = NANOS_PER_SECOND.checked_sub(nanos)?;
            UNIX_EPOCH.checked_sub(Duration::new(sub_secs, sub_nanos))
        }
    }
}

/// macOS bulk directory enumeration using `getattrlistbulk(2)`.
#[cfg(target_os = "macos")]
fn visit_dir_entries_macos(
    dir: &Path,
    need_dir_mtime: bool,
    visit: &mut impl FnMut(DirEntryInfo<'_>),
) -> io::Result<()> {
    let dir_fd = open_directory_fd(dir)?;
    BULK_ATTR_BUFFER.with(|cell| {
        if let Ok(mut buffer) = cell.try_borrow_mut() {
            visit_dir_entries_macos_with_buffer(dir, dir_fd.as_raw_fd(), &mut buffer, need_dir_mtime, visit)
        } else {
            let mut fallback_buffer = vec![0_u64; BULK_BUFFER_WORDS];
            visit_dir_entries_macos_with_buffer(dir, dir_fd.as_raw_fd(), &mut fallback_buffer, need_dir_mtime, visit)
        }
    })
}

/// Read all entries from `dir_fd` using `getattrlistbulk` into `buffer`, falling back to `std::fs::read_dir`
/// if the filesystem rejects bulk attribute queries on the first batch.
#[cfg(target_os = "macos")]
fn visit_dir_entries_macos_with_buffer(
    dir: &Path,
    dir_fd: libc::c_int,
    buffer: &mut [u64],
    need_dir_mtime: bool,
    visit: &mut impl FnMut(DirEntryInfo<'_>),
) -> io::Result<()> {
    let mut attr_list = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: libc::ATTR_CMN_RETURNED_ATTRS
            | libc::ATTR_CMN_NAME
            | ATTR_CMN_ERROR
            | libc::ATTR_CMN_OBJTYPE
            | libc::ATTR_CMN_MODTIME,
        volattr: 0,
        dirattr: 0,
        fileattr: libc::ATTR_FILE_DATALENGTH,
        forkattr: 0,
    };

    let buffer_byte_len = std::mem::size_of_val(buffer);
    let mut emitted_any = false;

    loop {
        // SAFETY: `dir_fd` is an open directory fd, `attr_list` is initialized, and `buffer` is valid writable memory.
        #[expect(unsafe_code, reason = "calling macOS getattrlistbulk(2) for bulk directory metadata")]
        let count = unsafe {
            libc::getattrlistbulk(
                dir_fd,
                (&raw mut attr_list).cast(),
                buffer.as_mut_ptr().cast(),
                buffer_byte_len,
                0,
            )
        };

        if count == 0 {
            return Ok(());
        }
        if count < 0 {
            let error = io::Error::last_os_error();
            let raw = error.raw_os_error();
            if !emitted_any
                && matches!(
                    raw,
                    Some(libc::ENOTSUP | libc::EOPNOTSUPP | libc::EINVAL | libc::ERANGE | libc::ENOSYS)
                )
            {
                return visit_dir_entries_std(dir, need_dir_mtime, visit);
            }
            return Err(error);
        }

        // SAFETY: `buffer` holds `buffer_byte_len` initialized bytes written by the kernel.
        #[expect(unsafe_code, reason = "reinterpreting aligned u64 bulk attribute buffer as bytes")]
        let bytes: &[u8] = unsafe { std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), buffer_byte_len) };

        let entry_count = usize::try_from(count).unwrap_or(0);
        parse_bulk_entries(dir_fd, bytes, entry_count, need_dir_mtime, visit);
        emitted_any = true;
    }
}

/// Safely decode `entry_count` packed records from a `getattrlistbulk` byte buffer.
#[cfg(target_os = "macos")]
fn parse_bulk_entries(
    dir_fd: libc::c_int,
    buffer: &[u8],
    entry_count: usize,
    need_dir_mtime: bool,
    visit: &mut impl FnMut(DirEntryInfo<'_>),
) {
    let mut entry_offset = 0_usize;

    for _ in 0..entry_count {
        let Some(entry_length_u32) = read_u32_ne(buffer, entry_offset) else {
            break;
        };
        let entry_length = usize::try_from(entry_length_u32).unwrap_or(0);
        if entry_length < 4 {
            break;
        }
        let Some(entry_end) = entry_offset.checked_add(entry_length) else {
            break;
        };
        let Some(record) = buffer.get(entry_offset..entry_end) else {
            break;
        };
        entry_offset = entry_end;
        parse_single_bulk_record(dir_fd, record, need_dir_mtime, visit);
    }
}

/// Decode one packed `getattrlistbulk` entry record and pass it to `visit`.
#[cfg(target_os = "macos")]
fn parse_single_bulk_record(
    dir_fd: libc::c_int,
    record: &[u8],
    need_dir_mtime: bool,
    visit: &mut impl FnMut(DirEntryInfo<'_>),
) {
    let mut cursor = 4_usize;
    let Some(returned) = read_returned_attr_set(record, &mut cursor) else {
        return;
    };

    // Per getattrlistbulk(2), ATTR_CMN_ERROR immediately follows ATTR_CMN_RETURNED_ATTRS.
    let entry_error = if (returned.common & ATTR_CMN_ERROR) != 0 {
        let Some(code) = read_u32_ne_advance(record, &mut cursor) else {
            return;
        };
        code
    } else {
        0_u32
    };

    let name_slice_with_nul = if (returned.common & libc::ATTR_CMN_NAME) != 0 {
        let ref_start = cursor;
        let Some(data_offset) = read_i32_ne_advance(record, &mut cursor) else {
            return;
        };
        let Some(data_length) = read_u32_ne_advance(record, &mut cursor) else {
            return;
        };
        let Some(name_start) = ref_start.checked_add_signed(isize::try_from(data_offset).unwrap_or(0)) else {
            return;
        };
        let Some(name_end) = name_start.checked_add(usize::try_from(data_length).unwrap_or(0)) else {
            return;
        };
        record.get(name_start..name_end)
    } else {
        None
    };

    if entry_error != 0 {
        return;
    }
    let Some(raw_name) = name_slice_with_nul else {
        return;
    };
    let name_bytes = strip_nul_terminator(raw_name);
    if name_bytes.is_empty() || name_bytes == b"." || name_bytes == b".." {
        return;
    }

    let obj_type = if (returned.common & libc::ATTR_CMN_OBJTYPE) != 0 {
        read_u32_ne_advance(record, &mut cursor)
    } else {
        None
    };

    let modified = if (returned.common & libc::ATTR_CMN_MODTIME) != 0 {
        let Some(seconds) = read_i64_ne_advance(record, &mut cursor) else {
            return;
        };
        let Some(nanoseconds) = read_i64_ne_advance(record, &mut cursor) else {
            return;
        };
        timespec_to_system_time(seconds, nanoseconds)
    } else {
        None
    };

    let data_length = if (returned.file & libc::ATTR_FILE_DATALENGTH) != 0 {
        read_i64_ne_advance(record, &mut cursor)
    } else {
        None
    };

    let os_name = OsStr::from_bytes(name_bytes);
    if obj_type == Some(VNODE_TYPE_DIR) {
        visit(DirEntryInfo {
            name: os_name,
            is_dir: true,
            size: 0,
            modified: if need_dir_mtime { modified } else { None },
        });
        return;
    }

    if let (Some(_), Some(size_i64)) = (obj_type, data_length) {
        let size = u64::try_from(size_i64).unwrap_or(0);
        visit(DirEntryInfo {
            name: os_name,
            is_dir: false,
            size,
            modified,
        });
        return;
    }

    // Symlinks and special files do not populate `ATTR_FILE_DATALENGTH`,
    // so query exact lstat size via `fstatat`.
    if let Ok(name_cstr) = CString::new(name_bytes)
        && let Some((is_dir, size, stat_modified)) = fstatat_entry(dir_fd, &name_cstr)
    {
        visit(DirEntryInfo {
            name: os_name,
            is_dir,
            size,
            modified: if is_dir && !need_dir_mtime {
                None
            } else {
                stat_modified.or(modified)
            },
        });
    }
}

/// Read an `attribute_set_t` (five 32-bit attribute masks) and advance `cursor`.
#[cfg(target_os = "macos")]
fn read_returned_attr_set(buffer: &[u8], cursor: &mut usize) -> Option<ReturnedAttrSet> {
    let common = read_u32_ne_advance(buffer, cursor)?;
    let _vol = read_u32_ne_advance(buffer, cursor)?;
    let _dir = read_u32_ne_advance(buffer, cursor)?;
    let file = read_u32_ne_advance(buffer, cursor)?;
    let _fork = read_u32_ne_advance(buffer, cursor)?;
    Some(ReturnedAttrSet { common, file })
}

/// Strip the trailing NUL terminator (and any trailing NUL padding) from a C string slice.
#[cfg(target_os = "macos")]
fn strip_nul_terminator(bytes: &[u8]) -> &[u8] {
    let end = bytes.iter().position(|&byte| byte == 0).unwrap_or(bytes.len());
    bytes.get(..end).unwrap_or_default()
}

/// Read a native-endian `u32` at `offset` from `buffer`.
#[cfg(target_os = "macos")]
fn read_u32_ne(buffer: &[u8], offset: usize) -> Option<u32> {
    let end = offset.checked_add(4)?;
    let bytes: [u8; 4] = buffer.get(offset..end)?.try_into().ok()?;
    Some(u32::from_ne_bytes(bytes))
}

/// Read a native-endian `u32` at `*cursor` and advance `*cursor` by 4 bytes.
#[cfg(target_os = "macos")]
fn read_u32_ne_advance(buffer: &[u8], cursor: &mut usize) -> Option<u32> {
    let value = read_u32_ne(buffer, *cursor)?;
    *cursor = cursor.checked_add(4)?;
    Some(value)
}

/// Read a native-endian `i32` at `*cursor` and advance `*cursor` by 4 bytes.
#[cfg(target_os = "macos")]
fn read_i32_ne_advance(buffer: &[u8], cursor: &mut usize) -> Option<i32> {
    let end = cursor.checked_add(4)?;
    let bytes: [u8; 4] = buffer.get(*cursor..end)?.try_into().ok()?;
    *cursor = end;
    Some(i32::from_ne_bytes(bytes))
}

/// Read a native-endian `i64` at `*cursor` and advance `*cursor` by 8 bytes.
#[cfg(target_os = "macos")]
fn read_i64_ne_advance(buffer: &[u8], cursor: &mut usize) -> Option<i64> {
    let end = cursor.checked_add(8)?;
    let bytes: [u8; 8] = buffer.get(*cursor..end)?.try_into().ok()?;
    *cursor = end;
    Some(i64::from_ne_bytes(bytes))
}

/// Non-macOS Unix directory enumeration using `fdopendir` + `fstatat(dir_fd, ...)`.
#[cfg(all(unix, not(target_os = "macos")))]
fn visit_dir_entries_unix(
    dir: &Path,
    need_dir_mtime: bool,
    visit: &mut impl FnMut(DirEntryInfo<'_>),
) -> io::Result<()> {
    let dir_fd = open_directory_fd(dir)?;
    let stream = DirStream::from_fd(dir_fd)?;
    let raw_dir_fd = stream.dir_fd();

    loop {
        // SAFETY: `stream.raw` is a valid open `DIR` pointer owned exclusively by this function.
        #[expect(unsafe_code, reason = "iterating directory entries with readdir(3)")]
        let entry_ptr = unsafe { libc::readdir(stream.raw) };
        if entry_ptr.is_null() {
            break;
        }
        // SAFETY: `entry_ptr` is non-null and valid until the next `readdir` or `closedir` call.
        #[expect(unsafe_code, reason = "reading fields of a non-null dirent pointer")]
        let (name_cstr, d_type) = unsafe {
            let name_ptr = (&raw const (*entry_ptr).d_name).cast::<libc::c_char>();
            (std::ffi::CStr::from_ptr(name_ptr), (*entry_ptr).d_type)
        };
        let name_bytes = name_cstr.to_bytes();
        if name_bytes.is_empty() || name_bytes == b"." || name_bytes == b".." {
            continue;
        }
        let os_name = OsStr::from_bytes(name_bytes);

        if d_type == libc::DT_DIR && !need_dir_mtime {
            visit(DirEntryInfo {
                name: os_name,
                is_dir: true,
                size: 0,
                modified: None,
            });
            continue;
        }

        if let Some((is_dir, size, modified)) = fstatat_entry(raw_dir_fd, name_cstr) {
            visit(DirEntryInfo {
                name: os_name,
                is_dir,
                size,
                modified: if is_dir && !need_dir_mtime { None } else { modified },
            });
        }
    }

    Ok(())
}

#[cfg(test)]
mod test_dir_scan {
    use std::collections::BTreeMap;
    use std::ffi::OsString;
    use std::time::{Duration, UNIX_EPOCH};

    use cli_tools_common::test_support::TempTree;

    use super::*;

    type DirVisitFn = fn(&Path, bool, &mut dyn FnMut(DirEntryInfo<'_>)) -> io::Result<()>;

    #[derive(Debug, Eq, PartialEq)]
    struct RecordedEntry {
        is_dir: bool,
        size: u64,
        modified_secs: Option<u64>,
    }

    fn collect_with(dir: &Path, need_dir_mtime: bool, reader: DirVisitFn) -> BTreeMap<OsString, RecordedEntry> {
        let mut entries = BTreeMap::new();
        reader(dir, need_dir_mtime, &mut |entry| {
            let modified_secs = entry
                .modified
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map(|duration| duration.as_secs());
            entries.insert(
                entry.name.to_os_string(),
                RecordedEntry {
                    is_dir: entry.is_dir,
                    size: entry.size,
                    modified_secs,
                },
            );
        })
        .unwrap();
        entries
    }

    fn call_fast(dir: &Path, need_dir_mtime: bool, cb: &mut dyn FnMut(DirEntryInfo<'_>)) -> io::Result<()> {
        visit_dir_entries(dir, need_dir_mtime, &mut |entry| cb(entry))
    }

    fn call_std(dir: &Path, need_dir_mtime: bool, cb: &mut dyn FnMut(DirEntryInfo<'_>)) -> io::Result<()> {
        visit_dir_entries_std(dir, need_dir_mtime, &mut |entry| cb(entry))
    }

    #[test]
    fn fast_visitor_matches_std_on_files_dirs_unicode_and_symlinks() {
        let tree = TempTree::new();
        tree.file_with("empty.bin", "");
        let aged = tree.file_with("data.bin", vec![b'a'; 4096]);
        tree.file_with("tähtien-sota-映画.txt", "unicode payload");
        tree.file_with("subdir/nested.bin", "nested");
        tree.dir("empty-dir");

        let ten_days_ago = SystemTime::now().checked_sub(Duration::from_hours(240)).unwrap();
        fs::File::options()
            .write(true)
            .open(&aged)
            .unwrap()
            .set_modified(ten_days_ago)
            .unwrap();

        #[cfg(unix)]
        {
            assert!(cli_tools_common::test_support::create_symlink(
                &aged,
                &tree.join("file-link")
            ));
            assert!(cli_tools_common::test_support::create_symlink(
                &tree.join("subdir"),
                &tree.join("dir-link")
            ));
            assert!(cli_tools_common::test_support::create_symlink(
                &tree.join("does-not-exist"),
                &tree.join("dangling-link")
            ));
        }

        let fast_no_dir_mtime = collect_with(tree.path(), false, call_fast);
        let std_no_dir_mtime = collect_with(tree.path(), false, call_std);
        assert_eq!(fast_no_dir_mtime, std_no_dir_mtime);

        let fast_with_dir_mtime = collect_with(tree.path(), true, call_fast);
        let std_with_dir_mtime = collect_with(tree.path(), true, call_std);
        assert_eq!(fast_with_dir_mtime, std_with_dir_mtime);
    }

    #[test]
    fn fast_visitor_handles_multi_batch_large_directory() {
        let tree = TempTree::new();
        for index in 0..1200 {
            tree.file_with(&format!("entry_{index:04}_with_longer_filename_payload.dat"), "hello");
        }

        let fast = collect_with(tree.path(), false, call_fast);
        let reference = collect_with(tree.path(), false, call_std);
        assert_eq!(fast.len(), 1200);
        assert_eq!(fast, reference);
    }

    #[cfg(unix)]
    #[test]
    fn timespec_conversion_handles_epoch_positive_and_negative_values() {
        assert_eq!(timespec_to_system_time(0, 0), Some(UNIX_EPOCH));
        assert_eq!(
            timespec_to_system_time(100, 250_000_000),
            Some(UNIX_EPOCH + Duration::new(100, 250_000_000))
        );
        assert_eq!(
            timespec_to_system_time(-1, 200_000_000),
            UNIX_EPOCH.checked_sub(Duration::from_millis(800))
        );
        assert_eq!(
            timespec_to_system_time(-5, 0),
            UNIX_EPOCH.checked_sub(Duration::from_secs(5))
        );
        assert_eq!(timespec_to_system_time(10, 1_000_000_000), None);
        assert_eq!(timespec_to_system_time(10, -1), None);
    }
}
