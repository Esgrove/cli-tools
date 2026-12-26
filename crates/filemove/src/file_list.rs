//! Parsing the formats in which Windows programs offer files on the clipboard and in a drag.
//!
//! [`parse_file_list`] reads the paths of `CF_HDROP`, and [`parse_drop_effect`] the wish to copy or to move.
//! Both take the bytes of another program, so they check every length and never trust an offset.

use std::path::PathBuf;

use anyhow::{Context, Result};

use crate::job::Operation;

/// Name of the clipboard format that tells whether files were copied or cut.
pub const PREFERRED_DROP_EFFECT: &str = "Preferred DropEffect";

/// Bit of a drop effect that asks for a copy.
pub const DROP_EFFECT_COPY: u32 = 1;

/// Bit of a drop effect that asks for a move.
pub const DROP_EFFECT_MOVE: u32 = 2;

/// Size of the `DROPFILES` header.
const HEADER_SIZE: usize = 20;

/// Offset of the flag in the header that tells whether the paths are UTF-16.
const WIDE_FLAG_OFFSET: usize = 16;

/// Read the paths of a `CF_HDROP` file list.
///
/// # Errors
/// Returns an error if the list is cut off, or if a path is empty or not valid Unicode.
pub fn parse_file_list(bytes: &[u8]) -> Result<Vec<PathBuf>> {
    let header = "The file list has no complete header";
    let offset = usize::try_from(read_u32(bytes, 0).context(header)?)?;
    let is_wide = read_u32(bytes, WIDE_FLAG_OFFSET).context(header)? != 0;
    anyhow::ensure!(
        offset >= HEADER_SIZE,
        "The paths of the file list are inside its header"
    );
    let content = bytes.get(offset..).context("The file list is cut off")?;
    let text = if is_wide {
        let units: Vec<u16> = content
            .as_chunks::<2>()
            .0
            .iter()
            .map(|unit| u16::from_le_bytes(*unit))
            .collect();
        String::from_utf16(list_content(&units)?).context("A path in the file list is not valid Unicode")?
    } else {
        // These paths are in the code page of the other program. Only the part that all code pages share is certain.
        let content = list_content(content)?;
        anyhow::ensure!(content.is_ascii(), "The file list is in an unknown code page");
        String::from_utf8(content.to_vec())?
    };
    Ok(text
        .split_terminator('\0')
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .collect())
}

/// Read what the other program wants to happen with its files. A cut asks for a move.
///
/// Returns `None` when only a link is offered or the value is cut off.
#[must_use]
pub fn parse_drop_effect(bytes: &[u8]) -> Option<Operation> {
    let effect = read_u32(bytes, 0)?;
    if effect & DROP_EFFECT_COPY != 0 {
        Some(Operation::Copy)
    } else if effect & DROP_EFFECT_MOVE != 0 {
        Some(Operation::Move)
    } else {
        None
    }
}

/// The paths of a list without the empty one that ends it.
fn list_content<T: Copy + Default + PartialEq>(units: &[T]) -> Result<&[T]> {
    let zero = T::default();
    if units.first() == Some(&zero) {
        return Ok(&[]);
    }
    let end = units
        .windows(2)
        .position(|pair| pair == [zero, zero])
        .context("The file list has no end")?;
    Ok(units.get(..end).unwrap_or_default())
}

/// Read a little endian number.
fn read_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    let number = bytes.get(offset..)?.first_chunk()?;
    Some(u32::from_le_bytes(*number))
}

#[cfg(test)]
mod test_file_list {
    use super::*;

    /// The header of a list.
    fn header(offset: u32, is_wide: bool) -> Vec<u8> {
        let mut bytes = offset.to_le_bytes().to_vec();
        bytes.extend([0; 12]);
        bytes.extend(u32::from(is_wide).to_le_bytes());
        bytes
    }

    /// A list with UTF-16 paths.
    fn wide_list(paths: &[&str]) -> Vec<u8> {
        let mut bytes = header(20, true);
        for path in paths {
            bytes.extend(path.encode_utf16().chain([0]).flat_map(u16::to_le_bytes));
        }
        bytes.extend([0, 0]);
        bytes
    }

    #[test]
    fn wide_paths_of_any_length_are_read() {
        let long = format!(r"C:\{}\file.txt", "directory\\".repeat(500));
        let paths = [r"C:\one file.txt", r"\\server\share\ä 日本 🎵.mp3", &long];
        let expected: Vec<_> = paths.iter().map(PathBuf::from).collect();
        assert_eq!(parse_file_list(&wide_list(&paths)).unwrap(), expected);
        let mut padded = wide_list(&paths);
        padded.extend([7; 31]);
        assert_eq!(parse_file_list(&padded).unwrap(), expected);
    }

    #[test]
    fn narrow_paths_are_read_when_every_code_page_agrees() {
        let list = |content: &[u8]| [header(20, false).as_slice(), content].concat();
        let paths = parse_file_list(&list(b"C:\\one\0D:\\two\0\0rest")).unwrap();
        assert_eq!(paths, [PathBuf::from(r"C:\one"), PathBuf::from(r"D:\two")]);
        parse_file_list(&list(b"C:\\\xe4\0\0")).unwrap_err();
    }

    #[test]
    fn an_empty_list_has_no_paths() {
        assert_eq!(parse_file_list(&wide_list(&[])).unwrap(), Vec::<PathBuf>::new());
    }

    #[test]
    fn broken_lists_are_refused() {
        let list = wide_list(&[r"C:\one"]);
        parse_file_list(&[]).unwrap_err();
        parse_file_list(&list[..19]).unwrap_err();
        // Neither the end of the last path nor the end of the list may be missing.
        parse_file_list(&list[..list.len() - 2]).unwrap_err();
        parse_file_list(&header(20, true)).unwrap_err();
        parse_file_list(&header(4, true)).unwrap_err();
        parse_file_list(&header(u32::MAX, true)).unwrap_err();
        let mut unpaired = header(20, true);
        unpaired.extend([0x00, 0xd8, 0, 0, 0, 0]);
        parse_file_list(&unpaired).unwrap_err();
    }

    #[test]
    fn only_a_cut_is_a_move() {
        let effect = |value: u32| parse_drop_effect(&value.to_le_bytes());
        assert_eq!(effect(2), Some(Operation::Move));
        // Explorer offers a copy together with a link.
        assert_eq!(effect(5), Some(Operation::Copy));
        assert_eq!(effect(3), Some(Operation::Copy));
        assert_eq!(effect(4), None);
        assert_eq!(effect(0), None);
        assert_eq!(parse_drop_effect(&[2, 0]), None);
    }
}

#[cfg(test)]
mod test_file_list_properties {
    use proptest::prelude::*;

    use super::*;

    proptest! {
        #[test]
        fn no_bytes_panic(bytes in proptest::collection::vec(any::<u8>(), 0..80), is_plausible: bool) {
            let mut bytes = bytes;
            if is_plausible && let Some(offset) = bytes.first_chunk_mut::<4>() {
                *offset = 20_u32.to_le_bytes();
            }
            if let Ok(paths) = parse_file_list(&bytes) {
                prop_assert!(paths.iter().all(|path| !path.as_os_str().is_empty()));
            }
            let _ = parse_drop_effect(&bytes);
        }
    }
}
