//! NTFS Master File Table (MFT) scanner.
//!
//! This module provides direct MFT reading for fast file system indexing on Windows.
//! Reading the MFT directly bypasses Windows file APIs and can scan millions of files in seconds.
//!
//! # Requirements
//! - Administrator privileges are required to read the MFT directly.
//! - Only works on NTFS-formatted volumes.
//! - Does NOT work on network drives, even if they report as NTFS.

// The Windows MFT reading calls raw Win32 APIs throughout this module.
#![allow(unsafe_code, reason = "reading the NTFS master file table calls the Win32 API")]

use std::collections::HashMap;
#[cfg(windows)]
use std::os::windows::ffi::OsStrExt;
#[cfg(windows)]
use std::path::Path;
#[cfg(any(windows, test))]
use std::time::{Duration, SystemTime};

#[cfg(windows)]
use anyhow::Context;
use anyhow::{Result, bail};
#[cfg(windows)]
use cli_tools_common::with_verbatim_prefix;
use filefind_common::scope::has_system_component;
use filefind_common::types::{FileEntry, IndexedVolume};
use filefind_common::walk::{DEFAULT_METADATA_THREADS, FileMetadata, fill_file_metadata};
#[cfg(windows)]
use tracing::debug;

#[cfg(windows)]
use windows::Win32::Foundation::{CloseHandle, FILETIME, HANDLE};
#[cfg(windows)]
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    GetFileAttributesExW, GetFileExInfoStandard, GetVolumeInformationW, OPEN_EXISTING, WIN32_FILE_ATTRIBUTE_DATA,
};
#[cfg(windows)]
use windows::Win32::System::IO::DeviceIoControl;
#[cfg(windows)]
use windows::Win32::System::Ioctl::{FSCTL_ENUM_USN_DATA, FSCTL_GET_NTFS_VOLUME_DATA, NTFS_VOLUME_DATA_BUFFER};
#[cfg(windows)]
use windows::core::PCWSTR;

#[cfg(windows)]
use filefind_common::types::VolumeType;

#[cfg(test)]
use crate::usn_buffer::FILE_ATTRIBUTE_DIRECTORY;
use crate::usn_buffer::{self, UsnRecord};

/// Time from the start of Windows file times, the year 1601, to the Unix epoch.
#[cfg(windows)]
const FILE_TIME_TO_UNIX_EPOCH: Duration = Duration::from_hours(3_234_576);

/// Win32 error code `FSCTL_ENUM_USN_DATA` returns after the last MFT entry.
#[cfg_attr(not(windows), allow(dead_code))]
const ERROR_HANDLE_EOF: u32 = 38;

/// Size of the buffer for reading MFT records.
#[cfg_attr(not(windows), allow(dead_code))]
const MFT_BUFFER_SIZE: usize = 64 * 1024;

/// File attribute flag for hidden files.
#[cfg_attr(not(test), allow(dead_code))]
const FILE_ATTRIBUTE_HIDDEN: u32 = 0x02;

/// MFT file reference number of the volume root directory.
#[cfg_attr(not(windows), allow(dead_code))]
const ROOT_REFERENCE: u64 = 5;

/// Maximum number of ancestors visited while building one full path.
#[cfg_attr(not(windows), allow(dead_code))]
const MAX_PATH_DEPTH: usize = 256;

/// MFT scanner for indexing NTFS volumes.
pub struct MftScanner {
    /// Drive letter (e.g., "C").
    #[cfg_attr(not(windows), allow(dead_code))]
    drive_letter: char,

    /// Volume handle.
    #[cfg(windows)]
    volume_handle: HANDLE,

    /// Placeholder for non-Windows.
    #[cfg(not(windows))]
    _placeholder: (),
}

/// Raw MFT entry data before path resolution.
#[derive(Debug, Clone)]
#[cfg_attr(not(test), allow(dead_code))]
struct MftEntry {
    /// File reference number (unique ID within the volume).
    file_reference: u64,

    /// Parent file reference number.
    parent_reference: u64,

    /// File name.
    name: String,

    /// File attributes.
    attributes: u32,

    /// File size in bytes.
    size: u64,

    /// Whether this is a directory.
    is_directory: bool,
}

/// Memo of resolved directory paths used to build the full path of every MFT entry.
///
/// Each parent directory is resolved once, so building a path is one lookup and one concatenation
/// instead of a walk over every ancestor.
/// The paths match [`MftScanner::build_full_path`], which stays the fallback for cycles and over deep chains.
#[cfg_attr(not(windows), allow(dead_code))]
struct DirectoryPathMemo<'a> {
    /// Every MFT entry by file reference number.
    ref_map: &'a HashMap<u64, &'a MftEntry>,
    /// Resolved ancestor path by directory reference number, or `None` when the chain never reaches the root.
    resolved: HashMap<u64, Option<ResolvedDirectory>>,
    /// Directory references waiting to be resolved, reused between lookups.
    pending: Vec<u64>,
}

/// The ancestor path of one directory as [`MftScanner::build_full_path`] would build it for a child.
#[derive(Debug, Clone)]
#[cfg_attr(not(windows), allow(dead_code))]
struct ResolvedDirectory {
    /// The non-empty names from the root down to this directory joined with backslashes, without the drive prefix.
    path: String,
    /// Number of ancestors a child walks through this directory until its chain ends.
    walk_length: usize,
}

impl MftScanner {
    /// Create a new MFT scanner for the specified drive.
    ///
    /// # Arguments
    /// * `drive_letter` - The drive letter to scan (e.g., 'C').
    ///
    /// # Errors
    /// Returns an error if the volume cannot be opened or is not NTFS.
    #[cfg(windows)]
    pub fn new(drive_letter: char) -> Result<Self> {
        let drive_letter = drive_letter.to_ascii_uppercase();

        // Verify the volume is NTFS
        if !Self::is_ntfs_volume(drive_letter)? {
            bail!("Volume {drive_letter}:\\ is not a local NTFS volume");
        }

        // Open the volume for direct access
        let volume_path: Vec<u16> = format!("\\\\.\\{drive_letter}:")
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();

        let volume_handle = unsafe {
            CreateFileW(
                PCWSTR(volume_path.as_ptr()),
                // GENERIC_READ
                0x8000_0000,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                None,
            )
            .context("Failed to open volume for MFT access")?
        };

        debug!("Opened volume {drive_letter}: for MFT scanning");

        Ok(Self {
            drive_letter,
            volume_handle,
        })
    }

    /// Create a new MFT scanner (non-Windows stub).
    ///
    /// # Errors
    /// Always returns an error on non-Windows platforms.
    #[cfg(not(windows))]
    pub fn new(_drive_letter: char) -> Result<Self> {
        bail!("MFT scanning is only supported on Windows");
    }

    /// Scan the MFT and return all file entries.
    ///
    /// # Errors
    /// Returns an error if the MFT cannot be read.
    #[expect(dead_code, reason = "public API for full volume scanning")]
    #[cfg(windows)]
    pub fn scan(&self) -> Result<Vec<FileEntry>> {
        self.scan_filtered(&[], |_| true)
    }

    /// Scan the MFT (non-Windows stub).
    ///
    /// # Errors
    /// Always returns an error on non-Windows platforms.
    #[expect(dead_code, reason = "public API for full volume scanning")]
    #[expect(clippy::unused_self, reason = "signature mirrors the Windows implementation")]
    #[cfg(not(windows))]
    pub fn scan(&self) -> Result<Vec<FileEntry>> {
        bail!("MFT scanning is only supported on Windows");
    }

    /// Scan the MFT and return file entries filtered by path prefixes.
    ///
    /// If `path_filters` is empty, returns all entries.
    /// Otherwise, only returns entries whose full path starts with one of the filter paths.
    ///
    /// This allows using fast MFT scanning even when only indexing specific directories.
    ///
    /// # Arguments
    /// * `path_filters` - List of path prefixes to filter by (e.g., `["C:\\Users", "C:\\Projects"]`)
    /// * `is_included` - Whether the index takes a path, asked before the file is read
    ///
    /// # Errors
    /// Returns an error if the MFT cannot be read.
    #[cfg(windows)]
    pub fn scan_filtered(&self, path_filters: &[String], is_included: impl Fn(&str) -> bool) -> Result<Vec<FileEntry>> {
        if path_filters.is_empty() {
            debug!("{}: Scanning full drive", self.drive_letter);
        } else {
            debug!(
                "{}: Filtering to {} path(s): {:?}",
                self.drive_letter,
                path_filters.len(),
                path_filters
            );
        }

        // Get NTFS volume data
        let volume_data = self.get_ntfs_volume_data()?;
        let total_mft_records =
            volume_data.MftValidDataLength as u64 / u64::from(volume_data.BytesPerFileRecordSegment);

        debug!("MFT contains approximately {} records", total_mft_records);

        // Read all MFT entries
        let mft_entries = self.enumerate_mft_entries()?;
        debug!("Read {} MFT entries", mft_entries.len());

        // Resolve full paths, dropping ignored and filtered out entries before reading sizes and times
        let file_entries = self.resolve_entries(&mft_entries, path_filters, is_included, Self::read_file_metadata)?;
        debug!("Resolved {} file entries with paths", file_entries.len());

        if path_filters.is_empty() {
            debug!("{}: Found {} file entries", self.drive_letter, file_entries.len());
        } else {
            debug!("{}: Filtered to {} file entries", self.drive_letter, file_entries.len());
        }
        Ok(file_entries)
    }

    /// Scan the MFT with path filters (non-Windows stub).
    ///
    /// # Errors
    /// Always returns an error on non-Windows platforms.
    #[expect(clippy::unused_self, reason = "signature mirrors the Windows implementation")]
    #[cfg(not(windows))]
    pub fn scan_filtered(
        &self,
        _path_filters: &[String],
        _is_included: impl Fn(&str) -> bool,
    ) -> Result<Vec<FileEntry>> {
        bail!("MFT scanning is only supported on Windows");
    }

    /// Get volume information for the scanned drive.
    ///
    /// # Errors
    /// Returns an error if the volume information cannot be read, as on every platform but Windows.
    pub fn get_volume_info(&self) -> Result<IndexedVolume> {
        read_volume_info(self.drive_letter)
    }

    /// Get NTFS volume data structure.
    #[cfg(windows)]
    fn get_ntfs_volume_data(&self) -> Result<NTFS_VOLUME_DATA_BUFFER> {
        let mut volume_data: NTFS_VOLUME_DATA_BUFFER = unsafe { std::mem::zeroed() };
        let mut bytes_returned: u32 = 0;

        let success = unsafe {
            DeviceIoControl(
                self.volume_handle,
                FSCTL_GET_NTFS_VOLUME_DATA,
                None,
                0,
                Some((&raw mut volume_data).cast()),
                std::mem::size_of::<NTFS_VOLUME_DATA_BUFFER>() as u32,
                Some(&raw mut bytes_returned),
                None,
            )
            .is_ok()
        };

        if !success {
            bail!("Failed to get NTFS volume data");
        }

        Ok(volume_data)
    }

    /// Enumerate all MFT entries using `FSCTL_ENUM_USN_DATA`.
    #[cfg(windows)]
    fn enumerate_mft_entries(&self) -> Result<Vec<MftEntry>> {
        // Input structure for FSCTL_ENUM_USN_DATA
        #[repr(C)]
        struct MftEnumData {
            start_file_reference_number: u64,
            low_usn: i64,
            high_usn: i64,
            min_major_version: u16,
            max_major_version: u16,
        }

        let mut buffer = vec![0u8; MFT_BUFFER_SIZE];
        Self::collect_enumeration(|start_reference| {
            let enum_data = MftEnumData {
                start_file_reference_number: start_reference,
                low_usn: 0,
                high_usn: i64::MAX,
                min_major_version: 2,
                max_major_version: 3,
            };
            let mut bytes_returned: u32 = 0;
            let result = unsafe {
                DeviceIoControl(
                    self.volume_handle,
                    FSCTL_ENUM_USN_DATA,
                    Some((&raw const enum_data).cast()),
                    std::mem::size_of::<MftEnumData>() as u32,
                    Some(buffer.as_mut_ptr().cast()),
                    buffer.len() as u32,
                    Some(&raw mut bytes_returned),
                    None,
                )
            };
            match result {
                Ok(()) => Ok(buffer.get(..bytes_returned as usize).unwrap_or_default().to_vec()),
                // The HRESULT of a Win32 error holds the Win32 error code in its low 16 bits.
                Err(error) => Err(u32::from_ne_bytes(error.code().0.to_ne_bytes()) & 0xFFFF),
            }
        })
    }

    /// Resolve full paths for all MFT entries and build the file entries to index.
    ///
    /// Entries under an ignored path such as the recycle bin are dropped,
    /// and so are entries outside `path_filters` when it is not empty, and those that `is_included` rejects.
    /// Filters are normalized to lowercase backslash prefixes matched on a path component boundary.
    /// `read_metadata` is only called for the files that are kept,
    /// from several threads at once once every path is resolved, since those reads dominate a scan.
    #[cfg_attr(not(windows), allow(dead_code))]
    fn resolve_entries(
        &self,
        mft_entries: &[MftEntry],
        path_filters: &[String],
        is_included: impl Fn(&str) -> bool,
        read_metadata: impl Fn(&str) -> FileMetadata + Sync,
    ) -> Result<Vec<FileEntry>> {
        let normalized_filters = normalize_path_filters(path_filters);
        // Build a map of file reference -> entry for path resolution
        let mut ref_to_entry: HashMap<u64, &MftEntry> = HashMap::with_capacity(mft_entries.len());
        for entry in mft_entries {
            ref_to_entry.insert(entry.file_reference, entry);
        }
        let directory_count = mft_entries.iter().filter(|entry| entry.is_directory).count();
        let mut path_memo = DirectoryPathMemo::new(&ref_to_entry, directory_count);

        let mut file_entries = Vec::with_capacity(mft_entries.len());
        let volume_id = 0i64;
        let mut orphaned_directories = HashMap::with_capacity(directory_count);

        for entry in mft_entries {
            // Skip entries without names
            if entry.name.is_empty() {
                continue;
            }

            // Skip entries below NTFS metadata directories, which enumeration does not return
            if ends_at_missing_parent(&ref_to_entry, entry.parent_reference, &mut orphaned_directories) {
                continue;
            }

            // Build full path from the memoized parent directory path
            let full_path = path_memo.full_path(self, entry);

            // Skip system directories that should never be indexed
            if has_system_component(&full_path) {
                continue;
            }

            if !path_filters.is_empty() {
                let lowercase_path = full_path.to_lowercase();
                if !normalized_filters
                    .iter()
                    .any(|filter| matches_normalized_filter(&lowercase_path, filter))
                {
                    continue;
                }
            }

            if !is_included(&full_path) {
                continue;
            }

            let file_entry = FileEntry {
                id: None,
                volume_id,
                parent_id: None,
                name: entry.name.clone(),
                full_path,
                is_directory: entry.is_directory,
                size: 0,
                created_time: None,
                modified_time: None,
                mft_reference: Some(entry.file_reference),
            };

            file_entries.push(file_entry);
        }

        // The enumeration returns neither sizes nor times, so they are read for the kept files
        fill_file_metadata(&mut file_entries, DEFAULT_METADATA_THREADS, read_metadata)?;

        Ok(file_entries)
    }

