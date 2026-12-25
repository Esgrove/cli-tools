//! Metadata of a file that only Windows has: alternate data streams and the hidden, system, and archive attributes.
//!
//! A stream holds data next to the contents of a file, such as the `Zone.Identifier` of a downloaded file.
//! File systems without streams, such as FAT and many network shares, are detected by the error they return,
//! and copying the streams to them does nothing.

use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};

use windows_sys::Win32::Foundation::{
    ERROR_CALL_NOT_IMPLEMENTED, ERROR_HANDLE_EOF, ERROR_INVALID_FUNCTION, ERROR_INVALID_LEVEL, ERROR_INVALID_NAME,
    ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_ARCHIVE, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_SYSTEM, FindClose,
    FindFirstStreamW, FindNextStreamW, FindStreamInfoStandard, SetFileAttributesW, WIN32_FIND_STREAM_DATA,
};

use crate::with_verbatim_prefix;

/// Attributes that describe the file rather than how the file system stores it.
const COPIED_ATTRIBUTES: u32 =
    FILE_ATTRIBUTE_ARCHIVE | FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_READONLY | FILE_ATTRIBUTE_SYSTEM;

/// Name of the stream that holds the contents of a file.
const CONTENT_STREAM: &str = "::$DATA";

/// Copy the alternate data streams of `source` to `target`, when both file systems have streams.
///
/// # Errors
/// Returns an error if a stream cannot be read or written for another reason than missing support.
pub(super) fn copy_streams(source: &Path, target: &Path) -> io::Result<()> {
    for name in stream_names(source)? {
        let mut reader = fs::File::open(stream_path(source, &name))?;
        let mut writer = match fs::File::create(stream_path(target, &name)) {
            Ok(writer) => writer,
            Err(error) if is_unsupported(&error) => return Ok(()),
            Err(error) => return Err(error),
        };
        io::copy(&mut reader, &mut writer)?;
    }
    Ok(())
}

