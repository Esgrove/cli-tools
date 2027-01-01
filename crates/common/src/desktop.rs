//! Opening paths and URLs in the desktop's default application and showing paths in the file manager.
//!
//! The commands are Explorer on Windows, `open` on macOS, and `xdg-open` elsewhere.
//! On Windows the shell opens a URL itself, without a command.
//! They start detached from the terminal with no standard streams,
//! so an interactive terminal view and the test harness stay clean,
//! and a background thread waits for each one so no finished process is left behind.

use std::ffi::OsStr;
#[cfg(windows)]
use std::ffi::OsString;
use std::io;
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};

#[cfg(windows)]
use windows_sys::Win32::UI::Shell::ShellExecuteW;
#[cfg(windows)]
use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

#[cfg(windows)]
use crate::utils::null_terminated;

/// Highest value `ShellExecuteW` returns for a failure.
#[cfg(windows)]
const SHELL_EXECUTE_ERROR_LIMIT: usize = 32;

/// Open `path` with its default application.
///
/// # Errors
/// Returns an error if the opener command cannot be started.
pub fn open_path(path: &Path) -> io::Result<()> {
    spawn_detached(open_command(path.as_os_str()))
}

/// Open `url` in the default browser.
///
/// # Errors
/// Returns an error if the opener command cannot be started.
#[cfg(not(windows))]
pub fn open_url(url: &str) -> io::Result<()> {
    spawn_detached(open_command(OsStr::new(url)))
}

/// Open `url` in the default browser.
///
/// The shell takes the URL as it is.
/// The `start` command of `cmd` would end the URL at "&" and flash a console window in a program without one.
///
/// # Errors
/// Returns an error if the shell finds no program for the URL or cannot start it.
#[cfg(windows)]
pub fn open_url(url: &str) -> io::Result<()> {
    open_url_with(url, shell_open)
}

/// Show `path` selected in the file manager, or its folder where the file manager cannot select it.
///
/// # Errors
/// Returns an error if the file manager command cannot be started.
pub fn reveal_path(path: &Path) -> io::Result<()> {
    spawn_detached(reveal_command(path))
}

/// The command that opens `target`, a path or a URL, with its default application.
fn open_command(target: &OsStr) -> Command {
    let program = if cfg!(windows) {
        "explorer"
    } else if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let mut command = Command::new(program);
    command.arg(target);
    command
}

/// The command that shows `path` in the file manager.
#[cfg(windows)]
fn reveal_command(path: &Path) -> Command {
    let mut command = Command::new("explorer");
    command.raw_arg(explorer_select_argument(path));
    command
}

/// The command that shows `path` in the file manager.
#[cfg(target_os = "macos")]
fn reveal_command(path: &Path) -> Command {
    let mut command = Command::new("open");
    command.arg("-R").arg(path);
    command
}

/// The command that shows `path` in the file manager.
#[cfg(not(any(windows, target_os = "macos")))]
fn reveal_command(path: &Path) -> Command {
    let target = if path.is_dir() {
        path
    } else {
        path.parent().unwrap_or(path)
    };
    let mut command = Command::new("xdg-open");
    command.arg(target);
    command
}

/// Build the Explorer argument that opens the folder of `path` with the entry selected.
///
/// The path alone is quoted, since Explorer does not find the path when the whole argument is in quotes.
/// A path cannot hold a quote on Windows, and a quoted path may hold spaces and commas.
#[cfg(windows)]
fn explorer_select_argument(path: &Path) -> OsString {
    // Explorer only reads backslash separators after the switch.
    let normalized: std::path::PathBuf = path.components().collect();
    let mut argument = OsString::from("/select,\"");
    argument.push(normalized);
    argument.push("\"");
    argument
}

/// Pass `url` to `open`, which returns the result code of the shell, and report a failure code as an error.
#[cfg(windows)]
fn open_url_with(url: &str, open: impl FnOnce(&[u16]) -> usize) -> io::Result<()> {
    let code = open(&null_terminated(url.encode_utf16()));
    if code <= SHELL_EXECUTE_ERROR_LIMIT {
        return Err(io::Error::other(format!("ShellExecuteW failed with code {code}")));
    }
    Ok(())
}