    /// Build the full path for an entry by walking up the directory tree.
    #[cfg_attr(not(windows), allow(dead_code))]
    fn build_full_path(&self, entry: &MftEntry, ref_map: &HashMap<u64, &MftEntry>, root_ref: u64) -> String {
        let mut path_parts: Vec<&str> = vec![entry.name.as_str()];
        let mut current_ref = entry.parent_reference;
        let mut depth = 0;

        while current_ref != root_ref && depth < MAX_PATH_DEPTH {
            if let Some(parent) = ref_map.get(&current_ref) {
                if !parent.name.is_empty() {
                    path_parts.push(parent.name.as_str());
                }
                current_ref = parent.parent_reference;
            } else {
                break;
            }
            depth += 1;
        }

        // The drive letter and ":\\" prefix, the parts, and one separator between each pair of parts
        let parts_length: usize = path_parts.iter().map(|part| part.len()).sum();
        let mut full_path = String::with_capacity(self.drive_letter.len_utf8() + 2 + parts_length + path_parts.len());
        full_path.push(self.drive_letter);
        full_path.push_str(":\\");
        for (index, part) in path_parts.iter().rev().enumerate() {
            if index > 0 {
                full_path.push('\\');
            }
            full_path.push_str(part);
        }
        full_path
    }

    /// Check if a volume is a local NTFS volume.
    ///
    /// A remote drive is rejected before its volume information is read,
    /// since that call blocks for the network timeout on a disconnected mapping.
    #[cfg(windows)]
    fn is_ntfs_volume(drive_letter: char) -> Result<bool> {
        if cli_tools_common::is_network_path(std::path::Path::new(&format!("{drive_letter}:\\"))) {
            return Ok(false);
        }

        let root_path: Vec<u16> = format!("{drive_letter}:\\")
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();

        let mut fs_name_buffer = [0u16; 256];

        let success = unsafe {
            GetVolumeInformationW(
                PCWSTR(root_path.as_ptr()),
                None,
                None,
                None,
                None,
                Some(&mut fs_name_buffer),
            )
            .is_ok()
        };

        if !success {
            bail!("Failed to get volume information for {drive_letter}:\\");
        }

        let fs_name = String::from_utf16_lossy(&fs_name_buffer)
            .trim_end_matches('\0')
            .to_uppercase();

        Ok(is_local_ntfs(&fs_name, false))
    }

    /// Enumerate every MFT entry with `read_buffer`,
    /// which returns the output of one `FSCTL_ENUM_USN_DATA` call for a start file reference,
    /// or the Win32 error code of a failed call.
    #[cfg_attr(not(windows), allow(dead_code))]
    fn collect_enumeration(mut read_buffer: impl FnMut(u64) -> Result<Vec<u8>, u32>) -> Result<Vec<MftEntry>> {
        let mut entries = Vec::new();
        let mut start_reference = 0;
        loop {
            let buffer = match read_buffer(start_reference) {
                Ok(buffer) => buffer,
                Err(ERROR_HANDLE_EOF) => break,
                Err(error) => bail!(
                    "MFT enumeration failed with Win32 error {error} after {} entries",
                    entries.len()
                ),
            };
            if buffer.len() < 8 {
                break;
            }
            let (new_entries, next_reference) = Self::parse_mft_buffer(&buffer, buffer.len());
            entries.extend(new_entries);
            start_reference = next_reference;
        }
        Ok(entries)
    }

    /// Parse a buffer of MFT entries returned by `FSCTL_ENUM_USN_DATA`.
    ///
    /// The buffer layout matches the Windows kernel output:
    /// - `[0..8]`: Next file reference number (`u64`, little-endian)
    /// - `[8..]`:  Packed `USN_RECORD_V2`/`USN_RECORD_V3` records, each 8-byte aligned
    ///
    /// System MFT entries (file reference < 24) and entries with empty names are filtered out automatically.
    ///
    /// Returns the parsed entries and the next file reference from the buffer header.
    #[cfg_attr(not(windows), allow(dead_code))]
    fn parse_mft_buffer(buffer: &[u8], bytes_returned: usize) -> (Vec<MftEntry>, u64) {
        let buffer = buffer.get(..bytes_returned).unwrap_or(buffer);
        let Some(header) = usn_buffer::read_header(buffer) else {
            return (Vec::new(), 0);
        };
        let next_ref = u64::from_le_bytes(header);

        let entries = usn_buffer::records(buffer)
            .filter_map(Self::parse_usn_record)
            // Skip system files and special entries
            .filter(|entry| entry.file_reference >= 24 && !entry.name.is_empty())
            .collect();

        (entries, next_ref)
    }

    /// Parse the MFT entry of a raw USN record.
    #[cfg_attr(not(windows), allow(dead_code))]
    fn parse_usn_record(data: &[u8]) -> Option<MftEntry> {
        let record = UsnRecord::parse(data)?;
        Some(MftEntry {
            file_reference: record.file_reference,
            parent_reference: record.parent_reference,
            attributes: record.attributes,
            // Size is not available in the USN record.
            size: 0,
            is_directory: record.is_directory(),
            name: record.name,
        })
    }

    /// Read the size and the times of a file with one Windows API call.
    ///
    /// Returns the default when the file cannot be read.
    /// The call gets the verbatim form of the path, since it fails for any other one of 260 characters or more.
    #[cfg(windows)]
    fn read_file_metadata(path: &str) -> FileMetadata {
        let wide_path: Vec<u16> = with_verbatim_prefix(Path::new(path))
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();

        let mut file_data: WIN32_FILE_ATTRIBUTE_DATA = unsafe { std::mem::zeroed() };

        let success = unsafe {
            GetFileAttributesExW(
                PCWSTR(wide_path.as_ptr()),
                GetFileExInfoStandard,
                (&raw mut file_data).cast(),
            )
            .is_ok()
        };
        if !success {
            return FileMetadata::default();
        }

        FileMetadata {
            size: (u64::from(file_data.nFileSizeHigh) << 32) | u64::from(file_data.nFileSizeLow),
            created_time: system_time(file_data.ftCreationTime),
            modified_time: system_time(file_data.ftLastWriteTime),
        }
    }
}

#[cfg(windows)]
impl Drop for MftScanner {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.volume_handle);
        }
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
impl<'a> DirectoryPathMemo<'a> {
    /// Create an empty memo over `ref_map` with room for `directory_count` directories.
    fn new(ref_map: &'a HashMap<u64, &'a MftEntry>, directory_count: usize) -> Self {
        Self {
            ref_map,
            resolved: HashMap::with_capacity(directory_count),
            pending: Vec::new(),
        }
    }

    /// Build the full path of `entry`, identical to [`MftScanner::build_full_path`] with the root reference.
    fn full_path(&mut self, scanner: &MftScanner, entry: &MftEntry) -> String {
        let parent_reference = entry.parent_reference;
        if parent_reference == ROOT_REFERENCE || !self.ref_map.contains_key(&parent_reference) {
            return join_drive_path(scanner.drive_letter, "", &entry.name);
        }
        let ref_map = self.ref_map;
        self.resolve(parent_reference)
            .filter(|parent| parent.walk_length <= MAX_PATH_DEPTH)
            .map_or_else(
                || scanner.build_full_path(entry, ref_map, ROOT_REFERENCE),
                |parent| join_drive_path(scanner.drive_letter, &parent.path, &entry.name),
            )
    }

    /// Resolve the ancestor path of the directory `reference`, which must be in the reference map.
    ///
    /// Walks up iteratively until it reaches the root, a missing parent, or a resolved directory,
    /// then resolves every directory on the way back down.
    /// A cycle marks every directory on the walk unresolvable,
    /// and a walk longer than the depth limit gives up without memoizing anything.
    fn resolve(&mut self, reference: u64) -> Option<&ResolvedDirectory> {
        if !self.resolved.contains_key(&reference) {
            self.resolve_uncached(reference);
        }
        self.resolved.get(&reference).and_then(Option::as_ref)
    }

    /// Walk up from the unresolved directory `reference` and memoize the directories on the walk.
    fn resolve_uncached(&mut self, reference: u64) {
        self.pending.clear();
        let mut current = reference;
        let base = loop {
            if current == ROOT_REFERENCE {
                break Some(ResolvedDirectory {
                    path: String::new(),
                    walk_length: 0,
                });
            }
            if let Some(resolved) = self.resolved.get(&current) {
                break resolved.clone();
            }
            let Some(entry) = self.ref_map.get(&current) else {
                break Some(ResolvedDirectory {
                    path: String::new(),
                    walk_length: 0,
                });
            };
            if self.pending.contains(&current) {
                break None;
            }
            if self.pending.len() > MAX_PATH_DEPTH {
                return;
            }
            self.pending.push(current);
            current = entry.parent_reference;
        };

        let mut parent = base;
        while let Some(directory_reference) = self.pending.pop() {
            let resolved = parent.as_ref().and_then(|parent_directory| {
                let name = self.ref_map.get(&directory_reference)?.name.as_str();
                let path = if name.is_empty() {
                    parent_directory.path.clone()
                } else if parent_directory.path.is_empty() {
                    name.to_string()
                } else {
                    let mut path = String::with_capacity(parent_directory.path.len() + 1 + name.len());
                    path.push_str(&parent_directory.path);
                    path.push('\\');
                    path.push_str(name);
                    path
                };
                Some(ResolvedDirectory {
                    path,
                    walk_length: parent_directory.walk_length + 1,
                })
            });
            self.resolved.insert(directory_reference, resolved.clone());
            parent = resolved;
        }
    }
}

/// Detect all available local NTFS volumes on the system.
///
/// Remote drives are skipped before their volume information is read,
/// since that call blocks for the network timeout on a disconnected mapping.
#[cfg(windows)]
pub fn detect_ntfs_volumes() -> Vec<char> {
    ('A'..='Z').filter(|&letter| has_ntfs_volume(letter)).collect()
}

/// Detect all available NTFS volumes (non-Windows stub).
#[cfg(not(windows))]
pub const fn detect_ntfs_volumes() -> Vec<char> {
    Vec::new()
}

/// Whether a local NTFS volume is mounted at `drive_letter`.
#[cfg(windows)]
pub fn has_ntfs_volume(drive_letter: char) -> bool {
    let drive_path = format!("{drive_letter}:\\");
    if cli_tools_common::is_network_path(std::path::Path::new(&drive_path)) {
        return false;
    }

    let root_path: Vec<u16> = drive_path.encode_utf16().chain(std::iter::once(0)).collect();

    let mut fs_name_buffer = [0u16; 256];

    let success = unsafe {
        GetVolumeInformationW(
            PCWSTR(root_path.as_ptr()),
            None,
            None,
            None,
            None,
            Some(&mut fs_name_buffer),
        )
        .is_ok()
    };
    if !success {
        return false;
    }

    let fs_name = String::from_utf16_lossy(&fs_name_buffer)
        .trim_end_matches('\0')
        .to_uppercase();
    let is_ntfs = is_local_ntfs(&fs_name, false);
    if is_ntfs {
        debug!("Detected local NTFS volume: {drive_letter}:");
    }
    is_ntfs
}

/// Whether a local NTFS volume is mounted at `drive_letter` (non-Windows stub).
#[cfg(not(windows))]
pub const fn has_ntfs_volume(_drive_letter: char) -> bool {
    false
}

/// Read the serial number and the label of the NTFS volume mounted at `drive_letter`.
///
/// # Errors
/// Returns an error if the Windows volume information API call fails.
#[cfg(windows)]
pub fn read_volume_info(drive_letter: char) -> Result<IndexedVolume> {
    let root_path: Vec<u16> = format!("{drive_letter}:\\")
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();

    let mut volume_name_buffer = [0u16; 256];
    let mut serial_number: u32 = 0;

    let success = unsafe {
        GetVolumeInformationW(
            PCWSTR(root_path.as_ptr()),
            Some(&mut volume_name_buffer),
            Some(&raw mut serial_number),
            None,
            None,
            None,
        )
        .is_ok()
    };

    if !success {
        bail!("Failed to get volume information for {drive_letter}:\\");
    }

    let label = String::from_utf16_lossy(&volume_name_buffer)
        .trim_end_matches('\0')
        .to_string();

    Ok(IndexedVolume {
        id: None,
        serial_number: format!("{serial_number:08X}"),
        label: if label.is_empty() { None } else { Some(label) },
        mount_point: format!("{drive_letter}:"),
        volume_type: VolumeType::Ntfs,
        is_online: true,
        last_scan_time: Some(SystemTime::now()),
        last_usn: None,
    })
}

/// Read the volume mounted at `drive_letter` (non-Windows stub).
///
/// # Errors
/// Always returns an error on non-Windows platforms.
#[cfg(not(windows))]
pub fn read_volume_info(_drive_letter: char) -> Result<IndexedVolume> {
    bail!("MFT scanning is only supported on Windows");
}