/// Give `target` the read-only, hidden, system, and archive attributes that `metadata` describes.
///
/// # Errors
/// Returns an error if the attributes cannot be read or set.
pub(super) fn copy_attributes(metadata: &fs::Metadata, target: &Path) -> io::Result<()> {
    let current = fs::symlink_metadata(target)?.file_attributes();
    let attributes = (current & !COPIED_ATTRIBUTES) | (metadata.file_attributes() & COPIED_ATTRIBUTES);
    if attributes == current {
        return Ok(());
    }
    let path = null_terminated(target);
    // SAFETY: The path is null terminated and outlives the call.
    #[expect(unsafe_code, reason = "the standard library only sets the read-only attribute")]
    let succeeded = unsafe { SetFileAttributesW(path.as_ptr(), attributes) } != 0;
    if succeeded {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Names of the alternate data streams of a file, such as `:Zone.Identifier:$DATA`.
fn stream_names(path: &Path) -> io::Result<Vec<OsString>> {
    let path = null_terminated(path);
    let mut data = WIN32_FIND_STREAM_DATA::default();
    // SAFETY: The path is null terminated, and the data matches the requested information level.
    #[expect(unsafe_code, reason = "the standard library cannot list streams")]
    let handle = unsafe { FindFirstStreamW(path.as_ptr(), FindStreamInfoStandard, (&raw mut data).cast(), 0) };
    if handle == INVALID_HANDLE_VALUE {
        let error = io::Error::last_os_error();
        return if is_unsupported(&error) || is_end(&error) {
            Ok(Vec::new())
        } else {
            Err(error)
        };
    }

    let mut names = Vec::new();
    let result = loop {
        let name = data.cStreamName.split(|unit| *unit == 0).next().unwrap_or_default();
        let name = OsString::from_wide(name);
        if name != CONTENT_STREAM {
            names.push(name);
        }
        // SAFETY: The handle comes from `FindFirstStreamW` above and is still open.
        #[expect(unsafe_code, reason = "the standard library cannot list streams")]
        let found = unsafe { FindNextStreamW(handle, (&raw mut data).cast()) } != 0;
        if !found {
            let error = io::Error::last_os_error();
            break if is_end(&error) { Ok(names) } else { Err(error) };
        }
    };
    // SAFETY: The handle comes from `FindFirstStreamW` above and is closed exactly once.
    #[expect(unsafe_code, reason = "the standard library cannot list streams")]
    unsafe {
        FindClose(handle);
    }
    result
}

/// Path that opens the stream `name` of `path`.
fn stream_path(path: &Path, name: &OsString) -> PathBuf {
    let mut stream = path.as_os_str().to_os_string();
    stream.push(name);
    PathBuf::from(stream)
}

/// Whether the error means that there are no more streams.
fn is_end(error: &io::Error) -> bool {
    has_code(error, &[ERROR_HANDLE_EOF])
}

/// Whether the error is one that file systems without streams return.
fn is_unsupported(error: &io::Error) -> bool {
    has_code(
        error,
        &[
            ERROR_CALL_NOT_IMPLEMENTED,
            ERROR_INVALID_FUNCTION,
            ERROR_INVALID_LEVEL,
            ERROR_INVALID_NAME,
            ERROR_INVALID_PARAMETER,
            ERROR_NOT_SUPPORTED,
        ],
    )
}

/// Whether the operating system error code of `error` is one of `codes`.
fn has_code(error: &io::Error, codes: &[u32]) -> bool {
    error
        .raw_os_error()
        .and_then(|code| u32::try_from(code).ok())
        .is_some_and(|code| codes.contains(&code))
}

/// The path in its verbatim form, which has no length limit, as a null terminated wide string.
fn null_terminated(path: &Path) -> Vec<u16> {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    with_verbatim_prefix(&absolute)
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

#[cfg(test)]
mod test_windows_metadata {
    use std::os::windows::fs::OpenOptionsExt;

    use super::*;
    use crate::test_support::TempTree;

    #[test]
    fn copies_every_stream_and_keeps_the_contents() {
        let tree = TempTree::new();
        let source = tree.file_with("source.txt", "content");
        let target = tree.file_with("target.txt", "target content");
        fs::write(stream_path(&source, &":Zone.Identifier".into()), "[ZoneTransfer]").unwrap();
        fs::write(stream_path(&source, &":notes".into()), "").unwrap();
        assert_eq!(stream_names(&source).unwrap().len(), 2);

        copy_streams(&source, &target).unwrap();

        assert_eq!(
            fs::read_to_string(stream_path(&target, &":Zone.Identifier".into())).unwrap(),
            "[ZoneTransfer]"
        );
        assert_eq!(stream_names(&target).unwrap(), stream_names(&source).unwrap());
        assert_eq!(tree.read("target.txt"), "target content");
    }

    #[test]
    fn a_file_without_streams_has_no_names() {
        let tree = TempTree::with_entries(&["file.txt", "directory/"]);
        assert_eq!(stream_names(&tree.join("file.txt")).unwrap(), Vec::<OsString>::new());
        assert_eq!(stream_names(&tree.join("directory")).unwrap(), Vec::<OsString>::new());
        assert_eq!(
            stream_names(&tree.join("missing.txt")).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
    }

    #[test]
    fn copies_the_attributes_and_leaves_the_others() {
        let tree = TempTree::new();
        let source = tree.join("hidden.txt");
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .attributes(FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM)
            .open(&source)
            .unwrap();
        let target = tree.file("target.txt");

        copy_attributes(&fs::metadata(&source).unwrap(), &target).unwrap();

        let attributes = fs::metadata(&target).unwrap().file_attributes();
        assert_eq!(
            attributes & COPIED_ATTRIBUTES,
            fs::metadata(&source).unwrap().file_attributes() & COPIED_ATTRIBUTES
        );
        assert_ne!(attributes & FILE_ATTRIBUTE_HIDDEN, 0);
        assert_ne!(attributes & FILE_ATTRIBUTE_SYSTEM, 0);
    }

    #[test]
    fn streams_are_found_below_a_path_longer_than_the_old_limit() {
        let tree = TempTree::new();
        let directory = format!("{}/{}", "a".repeat(150), "b".repeat(150));
        let source = tree.file_with(&format!("{directory}/file.txt"), "content");
        fs::write(stream_path(&source, &":notes".into()), "note").unwrap();
        assert_eq!(stream_names(&source).unwrap(), [OsString::from(":notes:$DATA")]);
    }

    /// Runs only when `CLI_TOOLS_TEST_FAT_VOLUME` names the root of a volume without streams.
    #[test]
    fn a_volume_without_streams_gets_only_the_contents() {
        let Some(volume) = std::env::var_os("CLI_TOOLS_TEST_FAT_VOLUME") else {
            return;
        };
        let tree = TempTree::new();
        let source = tree.file_with("source.txt", "content");
        fs::write(stream_path(&source, &":notes".into()), "note").unwrap();
        let directory = tempfile::Builder::new()
            .prefix("cli-tools-streams-")
            .tempdir_in(volume)
            .unwrap();
        let target = directory.path().join("target.txt");
        fs::write(&target, "content").unwrap();

        copy_streams(&source, &target).unwrap();

        assert_eq!(stream_names(&target).unwrap(), Vec::<OsString>::new());
        assert_eq!(fs::read_to_string(&target).unwrap(), "content");
    }
}
