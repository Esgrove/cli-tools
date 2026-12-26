//! Framed messages between local processes over named pipes on Windows and Unix domain sockets elsewhere.
//!
//! A message is its length as four big-endian bytes, followed by its contents.
//! [`write_message`] and [`read_message_with_limit`] work on any stream,
//! [`connect`] opens a connection, [`exchange`] runs one request on it with a timeout,
//! and [`IpcListener`] serves every client on its own thread.
//! What the messages hold is up to the programs that send them.

mod client;
mod server;

use std::io::{Read, Write};
use std::path::PathBuf;

use anyhow::{Context, Result};

pub use client::{connect, exchange};
pub use server::{IpcAccess, IpcListener, IpcListenerOptions, wake_listener};

/// Largest message that [`write_message`] sends and [`read_message`] accepts, in bytes (64 MiB).
pub const MAX_MESSAGE_SIZE: usize = 64 * 1024 * 1024;

/// A connection between two processes. References to it read and write, so it can be used without `&mut`.
#[cfg(windows)]
pub type IpcStream = std::fs::File;

/// A connection between two processes. References to it read and write, so it can be used without `&mut`.
#[cfg(not(windows))]
pub type IpcStream = std::os::unix::net::UnixStream;

/// Path of the pipe or socket `name` of `application`, unless the variable `override_variable` names another one.
///
/// On Windows it is a pipe with that name.
/// Elsewhere it is a socket file in a directory that only the user can open.
#[must_use]
pub fn ipc_path(override_variable: &str, application: &str, name: &str) -> PathBuf {
    std::env::var_os(override_variable)
        .filter(|value| !value.is_empty())
        .map_or_else(|| default_ipc_path(application, name), PathBuf::from)
}

/// Write a length-prefixed message to a writer.
///
/// The message is prefixed with a 4-byte big-endian length header followed by the raw message bytes.
///
/// # Examples
///
/// ```
/// use cli_tools_common::ipc::write_message;
///
/// let mut buffer = Vec::new();
/// write_message(&mut buffer, b"hello").expect("write should succeed");
/// assert_eq!(&buffer[..4], &5u32.to_be_bytes());
/// assert_eq!(&buffer[4..], b"hello");
/// ```
///
/// # Errors
///
/// Returns an error if the payload exceeds [`MAX_MESSAGE_SIZE`] or writing fails.
pub fn write_message<W: Write>(writer: &mut W, data: &[u8]) -> Result<()> {
    if data.len() > MAX_MESSAGE_SIZE {
        anyhow::bail!("Message too large to send: {} bytes", data.len());
    }
    let length = u32::try_from(data.len()).context("Message too large to send")?;
    writer.write_all(&length.to_be_bytes())?;
    writer.write_all(data)?;
    writer.flush()?;
    Ok(())
}

/// Read a length-prefixed message from a reader up to [`MAX_MESSAGE_SIZE`] bytes.
///
/// Reads a 4-byte big-endian length header followed by that many bytes of message data.
///
/// # Examples
///
/// ```
/// use cli_tools_common::ipc::{read_message, write_message};
/// use std::io::Cursor;
///
/// let mut buffer = Vec::new();
/// write_message(&mut buffer, b"hello").expect("write should succeed");
///
/// let mut cursor = Cursor::new(buffer);
/// let message = read_message(&mut cursor).expect("read should succeed");
/// assert_eq!(message, b"hello");
/// ```
///
/// # Errors
///
/// Returns an error if reading fails or the message exceeds [`MAX_MESSAGE_SIZE`].
pub fn read_message<R: Read>(reader: &mut R) -> Result<Vec<u8>> {
    read_message_with_limit(reader, MAX_MESSAGE_SIZE)
}

/// Read a length-prefixed message from a reader enforcing a caller-specified maximum byte length.
///
/// # Errors
///
/// Returns an error if reading fails or the declared frame length exceeds `max_size`.
pub fn read_message_with_limit<R: Read>(reader: &mut R, max_size: usize) -> Result<Vec<u8>> {
    let mut length_bytes = [0u8; 4];
    reader.read_exact(&mut length_bytes)?;
    let length = u32::from_be_bytes(length_bytes) as usize;

    if length > max_size {
        anyhow::bail!("Message too large: {length} bytes (max {max_size})");
    }

    let mut buffer = vec![0u8; length];
    reader.read_exact(&mut buffer)?;
    Ok(buffer)
}