/// Return whether a volume whose file system reports `file_system_name` is a local NTFS volume,
/// whose MFT and USN journal the daemon can read.
///
/// A Samba share reports "NTFS" by default whatever file system it serves,
/// so a remote drive never counts as NTFS.
#[cfg_attr(not(windows), allow(dead_code))]
const fn is_local_ntfs(file_system_name: &str, is_remote: bool) -> bool {
    !is_remote && file_system_name.eq_ignore_ascii_case("NTFS")
}

/// Return whether the parent chain from the directory `start` ends at a reference that was not enumerated.
///
/// Enumeration never returns the NTFS metadata directories such as `$Extend` and `$Extend\$Deleted`,
/// so their entries have such a chain and must not be indexed as if they were at the drive root.
/// A chain that reaches the root, loops, or runs deeper than the depth limit does not end at a missing parent.
/// Results are memoized for every directory on the walk.
#[cfg_attr(not(windows), allow(dead_code))]
fn ends_at_missing_parent(ref_map: &HashMap<u64, &MftEntry>, start: u64, memo: &mut HashMap<u64, bool>) -> bool {
    let mut walked = Vec::new();
    let mut current = start;
    let result = loop {
        if current == ROOT_REFERENCE {
            break false;
        }
        if let Some(&known) = memo.get(&current) {
            break known;
        }
        let Some(entry) = ref_map.get(&current) else {
            break true;
        };
        if walked.len() > MAX_PATH_DEPTH || walked.contains(&current) {
            break false;
        }
        walked.push(current);
        current = entry.parent_reference;
    };
    for reference in walked {
        memo.insert(reference, result);
    }
    result
}

/// Join the drive prefix, an ancestor path without the drive, and an entry name with backslashes.
#[cfg_attr(not(windows), allow(dead_code))]
fn join_drive_path(drive_letter: char, ancestor_path: &str, name: &str) -> String {
    let mut full_path = String::with_capacity(drive_letter.len_utf8() + 3 + ancestor_path.len() + name.len());
    full_path.push(drive_letter);
    full_path.push_str(":\\");
    if !ancestor_path.is_empty() {
        full_path.push_str(ancestor_path);
        full_path.push('\\');
    }
    full_path.push_str(name);
    full_path
}

/// Normalize MFT path filters to lowercase backslash prefixes without trailing separators.
#[cfg_attr(not(windows), allow(dead_code))]
fn normalize_path_filters(path_filters: &[String]) -> Vec<String> {
    path_filters
        .iter()
        .map(|filter| filter.replace('/', "\\").trim_end_matches('\\').to_lowercase())
        .filter(|filter| !filter.is_empty())
        .collect()
}

/// Return whether `lowercase_path` matches a normalized MFT path filter on a component boundary.
#[cfg_attr(not(windows), allow(dead_code))]
fn matches_normalized_filter(lowercase_path: &str, normalized_filter: &str) -> bool {
    lowercase_path == normalized_filter
        || lowercase_path
            .strip_prefix(normalized_filter)
            .is_some_and(|remainder| remainder.starts_with('\\'))
}