/// Open the null-terminated `target` with its default application and return the result code of the shell.
#[cfg(windows)]
fn shell_open(target: &[u16]) -> usize {
    let verb = null_terminated("open".encode_utf16());
    // SAFETY: Both strings are null-terminated UTF-16 buffers that outlive the call, and the unused ones are null.
    #[expect(unsafe_code, reason = "opening a URL through the Win32 shell API")]
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            target.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    result as usize
}

/// Start `command` without standard streams and reap it on a background thread.
fn spawn_detached(mut command: Command) -> io::Result<()> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    std::thread::spawn(move || child.wait());
    Ok(())
}

#[cfg(test)]
mod test_desktop_commands {
    use std::path::PathBuf;

    use super::*;

    fn arguments(command: &Command) -> Vec<&OsStr> {
        command.get_args().collect()
    }

    #[test]
    fn a_missing_program_is_an_error() {
        let command = Command::new("cli-tools-no-such-program-for-desktop-tests");
        assert!(spawn_detached(command).is_err());
    }

    #[test]
    fn opening_passes_the_path_as_one_argument() {
        let path = PathBuf::from("folder with spaces").join("movie & more.mp4");
        let command = open_command(path.as_os_str());
        assert_eq!(arguments(&command), [path.as_os_str()]);
        let expected = if cfg!(windows) {
            "explorer"
        } else if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        };
        assert_eq!(command.get_program(), expected);
    }

    #[test]
    fn a_url_with_an_ampersand_is_one_argument() {
        let url = "http://127.0.0.1:7878/search?query=movie&page=2";
        assert_eq!(arguments(&open_command(OsStr::new(url))), [OsStr::new(url)]);
    }

    #[cfg(windows)]
    #[test]
    fn a_url_with_an_ampersand_reaches_the_shell_whole() {
        let url = "http://127.0.0.1:7878/search?query=movie&page=2";
        let mut target = Vec::new();
        open_url_with(url, |text| {
            target = text.to_vec();
            SHELL_EXECUTE_ERROR_LIMIT + 1
        })
        .unwrap();
        assert_eq!(target.pop(), Some(0));
        assert_eq!(String::from_utf16(&target).unwrap(), url);
    }

    #[cfg(windows)]
    #[test]
    fn a_failure_code_of_the_shell_is_an_error() {
        let error = open_url_with("http://127.0.0.1", |_| SHELL_EXECUTE_ERROR_LIMIT).unwrap_err();
        assert!(error.to_string().contains("code 32"), "{error}");
    }

    #[cfg(windows)]
    #[test]
    fn revealing_selects_the_path_in_explorer() {
        let command = reveal_command(Path::new(r"C:\Videos\movie.mp4"));
        assert_eq!(command.get_program(), "explorer");
    }

    #[cfg(windows)]
    #[test]
    fn the_explorer_argument_quotes_only_the_path() {
        let cases = [
            (r"C:\Media\clip.mp4", r#"/select,"C:\Media\clip.mp4""#),
            (r"C:\My Files\a, b (1).txt", r#"/select,"C:\My Files\a, b (1).txt""#),
            (r"C:/Media/My Show/clip.mp4", r#"/select,"C:\Media\My Show\clip.mp4""#),
            (r"\\server\share\My Show", r#"/select,"\\server\share\My Show""#),
            (r"C:\Media\Show\", r#"/select,"C:\Media\Show""#),
            (r"C:\Videos\movie & more.mp4", r#"/select,"C:\Videos\movie & more.mp4""#),
        ];
        for (path, expected) in cases {
            assert_eq!(
                explorer_select_argument(Path::new(path)),
                OsString::from(expected),
                "{path}"
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn revealing_selects_the_path_in_finder() {
        let path = PathBuf::from("/Videos/movie.mp4");
        let command = reveal_command(&path);
        assert_eq!(command.get_program(), "open");
        assert_eq!(arguments(&command), [OsStr::new("-R"), path.as_os_str()]);
    }

    #[cfg(not(any(windows, target_os = "macos")))]
    #[test]
    fn revealing_opens_the_parent_folder_of_a_file() {
        let path = PathBuf::from("/videos/movie.mp4");
        let command = reveal_command(&path);
        assert_eq!(arguments(&command), [OsStr::new("/videos")]);
    }

    #[cfg(not(any(windows, target_os = "macos")))]
    #[test]
    fn revealing_a_directory_opens_it() {
        let directory = std::env::temp_dir();
        let command = reveal_command(&directory);
        assert_eq!(arguments(&command), [directory.as_os_str()]);
    }
}