/// Name of the pipe on Windows, which has no directories.
#[cfg(windows)]
fn default_ipc_path(_application: &str, name: &str) -> PathBuf {
    PathBuf::from(format!(r"\\.\pipe\{name}"))
}

/// Resolve a private per-user Unix domain socket path without falling back to a shared fixed `/tmp` socket.
#[cfg(not(windows))]
fn default_ipc_path(application: &str, name: &str) -> PathBuf {
    let base_dir = dirs::runtime_dir().or_else(dirs::cache_dir).unwrap_or_else(|| {
        let user = std::env::var("USER")
            .or_else(|_| std::env::var("LOGNAME"))
            .unwrap_or_else(|_| format!("pid-{}", std::process::id()));
        std::env::temp_dir().join(format!("{application}-{user}"))
    });
    base_dir.join(application).join(format!("{name}.sock"))
}

#[cfg(test)]
mod test_framing {
    use std::io::Cursor;

    use super::*;

    #[test]
    fn a_message_round_trips() {
        let mut cursor = Cursor::new(Vec::new());
        write_message(&mut cursor, b"test message data").unwrap();
        cursor.set_position(0);
        assert_eq!(read_message(&mut cursor).unwrap(), b"test message data");
    }

    #[test]
    fn an_empty_message_is_only_a_length() {
        let mut cursor = Cursor::new(Vec::new());
        write_message(&mut cursor, &[]).unwrap();
        assert_eq!(cursor.into_inner(), vec![0, 0, 0, 0]);
    }

    #[test]
    fn messages_are_read_in_sequence() {
        let mut buffer = Vec::new();
        for message in [b"one".as_slice(), b"", b"three"] {
            write_message(&mut buffer, message).unwrap();
        }
        let mut cursor = Cursor::new(buffer);
        for message in [b"one".as_slice(), b"", b"three"] {
            assert_eq!(read_message(&mut cursor).unwrap(), message);
        }
        read_message(&mut cursor).unwrap_err();
    }

    #[test]
    fn a_cut_length_or_message_is_an_error() {
        read_message(&mut Cursor::new(vec![0, 0])).unwrap_err();

        let mut short_buffer = 100u32.to_be_bytes().to_vec();
        short_buffer.extend_from_slice(&[0u8; 10]);
        read_message(&mut Cursor::new(short_buffer)).unwrap_err();
    }

    #[test]
    fn a_length_above_the_limit_is_refused_before_the_contents_are_read() {
        let message = |length: usize| Cursor::new(u32::try_from(length).unwrap().to_be_bytes().to_vec());
        let error = read_message_with_limit(&mut message(11), 10).unwrap_err().to_string();
        assert!(error.contains("too large"), "{error}");
        let error = read_message(&mut message(MAX_MESSAGE_SIZE + 1))
            .unwrap_err()
            .to_string();
        assert!(error.contains("too large"), "{error}");

        let mut exact = 10u32.to_be_bytes().to_vec();
        exact.extend_from_slice(&[7; 10]);
        assert_eq!(read_message_with_limit(&mut Cursor::new(exact), 10).unwrap(), [7; 10]);
    }

    #[test]
    fn a_message_above_the_limit_is_not_sent() {
        let mut buffer = Vec::new();
        write_message(&mut buffer, &vec![0; MAX_MESSAGE_SIZE + 1]).unwrap_err();
        assert_eq!(buffer, Vec::<u8>::new());
    }

    #[test]
    fn the_default_path_names_the_pipe_or_socket() {
        let path = ipc_path("CLI_TOOLS_TEST_UNSET_VARIABLE", "tool", "tool-queue");
        let path = path.to_string_lossy();
        if cfg!(windows) {
            assert_eq!(path, r"\\.\pipe\tool-queue");
        } else {
            assert!(path.ends_with("tool/tool-queue.sock"), "{path}");
        }
    }
}