/// Convert a Windows file time, which counts 100 nanosecond steps, or return `None` when the file system sets none.
#[cfg(windows)]
fn system_time(file_time: FILETIME) -> Option<SystemTime> {
    let steps = (u64::from(file_time.dwHighDateTime) << 32) | u64::from(file_time.dwLowDateTime);
    if steps == 0 {
        return None;
    }
    let since_start = Duration::from_micros(steps / 10) + Duration::from_nanos(steps % 10 * 100);
    SystemTime::UNIX_EPOCH
        .checked_sub(FILE_TIME_TO_UNIX_EPOCH)?
        .checked_add(since_start)
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── Test helpers ────────────────────────────────────────────────────

    /// Align a size up to the nearest 8-byte boundary (matching real Windows output).
    const fn align8(size: usize) -> usize {
        (size + 7) & !7
    }

    /// Create a test-only `MftScanner` without opening a real volume handle.
    pub(super) fn make_test_scanner(drive_letter: char) -> MftScanner {
        MftScanner {
            drive_letter,
            #[cfg(windows)]
            volume_handle: HANDLE::default(),
            #[cfg(not(windows))]
            _placeholder: (),
        }
    }

    /// Build a fake `USN_RECORD_V2` byte buffer for MFT enumeration.
    fn build_mft_v2_record(file_ref: u64, parent_ref: u64, attributes: u32, name: &str) -> Vec<u8> {
        let name_utf16: Vec<u16> = name.encode_utf16().collect();
        let name_bytes_len = name_utf16.len() * 2;
        let file_name_offset: u16 = 60;
        let record_length = file_name_offset as usize + name_bytes_len;

        let mut data = vec![0u8; record_length];

        // RecordLength (0..4)
        data[0..4].copy_from_slice(&(record_length as u32).to_le_bytes());
        // MajorVersion = 2 (4..6)
        data[4..6].copy_from_slice(&2u16.to_le_bytes());
        // MinorVersion = 0 (6..8)
        data[6..8].copy_from_slice(&0u16.to_le_bytes());
        // FileReferenceNumber (8..16)
        data[8..16].copy_from_slice(&file_ref.to_le_bytes());
        // ParentFileReferenceNumber (16..24)
        data[16..24].copy_from_slice(&parent_ref.to_le_bytes());
        // Usn (24..32): left as zero for MFT
        // TimeStamp (32..40): zero
        // Reason (40..44): zero
        // SourceInfo (44..48): zero
        // SecurityId (48..52): zero
        // FileAttributes (52..56)
        data[52..56].copy_from_slice(&attributes.to_le_bytes());
        // FileNameLength (56..58)
        data[56..58].copy_from_slice(&(name_bytes_len as u16).to_le_bytes());
        // FileNameOffset (58..60)
        data[58..60].copy_from_slice(&file_name_offset.to_le_bytes());
        // FileName UTF-16LE (60..)
        for (index, code_unit) in name_utf16.iter().enumerate() {
            let offset = file_name_offset as usize + index * 2;
            data[offset..offset + 2].copy_from_slice(&code_unit.to_le_bytes());
        }

        data
    }

    /// Build a fake `USN_RECORD_V3` byte buffer for MFT enumeration.
    fn build_mft_v3_record(file_ref: u64, parent_ref: u64, attributes: u32, name: &str) -> Vec<u8> {
        let name_utf16: Vec<u16> = name.encode_utf16().collect();
        let name_bytes_len = name_utf16.len() * 2;
        let file_name_offset: u16 = 76;
        let record_length = file_name_offset as usize + name_bytes_len;

        let mut data = vec![0u8; record_length];

        // RecordLength (0..4)
        data[0..4].copy_from_slice(&(record_length as u32).to_le_bytes());
        // MajorVersion = 3 (4..6)
        data[4..6].copy_from_slice(&3u16.to_le_bytes());
        // MinorVersion = 0 (6..8)
        data[6..8].copy_from_slice(&0u16.to_le_bytes());
        // FileReferenceNumber lower 64 bits (8..16)
        data[8..16].copy_from_slice(&file_ref.to_le_bytes());
        // FileReferenceNumber upper 64 bits (16..24): zero
        // ParentFileReferenceNumber lower 64 bits (24..32)
        data[24..32].copy_from_slice(&parent_ref.to_le_bytes());
        // ParentFileReferenceNumber upper 64 bits (32..40): zero
        // Usn (40..48): zero
        // TimeStamp (48..56): zero
        // Reason (56..60): zero
        // SourceInfo (60..64): zero
        // SecurityId (64..68): zero
        // FileAttributes (68..72)
        data[68..72].copy_from_slice(&attributes.to_le_bytes());
        // FileNameLength (72..74)
        data[72..74].copy_from_slice(&(name_bytes_len as u16).to_le_bytes());
        // FileNameOffset (74..76)
        data[74..76].copy_from_slice(&file_name_offset.to_le_bytes());
        // FileName UTF-16LE (76..)
        for (index, code_unit) in name_utf16.iter().enumerate() {
            let offset = file_name_offset as usize + index * 2;
            data[offset..offset + 2].copy_from_slice(&code_unit.to_le_bytes());
        }

        data
    }

    /// Build a `USN_RECORD_V2` with 8-byte aligned `RecordLength` (as Windows produces).
    fn build_aligned_v2_record(file_ref: u64, parent_ref: u64, attributes: u32, name: &str) -> Vec<u8> {
        let name_utf16: Vec<u16> = name.encode_utf16().collect();
        let name_bytes_len = name_utf16.len() * 2;
        let file_name_offset: u16 = 60;
        let raw_length = file_name_offset as usize + name_bytes_len;
        let record_length = align8(raw_length);

        let mut data = vec![0u8; record_length];

        data[0..4].copy_from_slice(&(record_length as u32).to_le_bytes());
        data[4..6].copy_from_slice(&2u16.to_le_bytes());
        data[8..16].copy_from_slice(&file_ref.to_le_bytes());
        data[16..24].copy_from_slice(&parent_ref.to_le_bytes());
        data[52..56].copy_from_slice(&attributes.to_le_bytes());
        data[56..58].copy_from_slice(&(name_bytes_len as u16).to_le_bytes());
        data[58..60].copy_from_slice(&file_name_offset.to_le_bytes());
        for (index, code_unit) in name_utf16.iter().enumerate() {
            let offset = file_name_offset as usize + index * 2;
            data[offset..offset + 2].copy_from_slice(&code_unit.to_le_bytes());
        }

        data
    }

    /// Build a `USN_RECORD_V3` with 8-byte aligned `RecordLength` (as Windows produces).
    fn build_aligned_v3_record(file_ref: u64, parent_ref: u64, attributes: u32, name: &str) -> Vec<u8> {
        let name_utf16: Vec<u16> = name.encode_utf16().collect();
        let name_bytes_len = name_utf16.len() * 2;
        let file_name_offset: u16 = 76;
        let raw_length = file_name_offset as usize + name_bytes_len;
        let record_length = align8(raw_length);

        let mut data = vec![0u8; record_length];

        data[0..4].copy_from_slice(&(record_length as u32).to_le_bytes());
        data[4..6].copy_from_slice(&3u16.to_le_bytes());
        data[8..16].copy_from_slice(&file_ref.to_le_bytes());
        data[24..32].copy_from_slice(&parent_ref.to_le_bytes());
        data[68..72].copy_from_slice(&attributes.to_le_bytes());
        data[72..74].copy_from_slice(&(name_bytes_len as u16).to_le_bytes());
        data[74..76].copy_from_slice(&file_name_offset.to_le_bytes());
        for (index, code_unit) in name_utf16.iter().enumerate() {
            let offset = file_name_offset as usize + index * 2;
            data[offset..offset + 2].copy_from_slice(&code_unit.to_le_bytes());
        }

        data
    }

    /// Assemble a complete MFT enumeration output buffer.
    ///
    /// Matches the `FSCTL_ENUM_USN_DATA` output layout:
    /// `[0..8]` next file reference (u64 LE) followed by packed records.
    fn build_mft_enum_buffer(next_ref: u64, records: &[Vec<u8>]) -> Vec<u8> {
        let total: usize = 8 + records.iter().map(Vec::len).sum::<usize>();
        let mut buffer = Vec::with_capacity(total);
        buffer.extend_from_slice(&next_ref.to_le_bytes());
        for record in records {
            buffer.extend_from_slice(record);
        }
        buffer
    }

    /// Create a test `MftEntry` with common defaults.
    pub(super) fn make_entry(file_ref: u64, parent_ref: u64, name: &str, is_directory: bool) -> MftEntry {
        MftEntry {
            file_reference: file_ref,
            parent_reference: parent_ref,
            name: String::from(name),
            attributes: if is_directory { FILE_ATTRIBUTE_DIRECTORY } else { 0x20 },
            size: 0,
            is_directory,
        }
    }

    // ── Live system tests (require Windows / admin) ─────────────────────

    #[test]
    #[cfg(windows)]
    fn test_detect_ntfs_volumes() {
        let volumes = detect_ntfs_volumes();
        // Most Windows systems have at least C: as NTFS
        assert!(!volumes.is_empty(), "Should detect at least one NTFS volume");
        assert!(volumes.contains(&'C'), "C: drive should be NTFS");
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires elevated access to an NTFS volume"]
    fn test_live_enumeration_ends_at_the_last_entry_without_an_error() {
        let drive = std::env::temp_dir()
            .to_string_lossy()
            .chars()
            .next()
            .expect("drive letter");
        let scanner = MftScanner::new(drive).expect("open elevated NTFS volume");
        let entries = scanner.enumerate_mft_entries().expect("enumerate the MFT");
        assert!(entries.len() > 1000, "a system drive holds thousands of entries");
    }

    #[test]
    #[cfg(windows)]
    fn test_detect_ntfs_volumes_excludes_network_drives() {
        let volumes = detect_ntfs_volumes();
        for letter in 'A'..='Z' {
            if cli_tools_common::is_network_path(std::path::Path::new(&format!("{letter}:\\"))) {
                assert!(
                    !volumes.contains(&letter),
                    "{letter}: is a network drive, even when its server reports NTFS"
                );
            }
        }
    }

    #[test]
    fn test_only_local_ntfs_volumes_have_a_readable_mft() {
        assert!(is_local_ntfs("NTFS", false));
        assert!(!is_local_ntfs("NTFS", true));
        assert!(!is_local_ntfs("ReFS", false));
        assert!(!is_local_ntfs("exFAT", false));
        assert!(!is_local_ntfs("", false));
    }

    #[test]
    #[cfg(not(windows))]
    fn test_detect_ntfs_volumes_non_windows() {
        let volumes = detect_ntfs_volumes();
        assert_eq!(volumes, [] as [char; 0]);
    }

    // ── V2 record parsing ───────────────────────────────────────────────

    #[test]
    fn test_parse_mft_v2_file() {
        let data = build_mft_v2_record(42, 5, 0x20, "report.docx");
        let entry = MftScanner::parse_usn_record(&data).expect("should parse V2 file record");

        assert_eq!(entry.name, "report.docx");
        assert_eq!(entry.file_reference, 42);
        assert_eq!(entry.parent_reference, 5);
        assert!(!entry.is_directory);
        assert_eq!(entry.size, 0);
    }

    #[test]
    fn test_parse_mft_v2_directory() {
        let data = build_mft_v2_record(99, 5, FILE_ATTRIBUTE_DIRECTORY, "Documents");
        let entry = MftScanner::parse_usn_record(&data).expect("should parse V2 directory record");

        assert_eq!(entry.name, "Documents");
        assert!(entry.is_directory);
        assert_eq!(entry.file_reference, 99);
    }

    #[test]
    fn test_parse_mft_v2_unicode_name() {
        let data = build_mft_v2_record(50, 10, 0x20, "日本語ファイル.txt");
        let entry = MftScanner::parse_usn_record(&data).expect("should parse V2 unicode name");

        assert_eq!(entry.name, "日本語ファイル.txt");
    }

    #[test]
    fn test_parse_mft_v2_long_name() {
        let long_name = "a".repeat(255);
        let data = build_mft_v2_record(60, 5, 0x20, &long_name);
        let entry = MftScanner::parse_usn_record(&data).expect("should parse V2 long name");

        assert_eq!(entry.name, long_name);
    }

    #[test]
    fn test_parse_mft_v2_empty_name() {
        let data = build_mft_v2_record(70, 5, 0x20, "");
        let entry = MftScanner::parse_usn_record(&data).expect("should parse V2 empty name");

        assert_eq!(entry.name, "");
    }

    #[test]
    fn test_parse_mft_v2_reference_mask() {
        // File references are masked to 48 bits (lower 6 bytes).
        let full_ref: u64 = 0xABCD_0000_1234_5678;
        let expected_ref: u64 = 0x0000_0000_1234_5678;

        let data = build_mft_v2_record(full_ref, full_ref, 0x20, "masked.txt");
        let entry = MftScanner::parse_usn_record(&data).expect("should parse V2 with masked refs");

        assert_eq!(entry.file_reference, expected_ref);
        assert_eq!(entry.parent_reference, expected_ref);
    }

    #[test]
    fn test_parse_mft_v2_truncated_name() {
        let mut data = build_mft_v2_record(42, 5, 0x20, "hello.txt");
        // Truncate so the filename extends beyond the buffer
        data.truncate(64);

        let result = MftScanner::parse_usn_record(&data);
        assert!(result.is_none(), "should return None for truncated name data");
    }

    #[test]
    fn test_parse_mft_v2_directory_combined_attributes() {
        // Directory attribute combined with other attributes (e.g., hidden)
        let attrs = FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_HIDDEN;
        let data = build_mft_v2_record(80, 5, attrs, "HiddenDir");
        let entry = MftScanner::parse_usn_record(&data).expect("should parse combined attrs");

        assert!(entry.is_directory);
        assert_eq!(entry.attributes, attrs);
    }

    // ── V3 record parsing ───────────────────────────────────────────────

    #[test]
    fn test_parse_mft_v3_file() {
        let data = build_mft_v3_record(42, 5, 0x20, "image.png");
        let entry = MftScanner::parse_usn_record(&data).expect("should parse V3 file record");

        assert_eq!(entry.name, "image.png");
        assert_eq!(entry.file_reference, 42);
        assert_eq!(entry.parent_reference, 5);
        assert!(!entry.is_directory);
    }

    #[test]
    fn test_parse_mft_v3_directory() {
        let data = build_mft_v3_record(88, 5, FILE_ATTRIBUTE_DIRECTORY, "Projects");
        let entry = MftScanner::parse_usn_record(&data).expect("should parse V3 directory");

        assert_eq!(entry.name, "Projects");
        assert!(entry.is_directory);
    }

    #[test]
    fn test_parse_mft_v3_unicode_name() {
        let data = build_mft_v3_record(55, 10, 0x20, "données_résumé.pdf");
        let entry = MftScanner::parse_usn_record(&data).expect("should parse V3 unicode name");

        assert_eq!(entry.name, "données_résumé.pdf");
    }

    #[test]
    fn test_parse_mft_v3_reference_mask() {
        let full_ref: u64 = 0xFF00_0000_DEAD_BEEF;
        let expected_ref: u64 = 0x0000_0000_DEAD_BEEF;

        let data = build_mft_v3_record(full_ref, full_ref, 0x20, "v3mask.bin");
        let entry = MftScanner::parse_usn_record(&data).expect("should parse V3 with masked refs");

        assert_eq!(entry.file_reference, expected_ref);
        assert_eq!(entry.parent_reference, expected_ref);
    }

    #[test]
    fn test_parse_mft_v3_truncated_name() {
        let mut data = build_mft_v3_record(42, 5, 0x20, "hello.txt");
        data.truncate(80);

        let result = MftScanner::parse_usn_record(&data);
        assert!(result.is_none(), "should return None for truncated V3 name data");
    }

    // ── Version dispatch & edge cases ───────────────────────────────────

    #[test]
    fn test_parse_mft_record_dispatches_v2() {
        let data = build_mft_v2_record(1, 2, 0x20, "v2file.txt");
        let entry = MftScanner::parse_usn_record(&data).expect("should dispatch to V2 parser");
        assert_eq!(entry.name, "v2file.txt");
    }

    #[test]
    fn test_parse_mft_record_dispatches_v3() {
        let data = build_mft_v3_record(1, 2, 0x20, "v3file.txt");
        let entry = MftScanner::parse_usn_record(&data).expect("should dispatch to V3 parser");
        assert_eq!(entry.name, "v3file.txt");
    }

    #[test]
    fn test_parse_mft_record_unknown_version() {
        let mut data = build_mft_v2_record(1, 2, 0x20, "unknown.txt");
        // Set major version to 99
        data[4..6].copy_from_slice(&99u16.to_le_bytes());

        let result = MftScanner::parse_usn_record(&data);
        assert!(result.is_none(), "should return None for unknown version");
    }

    #[test]
    fn test_parse_mft_record_too_short() {
        let data = vec![0u8; 30];
        let result = MftScanner::parse_usn_record(&data);
        assert!(result.is_none(), "should return None for data shorter than 60 bytes");
    }

    #[test]
    fn test_parse_mft_record_exactly_minimum_v2() {
        let data = build_mft_v2_record(1, 2, 0, "");
        assert_eq!(data.len(), 60);

        let entry = MftScanner::parse_usn_record(&data).expect("should parse minimal V2 record");
        assert_eq!(entry.name, "");
    }

    #[test]
    fn test_parse_mft_v3_too_short_for_v3() {
        // 60 bytes is enough for V2 but V3 needs 76 minimum
        let mut data = vec![0u8; 60];
        data[4..6].copy_from_slice(&3u16.to_le_bytes());

        let result = MftScanner::parse_usn_record(&data);
        assert!(result.is_none(), "should return None for V3 data shorter than 76 bytes");
    }

    #[test]
    fn test_parse_mft_v2_size_always_zero() {
        // MFT entries parsed from USN records always have size 0.
        // Actual size is resolved later via `read_file_metadata`.
        let data = build_mft_v2_record(42, 5, 0x20, "file.txt");
        let entry = MftScanner::parse_usn_record(&data).expect("should parse");
        assert_eq!(entry.size, 0);
    }

    // ── Path resolution (build_full_path) ───────────────────────────────

    #[test]
    fn test_build_full_path_root_file() {
        let scanner = make_test_scanner('C');
        let entry = make_entry(100, 5, "boot.ini", false);

        let mut ref_map: HashMap<u64, &MftEntry> = HashMap::new();
        ref_map.insert(100, &entry);

        let path = scanner.build_full_path(&entry, &ref_map, 5);
        assert_eq!(path, "C:\\boot.ini");
    }

    #[test]
    fn test_build_full_path_one_level() {
        let scanner = make_test_scanner('D');
        let dir = make_entry(30, 5, "Users", true);
        let file = make_entry(100, 30, "readme.txt", false);

        let mut ref_map: HashMap<u64, &MftEntry> = HashMap::new();
        ref_map.insert(30, &dir);
        ref_map.insert(100, &file);

        let path = scanner.build_full_path(&file, &ref_map, 5);
        assert_eq!(path, "D:\\Users\\readme.txt");
    }

    #[test]
    fn test_build_full_path_nested() {
        let scanner = make_test_scanner('C');
        let users = make_entry(30, 5, "Users", true);
        let john = make_entry(40, 30, "John", true);
        let docs = make_entry(50, 40, "Documents", true);
        let file = make_entry(100, 50, "report.pdf", false);

        let mut ref_map: HashMap<u64, &MftEntry> = HashMap::new();
        ref_map.insert(30, &users);
        ref_map.insert(40, &john);
        ref_map.insert(50, &docs);
        ref_map.insert(100, &file);

        let path = scanner.build_full_path(&file, &ref_map, 5);
        assert_eq!(path, "C:\\Users\\John\\Documents\\report.pdf");
    }

    #[test]
    fn test_build_full_path_deeply_nested() {
        let scanner = make_test_scanner('E');

        let mut entries: Vec<MftEntry> = Vec::new();
        // Build a chain: root(5) -> dir_1(10) -> dir_2(11) -> ... -> dir_10(19) -> file(100)
        for index in 0..10 {
            let file_ref = 10 + index as u64;
            let parent_ref = if index == 0 { 5 } else { 10 + (index - 1) as u64 };
            entries.push(make_entry(file_ref, parent_ref, &format!("level_{index}"), true));
        }
        let file = make_entry(100, 19, "deep_file.txt", false);
        entries.push(file);

        let mut ref_map: HashMap<u64, &MftEntry> = HashMap::new();
        for entry in &entries {
            ref_map.insert(entry.file_reference, entry);
        }

        let target = ref_map.get(&100).expect("file should exist");
        let path = scanner.build_full_path(target, &ref_map, 5);

        assert!(path.starts_with("E:\\level_0\\"));
        assert!(path.ends_with("\\deep_file.txt"));
        // Should contain all 10 directory levels
        for index in 0..10 {
            assert!(
                path.contains(&format!("level_{index}")),
                "path should contain level_{index}: {path}"
            );
        }
    }

    #[test]
    fn test_build_full_path_orphaned_entry() {
        // Entry whose parent is not in the ref_map: stops walking
        let scanner = make_test_scanner('C');
        let file = make_entry(100, 999, "orphan.txt", false);

        let mut ref_map: HashMap<u64, &MftEntry> = HashMap::new();
        ref_map.insert(100, &file);

        let path = scanner.build_full_path(&file, &ref_map, 5);
        // Can't resolve parent 999, so just the drive + filename
        assert_eq!(path, "C:\\orphan.txt");
    }

    #[test]
    fn test_build_full_path_different_drive_letters() {
        for drive in ['A', 'C', 'D', 'Z'] {
            let scanner = make_test_scanner(drive);
            let entry = make_entry(100, 5, "file.txt", false);

            let mut ref_map: HashMap<u64, &MftEntry> = HashMap::new();
            ref_map.insert(100, &entry);

            let path = scanner.build_full_path(&entry, &ref_map, 5);
            assert!(
                path.starts_with(&format!("{drive}:\\")),
                "path should start with {drive}:\\ but got: {path}"
            );
        }
    }

    #[test]
    fn test_build_full_path_directory_entry() {
        let scanner = make_test_scanner('C');
        let parent = make_entry(30, 5, "Windows", true);
        let child = make_entry(40, 30, "System32", true);

        let mut ref_map: HashMap<u64, &MftEntry> = HashMap::new();
        ref_map.insert(30, &parent);
        ref_map.insert(40, &child);

        let path = scanner.build_full_path(&child, &ref_map, 5);
        assert_eq!(path, "C:\\Windows\\System32");
    }

    #[test]
    fn test_build_full_path_skips_empty_parent_names() {
        let scanner = make_test_scanner('C');
        // Parent with an empty name should be skipped in path construction
        let empty_parent = make_entry(30, 5, "", true);
        let file = make_entry(100, 30, "file.txt", false);

        let mut ref_map: HashMap<u64, &MftEntry> = HashMap::new();
        ref_map.insert(30, &empty_parent);
        ref_map.insert(100, &file);

        let path = scanner.build_full_path(&file, &ref_map, 5);
        assert_eq!(path, "C:\\file.txt");
    }

    // ── Recycle bin and system folder components ─────────────────────────────────────────────────────────────────

    #[test]
    fn test_system_component_recycle_bin() {
        let path = "C:\\$Recycle.Bin\\S-1-5-21\\file.txt";
        let matches_ignored = has_system_component(path);
        assert!(matches_ignored, "$Recycle.Bin paths should be ignored");
    }

    #[test]
    fn test_system_component_nas_recycle() {
        let path = "Z:\\#Recycle\\old_file.doc";
        let matches_ignored = has_system_component(path);
        assert!(matches_ignored, "#Recycle paths should be ignored");
    }

    #[test]
    fn test_system_component_normal_path() {
        let path = "C:\\Users\\John\\Documents\\report.pdf";
        let matches_ignored = has_system_component(path);
        assert!(!matches_ignored, "normal paths should not be ignored");
    }

    #[test]
    fn test_system_component_partial_match() {
        // The "$Recycle.Bin" folder matches as a whole component in any letter case
        let path = "D:\\$Recycle.Bin\\info.dat";
        let matches_ignored = has_system_component(path);
        assert!(matches_ignored);
    }

    // ── MftEntry struct ─────────────────────────────────────────────────

    #[test]
    fn test_mft_entry_clone_and_debug() {
        let entry = make_entry(42, 5, "test.txt", false);
        let cloned = entry.clone();
        assert_eq!(cloned.name, entry.name);
        assert_eq!(cloned.file_reference, entry.file_reference);
        assert_eq!(cloned.parent_reference, entry.parent_reference);
        assert_eq!(cloned.is_directory, entry.is_directory);

        // Verify Debug impl doesn't panic
        let debug_str = format!("{entry:?}");
        assert!(debug_str.contains("test.txt"));
    }

    #[test]
    fn test_mft_entry_file_attributes_preserved() {
        let data = build_mft_v2_record(42, 5, 0x2022, "attrs.txt");
        let entry = MftScanner::parse_usn_record(&data).expect("should parse");
        assert_eq!(entry.attributes, 0x2022);
    }

    // ── Round-trip: build record → parse → build path ───────────────────

    #[test]
    fn test_roundtrip_v2_parse_and_path() {
        let scanner = make_test_scanner('C');

        // Parse parent directory from V2 record
        let dir_data = build_mft_v2_record(30, 5, FILE_ATTRIBUTE_DIRECTORY, "Users");
        let dir_entry = MftScanner::parse_usn_record(&dir_data).expect("should parse dir");

        // Parse file from V2 record
        let file_data = build_mft_v2_record(100, 30, 0x20, "photo.jpg");
        let file_entry = MftScanner::parse_usn_record(&file_data).expect("should parse file");

        let mut ref_map: HashMap<u64, &MftEntry> = HashMap::new();
        ref_map.insert(dir_entry.file_reference, &dir_entry);
        ref_map.insert(file_entry.file_reference, &file_entry);

        let path = scanner.build_full_path(&file_entry, &ref_map, 5);
        assert_eq!(path, "C:\\Users\\photo.jpg");
    }

    #[test]
    fn test_roundtrip_v3_parse_and_path() {
        let scanner = make_test_scanner('D');

        let dir_data = build_mft_v3_record(25, 5, FILE_ATTRIBUTE_DIRECTORY, "Projects");
        let dir_entry = MftScanner::parse_usn_record(&dir_data).expect("should parse V3 dir");

        let subdir_data = build_mft_v3_record(26, 25, FILE_ATTRIBUTE_DIRECTORY, "rust");
        let subdir_entry = MftScanner::parse_usn_record(&subdir_data).expect("should parse V3 subdir");

        let file_data = build_mft_v3_record(200, 26, 0x20, "main.rs");
        let file_entry = MftScanner::parse_usn_record(&file_data).expect("should parse V3 file");

        let mut ref_map: HashMap<u64, &MftEntry> = HashMap::new();
        ref_map.insert(dir_entry.file_reference, &dir_entry);
        ref_map.insert(subdir_entry.file_reference, &subdir_entry);
        ref_map.insert(file_entry.file_reference, &file_entry);

        let path = scanner.build_full_path(&file_entry, &ref_map, 5);
        assert_eq!(path, "D:\\Projects\\rust\\main.rs");
    }

    #[test]
    fn test_roundtrip_mixed_v2_v3_records() {
        let scanner = make_test_scanner('C');

        // Parse a V2 directory and a V3 file. Both should work together
        let dir_data = build_mft_v2_record(30, 5, FILE_ATTRIBUTE_DIRECTORY, "MixedDir");
        let dir_entry = MftScanner::parse_usn_record(&dir_data).expect("should parse V2 dir");

        let file_data = build_mft_v3_record(200, 30, 0x20, "mixed_file.dat");
        let file_entry = MftScanner::parse_usn_record(&file_data).expect("should parse V3 file");

        let mut ref_map: HashMap<u64, &MftEntry> = HashMap::new();
        ref_map.insert(dir_entry.file_reference, &dir_entry);
        ref_map.insert(file_entry.file_reference, &file_entry);

        let path = scanner.build_full_path(&file_entry, &ref_map, 5);
        assert_eq!(path, "C:\\MixedDir\\mixed_file.dat");
    }

    // ── Realistic golden data ───────────────────────────────────────────
    //
    // Hand-crafted byte arrays that match the exact binary layout Windows produces via FSCTL_ENUM_USN_DATA,
    // verified against the Microsoft USN_RECORD_V2 / V3 documentation.
    // https://learn.microsoft.com/en-us/windows/win32/api/winioctl/ns-winioctl-usn_record_v2

    #[test]
    fn test_golden_mft_v2_file_entry() {
        // USN_RECORD_V2 for "report.pdf" as returned by FSCTL_ENUM_USN_DATA.
        //
        //   FileReferenceNumber  = 0x0002_0000_0000_1A2B (seq=2, ref=0x1A2B)
        //   ParentFileReference  = 0x0001_0000_0000_001F (seq=1, ref=31)
        //   FileAttributes       = ARCHIVE (0x20)
        //   FileName             = "report.pdf" (10 wchars = 20 bytes)
        //   RecordLength         = 80 (60 + 20 = 80, already 8-aligned)
        #[rustfmt::skip]
        let record: [u8; 80] = [
            // 0x00  RecordLength = 80
            0x50, 0x00, 0x00, 0x00,
            // 0x04  MajorVersion = 2, MinorVersion = 0
            0x02, 0x00, 0x00, 0x00,
            // 0x08  FileReferenceNumber
            0x2B, 0x1A, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00,
            // 0x10  ParentFileReferenceNumber
            0x1F, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00,
            // 0x18  Usn (not used for MFT enum, but present in record)
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            // 0x20  TimeStamp
            0x00, 0x50, 0x7C, 0xA6, 0x9A, 0x5E, 0xDA, 0x01,
            // 0x28  Reason (not meaningful for MFT enum)
            0x00, 0x00, 0x00, 0x00,
            // 0x2C  SourceInfo
            0x00, 0x00, 0x00, 0x00,
            // 0x30  SecurityId = 256
            0x00, 0x01, 0x00, 0x00,
            // 0x34  FileAttributes = ARCHIVE
            0x20, 0x00, 0x00, 0x00,
            // 0x38  FileNameLength = 20
            0x14, 0x00,
            // 0x3A  FileNameOffset = 60
            0x3C, 0x00,
            // 0x3C  FileName "report.pdf" UTF-16LE
            0x72, 0x00,  // r
            0x65, 0x00,  // e
            0x70, 0x00,  // p
            0x6F, 0x00,  // o
            0x72, 0x00,  // r
            0x74, 0x00,  // t
            0x2E, 0x00,  // .
            0x70, 0x00,  // p
            0x64, 0x00,  // d
            0x66, 0x00,  // f
        ];

        let entry = MftScanner::parse_usn_record(&record).expect("golden V2 MFT record should parse");

        assert_eq!(entry.name, "report.pdf");
        // Upper 16 bits (sequence number) must be masked off
        assert_eq!(entry.file_reference, 0x1A2B);
        assert_eq!(entry.parent_reference, 0x1F);
        assert!(!entry.is_directory);
        assert_eq!(entry.attributes, 0x20);
        assert_eq!(entry.size, 0, "MFT enum records always have size 0");
    }

    #[test]
    fn test_golden_mft_v2_directory_entry() {
        // "Windows" directory with DIRECTORY | NOT_CONTENT_INDEXED (0x8010).
        //
        //   FileReferenceNumber  = 0x0001_0000_0000_0028 (seq=1, ref=40)
        //   ParentFileReference  = 0x0001_0000_0000_0005 (seq=1, ref=5 = root)
        //   FileAttributes       = DIRECTORY | NOT_CONTENT_INDEXED (0x8010)
        //   FileName             = "Windows" (7 wchars = 14 bytes)
        //   RecordLength         = 80 (60 + 14 = 74, aligned to 80)
        #[rustfmt::skip]
        let record: [u8; 80] = [
            // RecordLength = 80
            0x50, 0x00, 0x00, 0x00,
            // MajorVersion = 2
            0x02, 0x00, 0x00, 0x00,
            // FileReferenceNumber (ref=40, seq=1)
            0x28, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00,
            // ParentFileReferenceNumber (ref=5, seq=1)
            0x05, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00,
            // Usn
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            // TimeStamp
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            // Reason
            0x00, 0x00, 0x00, 0x00,
            // SourceInfo
            0x00, 0x00, 0x00, 0x00,
            // SecurityId
            0x00, 0x00, 0x00, 0x00,
            // FileAttributes = DIRECTORY | NOT_CONTENT_INDEXED
            0x10, 0x80, 0x00, 0x00,
            // FileNameLength = 14
            0x0E, 0x00,
            // FileNameOffset = 60
            0x3C, 0x00,
            // FileName "Windows" UTF-16LE
            0x57, 0x00,  // W
            0x69, 0x00,  // i
            0x6E, 0x00,  // n
            0x64, 0x00,  // d
            0x6F, 0x00,  // o
            0x77, 0x00,  // w
            0x73, 0x00,  // s
            // Alignment padding (60 + 14 = 74, pad to 80)
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        ];

        let entry = MftScanner::parse_usn_record(&record).expect("golden V2 directory record should parse");

        assert_eq!(entry.name, "Windows");
        assert_eq!(entry.file_reference, 0x28);
        assert_eq!(entry.parent_reference, 5);
        assert!(entry.is_directory);
        assert_eq!(entry.attributes, 0x8010);
    }

    #[test]
    fn test_golden_mft_v3_file_entry() {
        // USN_RECORD_V3 for "ntuser.dat" with 128-bit references.
        //
        //   FileReferenceNumber  = 128-bit, lower 0x0005_0000_0000_3456
        //   ParentFileReference  = 128-bit, lower 0x0002_0000_0000_001A
        //   FileAttributes       = HIDDEN | SYSTEM | ARCHIVE (0x26)
        //   FileName             = "ntuser.dat" (10 wchars = 20 bytes)
        //   RecordLength         = 96 (76 + 20 = 96, already 8-aligned)
        #[rustfmt::skip]
        let record: [u8; 96] = [
            // 0x00  RecordLength = 96
            0x60, 0x00, 0x00, 0x00,
            // 0x04  MajorVersion = 3, MinorVersion = 0
            0x03, 0x00, 0x00, 0x00,
            // 0x08  FileReferenceNumber (128-bit LE)
            0x56, 0x34, 0x00, 0x00, 0x00, 0x00, 0x05, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            // 0x18  ParentFileReferenceNumber (128-bit LE)
            0x1A, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            // 0x28  Usn
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            // 0x30  TimeStamp
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            // 0x38  Reason
            0x00, 0x00, 0x00, 0x00,
            // 0x3C  SourceInfo
            0x00, 0x00, 0x00, 0x00,
            // 0x40  SecurityId
            0x00, 0x00, 0x00, 0x00,
            // 0x44  FileAttributes = HIDDEN | SYSTEM | ARCHIVE
            0x26, 0x00, 0x00, 0x00,
            // 0x48  FileNameLength = 20
            0x14, 0x00,
            // 0x4A  FileNameOffset = 76
            0x4C, 0x00,
            // 0x4C  FileName "ntuser.dat" UTF-16LE
            0x6E, 0x00,  // n
            0x74, 0x00,  // t
            0x75, 0x00,  // u
            0x73, 0x00,  // s
            0x65, 0x00,  // e
            0x72, 0x00,  // r
            0x2E, 0x00,  // .
            0x64, 0x00,  // d
            0x61, 0x00,  // a
            0x74, 0x00,  // t
        ];

        let entry = MftScanner::parse_usn_record(&record).expect("golden V3 MFT record should parse");

        assert_eq!(entry.name, "ntuser.dat");
        // Upper 16 bits (seq) masked off: 0x0005_0000_0000_3456 -> 0x0000_0000_0000_3456
        assert_eq!(entry.file_reference, 0x3456);
        assert_eq!(entry.parent_reference, 0x1A);
        assert!(!entry.is_directory);
        assert_eq!(entry.attributes, 0x26);
    }

    // ── Multi-record buffer parsing (parse_mft_buffer) ──────────────────

    #[test]
    fn test_parse_mft_buffer_empty() {
        let buffer = 9999u64.to_le_bytes().to_vec();
        let (entries, next_ref) = MftScanner::parse_mft_buffer(&buffer, buffer.len());

        assert!(entries.is_empty());
        assert_eq!(next_ref, 9999);
    }

    #[test]
    fn test_parse_mft_buffer_too_small() {
        let buffer = vec![0u8; 4]; // Less than 8 bytes
        let (entries, next_ref) = MftScanner::parse_mft_buffer(&buffer, buffer.len());

        assert!(entries.is_empty());
        assert_eq!(next_ref, 0);
    }

    #[test]
    fn test_parse_mft_buffer_single_entry() {
        let record = build_aligned_v2_record(100, 5, 0x20, "single.txt");
        let buffer = build_mft_enum_buffer(200, &[record]);

        let (entries, next_ref) = MftScanner::parse_mft_buffer(&buffer, buffer.len());

        assert_eq!(next_ref, 200);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "single.txt");
        assert_eq!(entries[0].file_reference, 100);
    }

    #[test]
    fn test_parse_mft_buffer_filters_system_entries() {
        // MFT entries 0-23 are reserved NTFS system files ($MFT, $MFTMirr, etc.)
        // and should be filtered out.
        let system_entry = build_aligned_v2_record(10, 5, 0x20, "$MFT");
        let user_entry = build_aligned_v2_record(100, 5, 0x20, "user_file.txt");
        let buffer = build_mft_enum_buffer(200, &[system_entry, user_entry]);

        let (entries, _) = MftScanner::parse_mft_buffer(&buffer, buffer.len());

        assert_eq!(entries.len(), 1, "system entry (ref < 24) should be filtered");
        assert_eq!(entries[0].name, "user_file.txt");
    }

    #[test]
    fn test_parse_mft_buffer_filters_empty_names() {
        let empty_name = build_aligned_v2_record(100, 5, 0x20, "");
        let valid_entry = build_aligned_v2_record(200, 5, 0x20, "valid.txt");
        let buffer = build_mft_enum_buffer(300, &[empty_name, valid_entry]);

        let (entries, _) = MftScanner::parse_mft_buffer(&buffer, buffer.len());

        assert_eq!(entries.len(), 1, "entry with empty name should be filtered");
        assert_eq!(entries[0].name, "valid.txt");
    }

    #[test]
    fn test_parse_mft_buffer_entry_at_boundary_ref_24() {
        // Reference 24 is the first non-system entry (boundary case)
        let boundary = build_aligned_v2_record(24, 5, 0x20, "boundary.txt");
        let below = build_aligned_v2_record(23, 5, 0x20, "system.txt");
        let buffer = build_mft_enum_buffer(100, &[below, boundary]);

        let (entries, _) = MftScanner::parse_mft_buffer(&buffer, buffer.len());

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "boundary.txt");
        assert_eq!(entries[0].file_reference, 24);
    }

    #[test]
    fn test_parse_mft_buffer_realistic_directory_tree() {
        // Simulate a realistic MFT enumeration buffer for a small tree:
        //   C:\
        //   ├── Users\          (ref=30, parent=5)
        //   │   └── John\       (ref=31, parent=30)
        //   │       └── Documents\  (ref=32, parent=31)
        //   │           ├── report.pdf   (ref=1000, parent=32)
        //   │           └── photo.jpg    (ref=1001, parent=32)
        //   └── Windows\        (ref=40, parent=5)
        //       └── System32\   (ref=41, parent=40)
        let records = vec![
            build_aligned_v2_record(30, 5, FILE_ATTRIBUTE_DIRECTORY, "Users"),
            build_aligned_v2_record(31, 30, FILE_ATTRIBUTE_DIRECTORY, "John"),
            build_aligned_v2_record(32, 31, FILE_ATTRIBUTE_DIRECTORY, "Documents"),
            build_aligned_v2_record(1000, 32, 0x20, "report.pdf"),
            build_aligned_v2_record(1001, 32, 0x20, "photo.jpg"),
            build_aligned_v2_record(40, 5, FILE_ATTRIBUTE_DIRECTORY, "Windows"),
            build_aligned_v2_record(41, 40, FILE_ATTRIBUTE_DIRECTORY, "System32"),
        ];
        let buffer = build_mft_enum_buffer(2000, &records);

        let (entries, next_ref) = MftScanner::parse_mft_buffer(&buffer, buffer.len());

        assert_eq!(next_ref, 2000);
        assert_eq!(entries.len(), 7);

        // Verify we can build correct paths from parsed entries
        let scanner = make_test_scanner('C');
        let mut ref_map: HashMap<u64, &MftEntry> = HashMap::new();
        for entry in &entries {
            ref_map.insert(entry.file_reference, entry);
        }

        let report = entries
            .iter()
            .find(|entry| entry.name == "report.pdf")
            .expect("report.pdf");
        let path = scanner.build_full_path(report, &ref_map, 5);
        assert_eq!(path, "C:\\Users\\John\\Documents\\report.pdf");

        let photo = entries
            .iter()
            .find(|entry| entry.name == "photo.jpg")
            .expect("photo.jpg");
        let path = scanner.build_full_path(photo, &ref_map, 5);
        assert_eq!(path, "C:\\Users\\John\\Documents\\photo.jpg");

        let system32 = entries.iter().find(|entry| entry.name == "System32").expect("System32");
        let path = scanner.build_full_path(system32, &ref_map, 5);
        assert_eq!(path, "C:\\Windows\\System32");
    }

    #[test]
    fn test_parse_mft_buffer_mixed_v2_v3() {
        let v2_record = build_aligned_v2_record(100, 5, FILE_ATTRIBUTE_DIRECTORY, "DirV2");
        let v3_record = build_aligned_v3_record(200, 100, 0x20, "file_v3.txt");
        let buffer = build_mft_enum_buffer(300, &[v2_record, v3_record]);

        let (entries, next_ref) = MftScanner::parse_mft_buffer(&buffer, buffer.len());

        assert_eq!(next_ref, 300);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, "DirV2");
        assert!(entries[0].is_directory);
        assert_eq!(entries[1].name, "file_v3.txt");
        assert!(!entries[1].is_directory);

        // Verify path resolution works across V2/V3 records
        let scanner = make_test_scanner('D');
        let mut ref_map: HashMap<u64, &MftEntry> = HashMap::new();
        for entry in &entries {
            ref_map.insert(entry.file_reference, entry);
        }
        let path = scanner.build_full_path(&entries[1], &ref_map, 5);
        assert_eq!(path, "D:\\DirV2\\file_v3.txt");
    }

    #[test]
    fn test_parse_mft_buffer_bytes_returned_less_than_buffer() {
        // Simulate bytes_returned being smaller than buffer.len(),
        // only the first record should be visible.
        let record1 = build_aligned_v2_record(100, 5, 0x20, "visible.txt");
        let record2 = build_aligned_v2_record(200, 5, 0x20, "invisible.txt");
        let buffer = build_mft_enum_buffer(300, &[record1.clone(), record2]);

        let bytes_returned = 8 + record1.len();
        let (entries, _) = MftScanner::parse_mft_buffer(&buffer, bytes_returned);

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "visible.txt");
    }

    #[test]
    fn test_parse_mft_buffer_truncated_last_record() {
        let record = build_aligned_v2_record(100, 5, 0x20, "complete.txt");
        let buffer = build_mft_enum_buffer(200, std::slice::from_ref(&record));

        // Lie about bytes_returned: cut the record short
        let truncated_len = 8 + record.len() - 4;
        let (entries, _) = MftScanner::parse_mft_buffer(&buffer, truncated_len);

        assert!(entries.is_empty(), "truncated record should be skipped");
    }

    #[test]
    fn test_parse_mft_buffer_zero_record_length_stops() {
        // RecordLength = 0 must stop the walker to prevent infinite loops
        let mut buffer = vec![0u8; 80];
        buffer[0..8].copy_from_slice(&42u64.to_le_bytes());
        // Record at offset 8 has RecordLength = 0 (all zeros)

        let (entries, next_ref) = MftScanner::parse_mft_buffer(&buffer, buffer.len());

        assert_eq!(next_ref, 42);
        assert!(entries.is_empty());
    }

    #[test]
    fn test_parse_mft_buffer_bytes_returned_greater_than_buffer() {
        // A bytes_returned larger than the buffer must be clamped instead of slicing past the end.
        let record = build_aligned_v2_record(100, 5, 0x20, "file.txt");
        let buffer = build_mft_enum_buffer(200, std::slice::from_ref(&record));

        let (entries, next_ref) = MftScanner::parse_mft_buffer(&buffer, buffer.len() + 100);

        assert_eq!(next_ref, 200);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "file.txt");
    }

    #[test]
    fn test_parse_mft_buffer_bytes_returned_smaller_than_header() {
        let record = build_aligned_v2_record(100, 5, 0x20, "file.txt");
        let buffer = build_mft_enum_buffer(200, std::slice::from_ref(&record));

        let (entries, next_ref) = MftScanner::parse_mft_buffer(&buffer, 7);

        assert_eq!(next_ref, 0);
        assert!(entries.is_empty());
    }

    // ── End-to-end: golden buffer → parse → resolve paths ───────────────

    #[test]
    fn test_golden_buffer_to_resolved_paths() {
        // Build a complete FSCTL_ENUM_USN_DATA output buffer using golden hand-verified V2 records,
        // parse it, then resolve paths.
        //
        // Simulated tree on E:\
        //   E:\
        //   ├── Projects\        (ref=50, parent=5)
        //   │   ├── rust\        (ref=60, parent=50)
        //   │   │   └── main.rs  (ref=500, parent=60)
        //   │   └── go\          (ref=61, parent=50)
        //   │       └── main.go  (ref=501, parent=61)
        //   └── README.md        (ref=100, parent=5)

        // Hand-build aligned records using realistic reference numbers with sequence numbers in the upper 16 bits.
        let records = vec![
            build_aligned_v2_record(
                0x0001_0000_0000_0032,
                0x0001_0000_0000_0005,
                FILE_ATTRIBUTE_DIRECTORY,
                "Projects",
            ),
            build_aligned_v2_record(
                0x0001_0000_0000_003C,
                0x0001_0000_0000_0032,
                FILE_ATTRIBUTE_DIRECTORY,
                "rust",
            ),
            build_aligned_v2_record(
                0x0001_0000_0000_003D,
                0x0001_0000_0000_0032,
                FILE_ATTRIBUTE_DIRECTORY,
                "go",
            ),
            build_aligned_v2_record(0x0002_0000_0000_01F4, 0x0001_0000_0000_003C, 0x20, "main.rs"),
            build_aligned_v2_record(0x0003_0000_0000_01F5, 0x0001_0000_0000_003D, 0x20, "main.go"),
            build_aligned_v2_record(0x0001_0000_0000_0064, 0x0001_0000_0000_0005, 0x20, "README.md"),
        ];

        let buffer = build_mft_enum_buffer(0x0000_0000_0000_1000, &records);
        let (entries, next_ref) = MftScanner::parse_mft_buffer(&buffer, buffer.len());

        assert_eq!(next_ref, 0x1000);
        assert_eq!(entries.len(), 6);

        // Resolve full paths
        let scanner = make_test_scanner('E');
        let mut ref_map: HashMap<u64, &MftEntry> = HashMap::new();
        for entry in &entries {
            ref_map.insert(entry.file_reference, entry);
        }

        // Verify sequence numbers were masked off correctly
        let projects = entries.iter().find(|entry| entry.name == "Projects").expect("Projects");
        assert_eq!(projects.file_reference, 0x32);
        assert_eq!(projects.parent_reference, 5);

        let main_rs = entries.iter().find(|entry| entry.name == "main.rs").expect("main.rs");
        assert_eq!(main_rs.file_reference, 0x01F4);
        assert_eq!(main_rs.parent_reference, 0x3C);

        // Build and verify full paths
        let path = scanner.build_full_path(main_rs, &ref_map, 5);
        assert_eq!(path, "E:\\Projects\\rust\\main.rs");

        let main_go = entries.iter().find(|entry| entry.name == "main.go").expect("main.go");
        let path = scanner.build_full_path(main_go, &ref_map, 5);
        assert_eq!(path, "E:\\Projects\\go\\main.go");

        let readme = entries
            .iter()
            .find(|entry| entry.name == "README.md")
            .expect("README.md");
        let path = scanner.build_full_path(readme, &ref_map, 5);
        assert_eq!(path, "E:\\README.md");
    }

    #[test]
    fn test_golden_buffer_ignored_paths_filtered() {
        // After parsing, entries under $Recycle.Bin should be excluded by the system component filter
        // (applied in scan_filtered).
        let scanner = make_test_scanner('C');

        let records = vec![
            build_aligned_v2_record(30, 5, FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_HIDDEN, "$Recycle.Bin"),
            build_aligned_v2_record(100, 30, 0x20, "deleted_file.txt"),
            build_aligned_v2_record(200, 5, 0x20, "important.doc"),
        ];
        let buffer = build_mft_enum_buffer(300, &records);

        let (entries, _) = MftScanner::parse_mft_buffer(&buffer, buffer.len());
        assert_eq!(entries.len(), 3, "parse_mft_buffer returns all entries unfiltered");

        // Build paths and apply the same filter scan_filtered uses
        let mut ref_map: HashMap<u64, &MftEntry> = HashMap::new();
        for entry in &entries {
            ref_map.insert(entry.file_reference, entry);
        }

        let paths: Vec<String> = entries
            .iter()
            .map(|entry| scanner.build_full_path(entry, &ref_map, 5))
            .collect();

        let filtered: Vec<&String> = paths.iter().filter(|path| !has_system_component(path)).collect();

        // $Recycle.Bin and its child should be excluded
        assert_eq!(filtered.len(), 1);
        assert!(filtered[0].ends_with("important.doc"));
    }
}

