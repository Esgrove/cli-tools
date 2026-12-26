//! The files that another program put on the Windows clipboard.
//!
//! [`ClipboardFiles::read`] takes what Ctrl+C or Ctrl+X left there,
//! and [`ClipboardFiles::clear_after_move`] forgets a cut, so the moved files are not pasted twice.

use std::path::PathBuf;
use std::thread;
use std::time::Duration;
use std::{io, ptr, slice};

use anyhow::{Context, Result};
use windows_sys::Win32::Foundation::HGLOBAL;
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber, IsClipboardFormatAvailable,
    OpenClipboard, RegisterClipboardFormatW,
};
use windows_sys::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
use windows_sys::Win32::System::Ole::CF_HDROP;

use crate::file_list::{PREFERRED_DROP_EFFECT, parse_drop_effect, parse_file_list};
use crate::job::Operation;

/// Number of attempts to open the clipboard, which only one program can use at a time.
const OPEN_ATTEMPTS: u32 = 20;

/// Time between two attempts to open the clipboard.
const OPEN_INTERVAL: Duration = Duration::from_millis(25);

/// The files that were copied or cut.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardFiles {
    /// Whether they were copied or cut.
    pub operation: Operation,
    /// The files and directories.
    pub sources: Vec<PathBuf>,
    /// Number that Windows changes with the content of the clipboard.
    sequence: u32,
}

/// The clipboard while this program has it open.
struct OpenedClipboard;

impl ClipboardFiles {
    /// Read the files on the clipboard. Returns `None` when it holds none.
    ///
    /// # Errors
    /// Returns an error if another program keeps the clipboard open or its file list is broken.
    pub fn read() -> Result<Option<Self>> {
        let clipboard = OpenedClipboard::open()?;
        let Some(list) = clipboard.data(u32::from(CF_HDROP))? else {
            return Ok(None);
        };
        let sources = parse_file_list(&list)?;
        if sources.is_empty() {
            return Ok(None);
        }
        let effect = clipboard.data(format_number(PREFERRED_DROP_EFFECT)?)?;
        Ok(Some(Self {
            // Programs that cannot cut leave the wish out.
            operation: effect
                .and_then(|effect| parse_drop_effect(&effect))
                .unwrap_or(Operation::Copy),
            sources,
            sequence: sequence_number(),
        }))
    }

    /// Empty the clipboard after a cut was taken, unless something else was copied since.
    ///
    /// # Errors
    /// Returns an error if the clipboard cannot be opened or emptied.
    pub fn clear_after_move(&self) -> Result<()> {
        if self.operation == Operation::Copy {
            return Ok(());
        }
        let clipboard = OpenedClipboard::open()?;
        if sequence_number() == self.sequence {
            clipboard.clear()?;
        }
        Ok(())
    }
}

impl OpenedClipboard {
    /// Open the clipboard, and wait for a program that uses it right now.
    fn open() -> Result<Self> {
        for attempt in 1..=OPEN_ATTEMPTS {
            #[expect(unsafe_code, reason = "calls the Win32 clipboard API")]
            // SAFETY: A null window is allowed, and the clipboard is closed when the value is dropped.
            if unsafe { OpenClipboard(ptr::null_mut()) } != 0 {
                return Ok(Self);
            }
            if attempt < OPEN_ATTEMPTS {
                thread::sleep(OPEN_INTERVAL);
            }
        }
        Err(io::Error::last_os_error()).context("Failed to open the clipboard")
    }

    /// Copy the bytes of a format. Returns `None` when the clipboard does not hold it.
    #[expect(
        clippy::unused_self,
        reason = "the clipboard has to be open, which the value stands for"
    )]
    fn data(&self, format: u32) -> Result<Option<Vec<u8>>> {
        #[expect(unsafe_code, reason = "calls the Win32 clipboard and memory API")]
        // SAFETY: The clipboard is open, so its handle stays valid until it is closed.
        // The bytes are copied while the memory is locked, and never past the size that Windows reports.
        unsafe {
            if IsClipboardFormatAvailable(format) == 0 {
                return Ok(None);
            }
            let memory: HGLOBAL = GetClipboardData(format);
            let content = if memory.is_null() {
                ptr::null()
            } else {
                GlobalLock(memory).cast::<u8>().cast_const()
            };
            if content.is_null() {
                return Err(io::Error::last_os_error()).context("Failed to read the clipboard");
            }
            let bytes = slice::from_raw_parts(content, GlobalSize(memory)).to_vec();
            GlobalUnlock(memory);
            Ok(Some(bytes))
        }
    }

    /// Remove everything from the clipboard.
    #[expect(
        clippy::unused_self,
        reason = "the clipboard has to be open, which the value stands for"
    )]
    fn clear(&self) -> Result<()> {
        #[expect(unsafe_code, reason = "calls the Win32 clipboard API")]
        // SAFETY: The clipboard is open, and no memory of it is in use.
        let is_cleared = unsafe { EmptyClipboard() } != 0;
        if is_cleared {
            Ok(())
        } else {
            Err(io::Error::last_os_error()).context("Failed to empty the clipboard")
        }
    }
}

