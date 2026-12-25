//! Win32 queries for the disks of a volume, their bus and seek penalty, and the share of a mapped drive letter.
//!
//! The disk queries open their devices without any access rights, which needs no elevation.

use std::fs;
use std::io;
use std::mem::offset_of;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;

use windows_sys::Win32::Foundation::NO_ERROR;
use windows_sys::Win32::NetworkManagement::WNet::WNetGetConnectionW;
use windows_sys::Win32::Storage::FileSystem::{
    BusTypeNvme, GetVolumeNameForVolumeMountPointW, GetVolumePathNameW, IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::{
    DEVICE_SEEK_PENALTY_DESCRIPTOR, DISK_EXTENT, IOCTL_STORAGE_QUERY_PROPERTY, PropertyStandardQuery,
    STORAGE_DEVICE_DESCRIPTOR, STORAGE_PROPERTY_ID, STORAGE_PROPERTY_QUERY, StorageDeviceProperty,
    StorageDeviceSeekPenaltyProperty, VOLUME_DISK_EXTENTS,
};

use super::{DriveId, PhysicalDrive, normalize_drive_name};
use crate::drive::nearest_existing_directory;

/// Length in UTF-16 code units of the buffers that receive paths, the longest path Windows supports.
const PATH_CAPACITY: usize = 32_768;

/// Size in bytes of the buffer for device queries, enough for the extents of 40 disks.
const QUERY_CAPACITY: usize = 1024;

/// Find the disks of the local volume that holds `path`.
pub(super) fn local_volume(path: &Path) -> io::Result<PhysicalDrive> {
    let root = volume_root(&nearest_existing_directory(path))?;
    let name = normalize_drive_name(&root);
    let disks = volume_disks(&root).unwrap_or_default();
    if disks.is_empty() {
        return Ok(PhysicalDrive {
            ids: vec![DriveId::Volume(name.to_lowercase())],
            names: vec![name],
            is_nvme: None,
            has_seek_penalty: None,
        });
    }

    let mut is_nvme = Some(true);
    let mut has_seek_penalty = Some(false);
    for disk in &disks {
        let device = open_device(&format!(r"\\.\PhysicalDrive{disk}")).ok();
        let bus = device.as_ref().and_then(|device| {
            let answer = query_property(device, StorageDeviceProperty).ok()?;
            read_u32(&answer, offset_of!(STORAGE_DEVICE_DESCRIPTOR, BusType))
        });
        let seeks = device.as_ref().and_then(|device| {
            let answer = query_property(device, StorageDeviceSeekPenaltyProperty).ok()?;
            answer
                .get(offset_of!(DEVICE_SEEK_PENALTY_DESCRIPTOR, IncursSeekPenalty))
                .map(|value| *value != 0)
        });
        is_nvme = is_nvme
            .zip(bus)
            .map(|(all, bus)| all && i64::from(bus) == i64::from(BusTypeNvme));
        // One disk that seeks slows the volume down, whatever is known about the others.
        has_seek_penalty = match (has_seek_penalty, seeks) {
            (Some(true), _) | (_, Some(true)) => Some(true),
            (Some(false), Some(false)) => Some(false),
            _ => None,
        };
    }
    Ok(PhysicalDrive {
        ids: disks.into_iter().map(DriveId::Disk).collect(),
        names: vec![name],
        is_nvme,
        has_seek_penalty,
    })
}

/// The remote path of a drive letter such as "Z:", or `None` when it is not a mapped network drive.
pub(super) fn mapped_share(letter: &str) -> Option<String> {
    let local_name = null_terminated(letter.encode_utf16());
    let mut buffer = vec![0_u16; PATH_CAPACITY];
    let mut length = u32::try_from(buffer.len()).ok()?;
    // SAFETY: The name is null terminated, and the length is the size of the buffer.
    #[expect(unsafe_code, reason = "resolving a mapped network drive through the Win32 API")]
    let result = unsafe { WNetGetConnectionW(local_name.as_ptr(), buffer.as_mut_ptr(), &raw mut length) };
    (result == NO_ERROR).then(|| until_null(&buffer))
}

/// Root of the volume that holds an existing directory, such as `C:\` or the folder a volume is mounted at.
fn volume_root(directory: &Path) -> io::Result<String> {
    let path = null_terminated(directory.as_os_str().encode_wide());
    let mut buffer = vec![0_u16; PATH_CAPACITY];
    let length = u32::try_from(buffer.len()).unwrap_or(u32::MAX);
    // SAFETY: The path is null terminated, and the length is the size of the buffer.
    #[expect(unsafe_code, reason = "the standard library cannot find the volume of a path")]
    let succeeded = unsafe { GetVolumePathNameW(path.as_ptr(), buffer.as_mut_ptr(), length) } != 0;
    if succeeded {
        Ok(until_null(&buffer))
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Numbers of the disks that hold the volume mounted at `root`, sorted and without repeats.
fn volume_disks(root: &str) -> io::Result<Vec<u32>> {
    let mount_point = null_terminated(root.encode_utf16());
    let mut buffer = [0_u16; 64];
    // SAFETY: The path is null terminated and ends in a separator, and the length is the size of the buffer.
    #[expect(unsafe_code, reason = "the standard library cannot find the volume of a path")]
    let succeeded = unsafe { GetVolumeNameForVolumeMountPointW(mount_point.as_ptr(), buffer.as_mut_ptr(), 64) } != 0;
    if !succeeded {
        return Err(io::Error::last_os_error());
    }
    // With its trailing separator the name would open the root directory instead of the volume.
    let volume = open_device(until_null(&buffer).trim_end_matches('\\'))?;
    let answer = device_control(&volume, IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS, None)?;
    Ok(disks_of_extents(&answer))
}

/// Disk numbers in the bytes of a `VOLUME_DISK_EXTENTS` answer, sorted and without repeats.
fn disks_of_extents(answer: &[u8]) -> Vec<u32> {
    let count = read_u32(answer, offset_of!(VOLUME_DISK_EXTENTS, NumberOfDiskExtents)).unwrap_or(0) as usize;
    let mut disks: Vec<u32> = answer
        .get(offset_of!(VOLUME_DISK_EXTENTS, Extents)..)
        .unwrap_or_default()
        .as_chunks::<{ size_of::<DISK_EXTENT>() }>()
        .0
        .iter()
        .take(count)
        .filter_map(|extent| read_u32(extent, offset_of!(DISK_EXTENT, DiskNumber)))
        .collect();
    disks.sort_unstable();
    disks.dedup();
    disks
}

/// Open a device or volume for queries only.
fn open_device(name: &str) -> io::Result<fs::File> {
    fs::OpenOptions::new().access_mode(0).open(name)
}

/// Ask a disk for one of its properties, and return the bytes of the descriptor.
fn query_property(device: &fs::File, property: STORAGE_PROPERTY_ID) -> io::Result<Vec<u8>> {
    let query = STORAGE_PROPERTY_QUERY {
        PropertyId: property,
        QueryType: PropertyStandardQuery,
        AdditionalParameters: [0],
    };
    device_control(device, IOCTL_STORAGE_QUERY_PROPERTY, Some(&query))
}

/// Send a query to a device, and return the bytes it answers with.
fn device_control(device: &fs::File, code: u32, query: Option<&STORAGE_PROPERTY_QUERY>) -> io::Result<Vec<u8>> {
    let mut answer = vec![0_u8; QUERY_CAPACITY];
    let mut length = 0;
    let input = query.map_or(std::ptr::null(), std::ptr::from_ref);
    let input_size = query.map_or(0, |_| size_of::<STORAGE_PROPERTY_QUERY>());
    // SAFETY: The device is open, both sizes match their buffers, and the call is synchronous without an overlapped.
    #[expect(unsafe_code, reason = "device queries go through DeviceIoControl")]
    let succeeded = unsafe {
        DeviceIoControl(
            device.as_raw_handle(),
            code,
            input.cast(),
            input_size as u32,
            answer.as_mut_ptr().cast(),
            QUERY_CAPACITY as u32,
            &raw mut length,
            std::ptr::null_mut(),
        )
    } != 0;
    if !succeeded {
        return Err(io::Error::last_os_error());
    }
    answer.truncate(length as usize);
    Ok(answer)
}

/// Read a native endian number at `offset`, or `None` past the end.
fn read_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    let value = bytes.get(offset..offset.checked_add(4)?)?;
    value.try_into().ok().map(u32::from_ne_bytes)
}

/// The text before the first null.
fn until_null(buffer: &[u16]) -> String {
    let text = buffer.split(|unit| *unit == 0).next().unwrap_or_default();
    String::from_utf16_lossy(text)
}

/// The text with a terminating null.
fn null_terminated(text: impl Iterator<Item = u16>) -> Vec<u16> {
    text.chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod test_disk_extents {
    use super::*;

    /// Bytes of an answer that claims `count` extents and holds one for each of `disks`.
    fn extents(count: u32, disks: &[u32]) -> Vec<u8> {
        let mut answer = vec![0_u8; offset_of!(VOLUME_DISK_EXTENTS, Extents)];
        answer[..4].copy_from_slice(&count.to_ne_bytes());
        for disk in disks {
            let mut extent = vec![0_u8; size_of::<DISK_EXTENT>()];
            extent[..4].copy_from_slice(&disk.to_ne_bytes());
            answer.extend(extent);
        }
        answer
    }

    #[test]
    fn reads_every_disk_once_in_order() {
        assert_eq!(disks_of_extents(&extents(1, &[4])), [4]);
        assert_eq!(disks_of_extents(&extents(4, &[7, 2, 7, 5])), [2, 5, 7]);
    }

    #[test]
    fn ignores_bytes_past_the_count_and_a_count_past_the_bytes() {
        assert_eq!(disks_of_extents(&extents(1, &[1, 2])), [1]);
        assert_eq!(disks_of_extents(&extents(9, &[1, 2])), [1, 2]);
        assert_eq!(disks_of_extents(&[]), Vec::<u32>::new());
        assert_eq!(disks_of_extents(&[1, 0]), Vec::<u32>::new());
    }

    #[test]
    fn a_local_letter_is_not_mapped() {
        let letter = std::env::temp_dir()
            .to_string_lossy()
            .chars()
            .take(2)
            .collect::<String>();
        assert_eq!(mapped_share(&letter), None);
    }
}