#[cfg(test)]
mod test_resolve_entries {
    use std::sync::Mutex;

    use filefind_common::IndexScope;

    use super::tests::{make_entry, make_test_scanner};
    use super::*;

    /// Resolve entries with a fake size lookup that records every path it was asked about.
    fn resolve_recording_sizes(
        drive_letter: char,
        entries: &[MftEntry],
        filters: &[&str],
    ) -> (Vec<FileEntry>, Vec<String>) {
        let scanner = make_test_scanner(drive_letter);
        let lowercase_filters: Vec<String> = filters.iter().map(|filter| filter.to_lowercase()).collect();
        let size_requests = Mutex::new(Vec::new());
        let resolved = scanner
            .resolve_entries(
                entries,
                &lowercase_filters,
                |_| true,
                |path| {
                    size_requests.lock().unwrap().push(path.to_string());
                    FileMetadata {
                        size: 7,
                        ..FileMetadata::default()
                    }
                },
            )
            .unwrap();
        (resolved, size_requests.into_inner().unwrap())
    }

    fn paths(entries: &[FileEntry]) -> Vec<&str> {
        entries.iter().map(|entry| entry.full_path.as_str()).collect()
    }

    #[test]
    fn resolves_nested_paths_in_input_order() {
        let entries = vec![
            make_entry(30, 5, "Users", true),
            make_entry(40, 30, "John", true),
            make_entry(100, 40, "notes.txt", false),
        ];
        let (resolved, sizes) = resolve_recording_sizes('C', &entries, &[]);
        assert_eq!(
            paths(&resolved),
            vec!["C:\\Users", "C:\\Users\\John", "C:\\Users\\John\\notes.txt"]
        );
        assert_eq!(sizes, vec!["C:\\Users\\John\\notes.txt"]);
        assert_eq!(resolved[2].size, 7);
        assert_eq!(resolved[0].size, 0);
        assert_eq!(resolved[2].mft_reference, Some(100));
        assert_eq!(resolved[2].name, "notes.txt");
    }