impl Drop for OpenedClipboard {
    fn drop(&mut self) {
        #[expect(unsafe_code, reason = "calls the Win32 clipboard API")]
        // SAFETY: The value exists only while the clipboard is open.
        unsafe {
            CloseClipboard();
        }
    }
}

/// Number of a clipboard format that programs agree on by name.
fn format_number(name: &str) -> Result<u32> {
    let name: Vec<u16> = name.encode_utf16().chain([0]).collect();
    #[expect(unsafe_code, reason = "calls the Win32 clipboard API")]
    // SAFETY: The name ends with a zero and outlives the call.
    let number = unsafe { RegisterClipboardFormatW(name.as_ptr()) };
    if number == 0 {
        return Err(io::Error::last_os_error()).context("Failed to find a clipboard format");
    }
    Ok(number)
}

/// The number that changes with the content of the clipboard.
fn sequence_number() -> u32 {
    #[expect(unsafe_code, reason = "calls the Win32 clipboard API")]
    // SAFETY: The call has no parameters and reads only a number.
    unsafe {
        GetClipboardSequenceNumber()
    }
}

#[cfg(test)]
mod test_clipboard {
    use windows_sys::Win32::Foundation::{GENERIC_ALL, GlobalFree};
    use windows_sys::Win32::System::DataExchange::SetClipboardData;
    use windows_sys::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc};
    use windows_sys::Win32::System::StationsAndDesktops::{CreateWindowStationW, SetProcessWindowStation};

    use super::*;

    /// Replace the clipboard with these formats.
    fn fill(contents: &[(u32, &[u8])]) {
        let clipboard = OpenedClipboard::open().unwrap();
        clipboard.clear().unwrap();
        for (format, content) in contents {
            #[expect(unsafe_code, reason = "calls the Win32 clipboard and memory API")]
            // SAFETY: The bytes are copied into memory of the same size, which the clipboard then owns.
            unsafe {
                let memory = GlobalAlloc(GMEM_MOVEABLE, content.len());
                assert!(!memory.is_null());
                let target = GlobalLock(memory).cast::<u8>();
                ptr::copy_nonoverlapping(content.as_ptr(), target, content.len());
                GlobalUnlock(memory);
                if SetClipboardData(*format, memory).is_null() {
                    GlobalFree(memory);
                    panic!("{}", io::Error::last_os_error());
                }
            }
        }
    }

    /// One test, since the window station and its clipboard are shared by the process.
    #[test]
    fn files_are_read_and_a_cut_is_forgotten() {
        #[expect(unsafe_code, reason = "calls the Win32 window station API")]
        // SAFETY: No test of this process has a window, and the new station lives as long as the process.
        // It has a clipboard of its own, so the one of the user is never touched.
        unsafe {
            let station = CreateWindowStationW(ptr::null(), 0, GENERIC_ALL, ptr::null());
            assert!(!station.is_null(), "{}", io::Error::last_os_error());
            assert_ne!(SetProcessWindowStation(station), 0, "{}", io::Error::last_os_error());
        }
        assert_eq!(ClipboardFiles::read().unwrap(), None);

        let mut list = vec![0; 20];
        list[0] = 20;
        list[16] = 1;
        list.extend("C:\\one.txt\0\0".encode_utf16().flat_map(u16::to_le_bytes));
        let file_format = u32::from(CF_HDROP);
        let effect_format = format_number(PREFERRED_DROP_EFFECT).unwrap();

        fill(&[(file_format, &list)]);
        let copied = ClipboardFiles::read().unwrap().unwrap();
        assert_eq!(copied.operation, Operation::Copy);
        assert_eq!(copied.sources, [PathBuf::from(r"C:\one.txt")]);
        copied.clear_after_move().unwrap();
        assert!(ClipboardFiles::read().unwrap().is_some());

        fill(&[(file_format, &list), (effect_format, &[2, 0, 0, 0])]);
        let cut = ClipboardFiles::read().unwrap().unwrap();
        assert_eq!(cut.operation, Operation::Move);
        // Something else was copied after the cut was read.
        fill(&[(file_format, &list), (effect_format, &[5, 0, 0, 0])]);
        cut.clear_after_move().unwrap();
        assert!(ClipboardFiles::read().unwrap().is_some());

        fill(&[(file_format, &list), (effect_format, &[2, 0, 0, 0])]);
        ClipboardFiles::read().unwrap().unwrap().clear_after_move().unwrap();
        assert_eq!(ClipboardFiles::read().unwrap(), None);
    }
}
