//! Reading the formats of a data object, and telling its source what became of the files.

use std::path::PathBuf;
use std::{ptr, slice};

use cli_tools_filemove::file_list::{DROP_EFFECT_MOVE, parse_file_list};
use windows::Win32::Foundation::GlobalFree;
use windows::Win32::System::Com::{
    DVASPECT_CONTENT, FORMATETC, IDataObject, STGMEDIUM, STGMEDIUM_0, TYMED, TYMED_HGLOBAL,
};
use windows::Win32::System::DataExchange::RegisterClipboardFormatW;
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock};
use windows::Win32::System::Ole::{CF_HDROP, ReleaseStgMedium};
use windows::Win32::UI::Shell::{CFSTR_LOGICALPERFORMEDDROPEFFECT, CFSTR_PERFORMEDDROPEFFECT, CFSTR_SHELLIDLIST};
#[cfg(test)]
use windows_core::HSTRING;
use windows_core::{Error, PCWSTR, Param, Result};

/// Drop effect of an operation that left nothing for the source to do.
const DROP_EFFECT_NONE: u32 = 0;

/// Whether the data names items of the shell.
pub fn has_shell_items(data: &IDataObject) -> bool {
    has_format(data, CFSTR_SHELLIDLIST)
}

/// The paths of the files. The list is empty when there are none or it cannot be read.
pub fn sources(data: &IDataObject) -> Vec<PathBuf> {
    read(data, CF_HDROP.0)
        .ok()
        .and_then(|bytes| parse_file_list(&bytes).ok())
        .unwrap_or_default()
}

/// Tell the source that the target moves the files by itself, so the source must not delete them.
///
/// The performed effect is about the work that is left for the source, and the logical one about what the user sees.
///
/// The documentation also asks for "Paste Succeeded" with a move after a cut.
/// The data objects of the shell delete the files as soon as they get that value, whatever the other formats say,
/// so it must never be written here.
///
/// # Errors
/// Returns an error if the data object does not take one of the values.
pub fn report_taken_move(data: &IDataObject) -> Result<()> {
    write(data, CFSTR_PERFORMEDDROPEFFECT, DROP_EFFECT_NONE)?;
    write(data, CFSTR_LOGICALPERFORMEDDROPEFFECT, DROP_EFFECT_MOVE)
}

/// Store a number in the format with this name.
///
/// # Errors
/// Returns an error if the format cannot be registered, the memory cannot be allocated,
/// or the data object does not take the value.
pub fn write(data: &IDataObject, name: impl Param<PCWSTR>, value: u32) -> Result<()> {
    let description = description(format_number(name)?);
    let bytes = value.to_le_bytes();
    #[expect(unsafe_code, reason = "calls the data object and fills its memory")]
    // SAFETY: The bytes are copied into locked memory of the same size.
    // The data object owns the memory when it took it, and otherwise the memory is freed here.
    unsafe {
        let memory = GlobalAlloc(GMEM_MOVEABLE, bytes.len())?;
        let content = GlobalLock(memory).cast::<u8>();
        if content.is_null() {
            let error = Error::from_thread();
            let _ = GlobalFree(Some(memory));
            return Err(error);
        }
        ptr::copy_nonoverlapping(bytes.as_ptr(), content, bytes.len());
        let _ = GlobalUnlock(memory);
        let medium = STGMEDIUM {
            tymed: TYMED_HGLOBAL.0.cast_unsigned(),
            u: STGMEDIUM_0 { hGlobal: memory },
            ..STGMEDIUM::default()
        };
        data.SetData(&raw const description, &raw const medium, true)
            .inspect_err(|_| {
                let _ = GlobalFree(Some(memory));
            })
    }
}

/// Read a number that was stored with [`write`].
#[cfg(test)]
pub fn read_effect(data: &IDataObject, name: &str) -> Option<u32> {
    let bytes = read(data, format_number(&HSTRING::from(name)).ok()?).ok()?;
    Some(u32::from_le_bytes(*bytes.first_chunk()?))
}

/// Whether the data comes in the format with this name.
fn has_format(data: &IDataObject, name: impl Param<PCWSTR>) -> bool {
    let Ok(format) = format_number(name) else {
        return false;
    };
    let description = description(format);
    #[expect(unsafe_code, reason = "calls the data object")]
    // SAFETY: The description outlives the call.
    unsafe { data.QueryGetData(&raw const description) }.is_ok()
}

/// Copy the bytes of a format.
fn read(data: &IDataObject, format: u16) -> Result<Vec<u8>> {
    let description = description(format);
    #[expect(unsafe_code, reason = "calls the data object and reads its memory")]
    // SAFETY: The medium holds global memory, since nothing else is asked for.
    // Its bytes are copied while it is locked, within the size that Windows reports, and then it is released.
    unsafe {
        let mut medium = data.GetData(&raw const description)?;
        let memory = medium.u.hGlobal;
        let content = GlobalLock(memory).cast::<u8>();
        let bytes = if content.is_null() {
            Err(Error::from_thread())
        } else {
            let bytes = slice::from_raw_parts(content, GlobalSize(memory)).to_vec();
            // The result only tells that the last lock is gone.
            let _ = GlobalUnlock(memory);
            Ok(bytes)
        };
        ReleaseStgMedium(&raw mut medium);
        bytes
    }
}

/// Describe a format that comes in global memory.
const fn description(format: u16) -> FORMATETC {
    let TYMED(medium) = TYMED_HGLOBAL;
    FORMATETC {
        cfFormat: format,
        ptd: ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: medium.cast_unsigned(),
    }
}

/// Number of a format that programs agree on by name.
fn format_number(name: impl Param<PCWSTR>) -> Result<u16> {
    #[expect(unsafe_code, reason = "calls the Win32 clipboard API")]
    // SAFETY: The name ends with a zero and outlives the call.
    let number = unsafe { RegisterClipboardFormatW(name) };
    // The numbers of named formats end at 0xFFFF.
    u16::try_from(number)
        .ok()
        .filter(|number| *number != 0)
        .ok_or_else(Error::from_thread)
}