    #[test]
    fn entries_below_a_missing_parent_are_dropped_without_reading_sizes() {
        let entries = vec![
            make_entry(100, 999, "metadata", true),
            make_entry(101, 100, "log.blf", false),
            make_entry(102, 998, "orphan.txt", false),
            make_entry(103, 5, "movie.mkv", false),
        ];
        let (resolved, size_requests) = resolve_recording_sizes('D', &entries, &[]);
        assert_eq!(paths(&resolved), vec!["D:\\movie.mkv"]);
        assert_eq!(size_requests, vec!["D:\\movie.mkv"]);
    }

    #[test]
    fn filter_differing_only_in_case_matches() {
        let entries = vec![
            make_entry(30, 5, "Users", true),
            make_entry(100, 30, "a.txt", false),
            make_entry(200, 5, "Other", true),
            make_entry(300, 200, "b.txt", false),
        ];
        let (resolved, sizes) = resolve_recording_sizes('C', &entries, &["c:\\USERS"]);
        assert_eq!(paths(&resolved), vec!["C:\\Users", "C:\\Users\\a.txt"]);
        assert_eq!(sizes, vec!["C:\\Users\\a.txt"]);
    }

    #[test]
    fn filter_matches_on_component_boundary() {
        let entries = vec![make_entry(30, 5, "Users", true), make_entry(31, 5, "UsersBackup", true)];
        let (resolved, _) = resolve_recording_sizes('C', &entries, &["C:\\Users"]);
        assert_eq!(paths(&resolved), vec!["C:\\Users"]);
    }

    #[test]
    fn recycle_bin_entries_are_dropped_before_reading_sizes() {
        let entries = vec![
            make_entry(30, 5, "$Recycle.Bin", true),
            make_entry(100, 30, "deleted.txt", false),
            make_entry(40, 5, "#Recycle", true),
            make_entry(200, 5, "keep.txt", false),
        ];
        let (resolved, sizes) = resolve_recording_sizes('C', &entries, &[]);
        assert_eq!(paths(&resolved), vec!["C:\\keep.txt"]);
        assert_eq!(sizes, vec!["C:\\keep.txt"]);
    }

    #[test]
    fn excluded_files_are_dropped_without_a_read() {
        let entries = vec![
            make_entry(30, 5, "Media", true),
            make_entry(31, 30, "Cache", true),
            make_entry(32, 31, "nested", true),
            make_entry(100, 32, "thumbnail.jpg", false),
            make_entry(200, 30, "movie.mkv", false),
        ];
        let scope = IndexScope::new(vec!["C:\\Media".into()], vec!["C:\\Media\\Cache".into()], Vec::new());
        let reads = Mutex::new(Vec::new());

        let resolved = make_test_scanner('C')
            .resolve_entries(
                &entries,
                &[],
                |path| scope.is_included(path, Some("C:")),
                |path| {
                    reads.lock().unwrap().push(path.to_string());
                    FileMetadata::default()
                },
            )
            .unwrap();

        assert_eq!(paths(&resolved), ["C:\\Media", "C:\\Media\\movie.mkv"]);
        assert_eq!(reads.into_inner().unwrap(), ["C:\\Media\\movie.mkv"]);
    }

    #[test]
    fn empty_names_are_skipped() {
        let entries = vec![make_entry(30, 5, "", true), make_entry(100, 30, "file.txt", false)];
        let (resolved, _) = resolve_recording_sizes('C', &entries, &[]);
        assert_eq!(paths(&resolved), vec!["C:\\file.txt"]);
    }

    #[test]
    fn non_ascii_names_keep_their_bytes() {
        let entries = vec![make_entry(30, 5, "Över", true), make_entry(100, 30, "日本.txt", false)];
        let (resolved, _) = resolve_recording_sizes('C', &entries, &["c:\\över"]);
        assert_eq!(paths(&resolved), vec!["C:\\Över", "C:\\Över\\日本.txt"]);
    }

    #[test]
    fn every_file_gets_the_size_and_the_times_of_its_own_path() {
        let time = |path: &str, offset: u64| {
            Some(SystemTime::UNIX_EPOCH + Duration::from_secs(1_000 * path.len() as u64 + offset))
        };
        let mut entries = vec![make_entry(30, 5, "Media", true)];
        for index in 0..500_u64 {
            let name = format!("{}.mkv", "x".repeat(usize::try_from(index).unwrap() + 1));
            entries.push(make_entry(100 + index, 30, &name, false));
        }
        let scanner = make_test_scanner('D');
        let resolved = scanner
            .resolve_entries(
                &entries,
                &[],
                |_| true,
                |path| FileMetadata {
                    size: path.len() as u64,
                    created_time: time(path, 1),
                    modified_time: time(path, 2),
                },
            )
            .unwrap();
        assert_eq!(resolved.len(), 501);
        assert_eq!((resolved[0].size, resolved[0].modified_time), (0, None));
        for (index, entry) in resolved.iter().enumerate().skip(1) {
            assert_eq!(entry.mft_reference, Some(99 + index as u64));
            assert_eq!(entry.size, entry.full_path.len() as u64, "{}", entry.full_path);
            assert_eq!(entry.created_time, time(&entry.full_path, 1), "{}", entry.full_path);
            assert_eq!(entry.modified_time, time(&entry.full_path, 2), "{}", entry.full_path);
        }
    }
}

#[cfg(test)]
mod test_full_path_walk_limits {
    use super::tests::{make_entry, make_test_scanner};
    use super::*;

    pub(super) fn reference_map(entries: &[MftEntry]) -> HashMap<u64, &MftEntry> {
        entries.iter().map(|entry| (entry.file_reference, entry)).collect()
    }

    /// A chain of `length` directories under the root, named "d0" to "d{length - 1}", with references from 1000.
    pub(super) fn directory_chain(length: u64) -> Vec<MftEntry> {
        (0..length)
            .map(|index| {
                let parent = if index == 0 { 5 } else { 1000 + index - 1 };
                make_entry(1000 + index, parent, &format!("d{index}"), true)
            })
            .collect()
    }

    #[test]
    fn two_node_cycle_walks_until_the_depth_limit() {
        let scanner = make_test_scanner('C');
        let entries = vec![
            make_entry(10, 11, "a", true),
            make_entry(11, 10, "b", true),
            make_entry(100, 10, "file.txt", false),
        ];
        let map = reference_map(&entries);
        let path = scanner.build_full_path(&entries[2], &map, 5);
        assert!(path.starts_with("C:\\"));
        assert!(path.ends_with("\\a\\file.txt"));
        assert_eq!(path.matches('\\').count(), 1 + 256);
    }

    #[test]
    fn chain_deeper_than_the_limit_is_truncated_at_the_top() {
        let scanner = make_test_scanner('C');
        let mut entries = directory_chain(300);
        entries.push(make_entry(1, 1299, "leaf.txt", false));
        let map = reference_map(&entries);
        let path = scanner.build_full_path(entries.last().unwrap(), &map, 5);
        assert!(path.starts_with("C:\\d44\\d45\\"));
        assert!(path.ends_with("\\d299\\leaf.txt"));
    }

    #[test]
    fn chain_at_the_limit_is_complete() {
        let scanner = make_test_scanner('C');
        let mut entries = directory_chain(256);
        entries.push(make_entry(1, 1255, "leaf.txt", false));
        let map = reference_map(&entries);
        let path = scanner.build_full_path(entries.last().unwrap(), &map, 5);
        assert!(path.starts_with("C:\\d0\\d1\\"));
        assert!(path.ends_with("\\d255\\leaf.txt"));
    }
}

#[cfg(test)]
mod test_directory_path_memo {
    use super::test_full_path_walk_limits::{directory_chain, reference_map};
    use super::tests::{make_entry, make_test_scanner};
    use super::*;

    /// Build every entry path through the memo and assert it equals the uncached walk.
    fn memoized_paths(drive_letter: char, entries: &[MftEntry]) -> Vec<String> {
        let scanner = make_test_scanner(drive_letter);
        let map = reference_map(entries);
        let mut memo = DirectoryPathMemo::new(&map, entries.len());
        entries
            .iter()
            .map(|entry| {
                let memoized = memo.full_path(&scanner, entry);
                assert_eq!(
                    memoized,
                    scanner.build_full_path(entry, &map, ROOT_REFERENCE),
                    "reference {}",
                    entry.file_reference
                );
                memoized
            })
            .collect()
    }

    #[test]
    fn deep_nesting() {
        let mut entries = directory_chain(40);
        entries.push(make_entry(1, 1039, "leaf.txt", false));
        let paths = memoized_paths('C', &entries);
        assert!(paths.last().unwrap().starts_with("C:\\d0\\d1\\d2\\"));
        assert!(paths.last().unwrap().ends_with("\\d39\\leaf.txt"));
    }

    #[test]
    fn siblings_share_their_parents() {
        let entries = vec![
            make_entry(30, 5, "Users", true),
            make_entry(40, 30, "John", true),
            make_entry(100, 40, "a.txt", false),
            make_entry(101, 40, "b.txt", false),
            make_entry(41, 30, "Jane", true),
            make_entry(102, 41, "c.txt", false),
            make_entry(103, 5, "top.txt", false),
        ];
        let paths = memoized_paths('D', &entries);
        assert_eq!(
            paths,
            vec![
                "D:\\Users",
                "D:\\Users\\John",
                "D:\\Users\\John\\a.txt",
                "D:\\Users\\John\\b.txt",
                "D:\\Users\\Jane",
                "D:\\Users\\Jane\\c.txt",
                "D:\\top.txt",
            ]
        );
    }

    #[test]
    fn children_resolved_before_their_parents_entry() {
        let entries = vec![
            make_entry(100, 40, "a.txt", false),
            make_entry(40, 30, "John", true),
            make_entry(30, 5, "Users", true),
        ];
        let paths = memoized_paths('C', &entries);
        assert_eq!(paths, vec!["C:\\Users\\John\\a.txt", "C:\\Users\\John", "C:\\Users"]);
    }

    #[test]
    fn missing_parent_ends_the_walk() {
        let entries = vec![
            make_entry(30, 999, "Lost", true),
            make_entry(100, 30, "a.txt", false),
            make_entry(101, 998, "orphan.txt", false),
        ];
        let paths = memoized_paths('C', &entries);
        assert_eq!(paths, vec!["C:\\Lost", "C:\\Lost\\a.txt", "C:\\orphan.txt"]);
    }

    #[test]
    fn empty_named_parent_is_skipped() {
        let entries = vec![
            make_entry(30, 5, "Top", true),
            make_entry(31, 30, "", true),
            make_entry(32, 31, "Inner", true),
            make_entry(100, 32, "a.txt", false),
            make_entry(101, 31, "b.txt", false),
        ];
        let paths = memoized_paths('C', &entries);
        assert_eq!(paths[3], "C:\\Top\\Inner\\a.txt");
        assert_eq!(paths[4], "C:\\Top\\b.txt");
        assert_eq!(paths[1], "C:\\Top\\");
    }

    #[test]
    fn two_node_cycle_falls_back_to_the_walk() {
        let entries = vec![
            make_entry(10, 11, "a", true),
            make_entry(11, 10, "b", true),
            make_entry(100, 10, "file.txt", false),
            make_entry(101, 11, "other.txt", false),
            make_entry(102, 5, "fine.txt", false),
        ];
        let paths = memoized_paths('C', &entries);
        assert_eq!(paths[4], "C:\\fine.txt");
    }

    #[test]
    fn self_parent_falls_back_to_the_walk() {
        let entries = vec![make_entry(10, 10, "loop", true), make_entry(100, 10, "x.txt", false)];
        memoized_paths('C', &entries);
    }

    #[test]
    fn chain_deeper_than_the_limit_falls_back_to_the_walk() {
        let mut entries = directory_chain(300);
        entries.push(make_entry(1, 1299, "leaf.txt", false));
        entries.push(make_entry(2, 1100, "middle.txt", false));
        entries.push(make_entry(3, 1254, "edge.txt", false));
        entries.push(make_entry(4, 1255, "over.txt", false));
        memoized_paths('C', &entries);
    }

    #[test]
    fn chain_deeper_than_the_limit_resolved_from_the_bottom_first() {
        let mut entries = vec![make_entry(1, 1299, "leaf.txt", false)];
        entries.extend(directory_chain(300).into_iter().rev());
        memoized_paths('C', &entries);
    }

    #[test]
    fn random_graphs_match_the_walk() {
        let mut state: u64 = 7;
        let mut next = |bound: u64| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (state >> 33) % bound
        };
        for _ in 0..20 {
            let count = 50 + next(400);
            let entries: Vec<MftEntry> = (0..count)
                .map(|index| {
                    let parent = match next(10) {
                        0 => 5,
                        1 => 100_000 + next(10),
                        _ => 10 + next(count),
                    };
                    let name = if next(8) == 0 {
                        String::new()
                    } else {
                        format!("n{index}")
                    };
                    make_entry(10 + index, parent, &name, next(2) == 0)
                })
                .collect();
            memoized_paths('E', &entries);
        }
    }

    #[test]
    fn chain_at_the_limit_uses_the_memo() {
        let mut entries = directory_chain(256);
        entries.push(make_entry(1, 1255, "leaf.txt", false));
        let paths = memoized_paths('C', &entries);
        assert!(paths.last().unwrap().starts_with("C:\\d0\\"));
    }
}

#[cfg(test)]
mod test_real_mft_fixtures {
    use std::collections::HashSet;

    use super::tests::make_test_scanner;
    use super::*;
    use crate::test_fixtures::{
        MFT_ENUM_DATA_DRIVE, MFT_ENUM_PHOTO_DRIVE, MFT_ENUM_SYSTEM_DRIVE, MFT_ENUM_VIDEO_DRIVE, fixture_buffers,
    };

    /// The two photo folders on the photo drive, each holding two subfolders of photos.
    const PHOTO_FOLDERS: [u64; 2] = [77_687, 77_839];

    /// The folder on the photo drive that holds both photo folders.
    const PHOTO_PARENT: u64 = 77_685;

    /// A video folder at the root of the video drive.
    const VIDEO_FOLDER: u64 = 1_616;

    /// A video file in a folder at the root of the video drive.
    const VIDEO_FILE: u64 = 1_408;

    /// File attribute flag for system files.
    const FILE_ATTRIBUTE_SYSTEM: u32 = 0x04;

    /// MFT reference of the `$Extend` metadata directory, which enumeration never returns.
    const EXTEND_REFERENCE: u64 = 11;

    /// MFT reference of the `$Extend\$Deleted` directory on the captured system drive.
    const DELETED_DIRECTORY_REFERENCE: u64 = 29;

    /// Parse every buffer of an MFT enumeration fixture.
    fn parse_fixture(name: &str) -> Vec<MftEntry> {
        fixture_buffers(name)
            .iter()
            .flat_map(|buffer| MftScanner::parse_mft_buffer(buffer, buffer.len()).0)
            .collect()
    }

    /// Resolve the full paths of a fixture's entries with the given path filters.
    fn resolve_fixture(name: &str, drive_letter: char, filters: &[&str]) -> Vec<String> {
        let entries = parse_fixture(name);
        let lowercase_filters: Vec<String> = filters.iter().map(|filter| filter.to_lowercase()).collect();
        make_test_scanner(drive_letter)
            .resolve_entries(&entries, &lowercase_filters, |_| true, |_| FileMetadata::default())
            .unwrap()
            .into_iter()
            .map(|entry| entry.full_path)
            .collect()
    }

    #[test]
    fn parses_every_record_of_each_buffer() {
        let counts: Vec<usize> = fixture_buffers(MFT_ENUM_SYSTEM_DRIVE)
            .iter()
            .map(|buffer| MftScanner::parse_mft_buffer(buffer, buffer.len()).0.len())
            .collect();
        assert_eq!(counts, [297]);
    }

    /// Resolve the full path of every entry of a fixture by MFT reference.
    fn paths_by_reference(name: &str, drive_letter: char) -> std::collections::HashMap<u64, String> {
        let entries = parse_fixture(name);
        make_test_scanner(drive_letter)
            .resolve_entries(&entries, &[], |_| true, |_| FileMetadata::default())
            .unwrap()
            .into_iter()
            .map(|entry| (entry.mft_reference.unwrap(), entry.full_path))
            .collect()
    }

    /// How many paths are below a directory, and how many levels deep the deepest one is.
    #[derive(Debug, PartialEq, Eq)]
    struct Descendants {
        count: usize,
        deepest: usize,
    }

    /// Count the paths under `directory`, and the deepest level below it.
    fn descendants<'a>(paths: impl Iterator<Item = &'a String>, directory: &str) -> Descendants {
        let prefix = format!("{directory}\\");
        let depth = directory.matches('\\').count();
        paths
            .filter(|path| path.starts_with(&prefix))
            .fold(Descendants { count: 0, deepest: 0 }, |found, path| Descendants {
                count: found.count + 1,
                deepest: found.deepest.max(path.matches('\\').count() - depth),
            })
    }

    /// Return whether `path` has the file extension `extension`, ignoring case.
    fn has_extension(path: &str, extension: &str) -> bool {
        std::path::Path::new(path)
            .extension()
            .is_some_and(|found| found.eq_ignore_ascii_case(extension))
    }

    #[test]
    fn photo_folders_resolve_with_their_nested_photos() {
        let paths = paths_by_reference(MFT_ENUM_PHOTO_DRIVE, 'G');
        // Every record except the recycle bin folder and the security identifier folder inside it.
        assert_eq!(paths.len(), 300);
        for folder in PHOTO_FOLDERS {
            let folder_path = &paths[&folder];
            assert_eq!(
                descendants(paths.values(), folder_path),
                Descendants { count: 147, deepest: 2 }
            );
            let photos = paths
                .values()
                .filter(|path| path.starts_with(&format!("{folder_path}\\")) && has_extension(path, "jpg"))
                .count();
            assert_eq!(photos, 145);
        }
        assert_eq!(
            descendants(paths.values(), &paths[&PHOTO_PARENT]),
            Descendants { count: 296, deepest: 3 }
        );
    }

    #[test]
    fn path_filter_keeps_the_media_root() {
        let paths = resolve_fixture(MFT_ENUM_PHOTO_DRIVE, 'G', &["g:\\DATA"]);
        assert_eq!(paths.len(), 300);
        assert!(paths.iter().all(|path| path.starts_with("G:\\Data")));
    }

    #[test]
    fn video_folder_and_video_file_resolve() {
        let paths = paths_by_reference(MFT_ENUM_VIDEO_DRIVE, 'M');
        assert_eq!(paths.len(), 91);
        assert_eq!(
            descendants(paths.values(), &paths[&VIDEO_FOLDER]),
            Descendants { count: 85, deepest: 1 }
        );
        assert!(
            paths
                .values()
                .filter(|path| path.starts_with(&format!("{}\\", paths[&VIDEO_FOLDER])))
                .all(|path| has_extension(path, "mp4"))
        );
        let video = &paths[&VIDEO_FILE];
        assert!(has_extension(video, "mp4"));
        assert_eq!(video.matches('\\').count(), 2);
    }

    #[test]
    fn references_increase_and_the_next_reference_is_past_the_buffer() {
        let mut previous = 0;
        for buffer in fixture_buffers(MFT_ENUM_SYSTEM_DRIVE) {
            let (entries, next_reference) = MftScanner::parse_mft_buffer(&buffer, buffer.len());
            for entry in &entries {
                assert!(entry.file_reference > previous);
                previous = entry.file_reference;
            }
            assert!(next_reference > previous);
        }
    }

    #[test]
    fn sequence_numbers_are_masked_from_references() {
        let entries = parse_fixture(MFT_ENUM_SYSTEM_DRIVE);
        assert!(
            entries
                .iter()
                .all(|entry| entry.file_reference >> 48 == 0 && entry.parent_reference >> 48 == 0)
        );
    }

    #[test]
    fn ntfs_metadata_directories_are_never_enumerated() {
        let entries = parse_fixture(MFT_ENUM_SYSTEM_DRIVE);
        let references: HashSet<u64> = entries.iter().map(|entry| entry.file_reference).collect();
        let missing_parents: HashSet<u64> = entries
            .iter()
            .map(|entry| entry.parent_reference)
            .filter(|parent| *parent != ROOT_REFERENCE && !references.contains(parent))
            .collect();
        assert_eq!(
            missing_parents,
            HashSet::from([EXTEND_REFERENCE, DELETED_DIRECTORY_REFERENCE])
        );
    }

    #[test]
    fn recycle_bin_and_system_folder_entries_are_dropped_on_the_system_drive() {
        let entries = parse_fixture(MFT_ENUM_SYSTEM_DRIVE);
        let paths = resolve_fixture(MFT_ENUM_SYSTEM_DRIVE, 'C', &[]);
        // 48 recycle bin entries, 12 System Volume Information entries,
        // and 23 entries below the never enumerated $Extend and $Extend\$Deleted directories.
        assert_eq!(entries.len() - paths.len(), 83);
        assert!(paths.iter().all(|path| !path.contains("$Recycle.Bin")));
        assert!(paths.iter().all(|path| !path.contains("System Volume Information")));
    }

    #[test]
    fn every_path_is_absolute_without_empty_components() {
        for path in resolve_fixture(MFT_ENUM_SYSTEM_DRIVE, 'C', &[]) {
            assert!(path.starts_with("C:\\"), "{path}");
            assert!(!path.contains("\\\\"), "{path}");
            assert!(!path.ends_with('\\'), "{path}");
        }
    }

    #[test]
    fn unpaired_surrogate_name_decodes_with_a_replacement_character() {
        let entries = parse_fixture(MFT_ENUM_SYSTEM_DRIVE);
        let entry = entries.iter().find(|entry| entry.file_reference == 28235).unwrap();
        assert!(entry.name.contains(char::REPLACEMENT_CHARACTER));
    }

    #[test]
    fn supplementary_plane_names_and_long_names_decode() {
        let paths = resolve_fixture(MFT_ENUM_SYSTEM_DRIVE, 'C', &[]);
        let supplementary = paths
            .iter()
            .filter(|path| path.chars().any(|character| u32::from(character) > 0xFFFF))
            .count();
        assert_eq!(supplementary, 43);
        let longest = parse_fixture(MFT_ENUM_SYSTEM_DRIVE)
            .iter()
            .map(|entry| entry.name.encode_utf16().count())
            .max();
        assert_eq!(longest, Some(211));
    }

    #[test]
    fn entries_below_unenumerated_metadata_directories_are_dropped() {
        let paths = resolve_fixture(MFT_ENUM_SYSTEM_DRIVE, 'C', &[]);
        let root_names: Vec<&str> = paths
            .iter()
            .filter_map(|path| path.strip_prefix("C:\\"))
            .filter(|relative| !relative.contains('\\'))
            .collect();
        assert!(!root_names.contains(&"$RmMetadata"), "{root_names:?}");
        let hex_names: Vec<&&str> = root_names
            .iter()
            .filter(|name| name.len() == 24 && name.chars().all(|character| character.is_ascii_hexdigit()))
            .collect();
        assert!(
            hex_names.is_empty(),
            "$Extend\\$Deleted entries resolved at the root: {hex_names:?}"
        );
        assert!(paths.iter().all(|path| !path.contains("$TxfLog")));
    }

    #[test]
    fn uppercase_recycle_bin_and_system_folder_are_dropped_on_the_data_drive() {
        let paths = resolve_fixture(MFT_ENUM_DATA_DRIVE, 'D', &[]);
        // 121 records without the 40 entries of the recycle bin, the System Volume Information folder,
        // and $RmMetadata below the never enumerated $Extend directory.
        assert_eq!(paths.len(), 79);
        for path in &paths {
            let folded = path.to_lowercase();
            assert!(!folded.contains("$recycle.bin"), "{path}");
            assert!(!folded.contains("system volume information"), "{path}");
        }
    }

    #[test]
    fn data_drive_recycle_bin_is_uppercase() {
        let entries = parse_fixture(MFT_ENUM_DATA_DRIVE);
        assert_eq!(entries.len(), 121);
        let recycle_bin = entries
            .iter()
            .find(|entry| entry.parent_reference == ROOT_REFERENCE && entry.name == "$RECYCLE.BIN")
            .unwrap();
        assert!(recycle_bin.is_directory);
        let hidden_system = FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM;
        assert_eq!(recycle_bin.attributes & hidden_system, hidden_system);
    }
}

#[cfg(test)]
mod test_collect_enumeration {
    use super::*;
    use crate::test_fixtures::{MFT_ENUM_PHOTO_DRIVE, fixture_buffers};

    /// Win32 error code of access denied.
    const ERROR_ACCESS_DENIED: u32 = 5;

    /// Win32 error code of a device that is not ready, as when a drive is disconnected.
    const ERROR_NOT_READY: u32 = 21;

    /// Serve the captured enumeration buffers in order, then `final_error`.
    fn captured_enumeration(final_error: u32) -> impl FnMut(u64) -> Result<Vec<u8>, u32> {
        let mut buffers = fixture_buffers(MFT_ENUM_PHOTO_DRIVE).into_iter();
        move |_| buffers.next().ok_or(final_error)
    }

    #[test]
    fn end_of_enumeration_returns_every_entry() {
        let entries = MftScanner::collect_enumeration(captured_enumeration(ERROR_HANDLE_EOF)).unwrap();
        assert_eq!(entries.len(), 302);
    }

    #[test]
    fn failing_first_call_fails_the_enumeration() {
        let result = MftScanner::collect_enumeration(|_| Err(ERROR_ACCESS_DENIED));
        assert!(result.is_err());
    }

    #[test]
    fn failing_later_call_fails_the_enumeration() {
        let result = MftScanner::collect_enumeration(captured_enumeration(ERROR_NOT_READY));
        assert!(result.is_err());
    }

    #[test]
    fn start_references_follow_the_buffer_headers() {
        let mut starts = Vec::new();
        let mut buffers = fixture_buffers(MFT_ENUM_PHOTO_DRIVE).into_iter();
        MftScanner::collect_enumeration(|start| {
            starts.push(start);
            buffers.next().ok_or(ERROR_HANDLE_EOF)
        })
        .unwrap();
        let header = fixture_buffers(MFT_ENUM_PHOTO_DRIVE)[0][..8].try_into().unwrap();
        assert_eq!(starts, [0, u64::from_le_bytes(header)]);
    }
}

#[cfg(test)]
mod test_path_filter_boundaries {
    use super::tests::{make_entry, make_test_scanner};
    use super::*;

    fn sample_entries() -> Vec<MftEntry> {
        vec![
            make_entry(30, 5, "Users", true),
            make_entry(31, 30, "Alice", true),
            make_entry(32, 31, "notes.txt", false),
            make_entry(40, 5, "UsersBackup", true),
            make_entry(41, 40, "secret.txt", false),
        ]
    }

    #[test]
    fn path_filter_enforces_component_boundary() {
        let scanner = make_test_scanner('C');
        let entries = sample_entries();
        let filters = vec!["c:\\users".to_string()];

        let resolved = scanner
            .resolve_entries(&entries, &filters, |_| true, |_| FileMetadata::default())
            .unwrap();
        let paths: Vec<&str> = resolved.iter().map(|entry| entry.full_path.as_str()).collect();

        assert_eq!(
            paths,
            vec!["C:\\Users", "C:\\Users\\Alice", "C:\\Users\\Alice\\notes.txt"]
        );
    }

    #[test]
    fn path_filter_normalizes_forward_and_trailing_slashes() {
        let scanner = make_test_scanner('C');
        let entries = sample_entries();

        for raw_filter in ["C:/Users", "C:/Users/", "C:\\Users\\"] {
            let filters = vec![raw_filter.to_string()];
            let resolved = scanner
                .resolve_entries(&entries, &filters, |_| true, |_| FileMetadata::default())
                .unwrap();
            let paths: Vec<&str> = resolved.iter().map(|entry| entry.full_path.as_str()).collect();
            assert_eq!(
                paths,
                vec!["C:\\Users", "C:\\Users\\Alice", "C:\\Users\\Alice\\notes.txt"],
                "filter {raw_filter:?} should match C:\\Users subtree without sibling prefixes"
            );
        }
    }
}

#[cfg(all(test, windows))]
mod test_file_metadata {
    use std::fs;

    use cli_tools_common::test_support::TempTree;

    use super::*;

    #[test]
    fn size_and_times_equal_the_standard_library() {
        let tree = TempTree::new();
        let path = tree.path().join("file.bin");
        fs::write(&path, [0_u8; 1234]).unwrap();
        let expected = fs::metadata(&path).unwrap();

        let metadata = MftScanner::read_file_metadata(&path.to_string_lossy());

        assert_eq!(metadata.size, 1234);
        assert_eq!(metadata.created_time, Some(expected.created().unwrap()));
        assert_eq!(metadata.modified_time, Some(expected.modified().unwrap()));
    }

    #[test]
    fn file_with_a_long_path_has_its_size_and_times() {
        let tree = TempTree::new();
        let mut path = tree.path().to_path_buf();
        for _ in 0..6 {
            path.push("d".repeat(50));
        }
        fs::create_dir_all(&path).unwrap();
        path.push("episode.mkv");
        fs::write(&path, [0_u8; 321]).unwrap();
        let path_text = path.to_string_lossy().into_owned();
        assert!(path_text.len() > 260, "{path_text}");

        let metadata = MftScanner::read_file_metadata(&path_text);

        assert_eq!(metadata.size, 321);
        assert_eq!(
            metadata.modified_time,
            Some(fs::metadata(&path).unwrap().modified().unwrap())
        );
    }

    #[test]
    fn missing_file_has_no_size_and_no_times() {
        let tree = TempTree::new();
        let missing = tree.path().join("missing.bin");

        assert_eq!(
            MftScanner::read_file_metadata(&missing.to_string_lossy()),
            FileMetadata::default()
        );
    }
}
