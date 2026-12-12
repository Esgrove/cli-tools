//! Opening paths in the desktop's default application and showing them in the file manager.
//!
//! The commands are Explorer on Windows, `open` on macOS, and `xdg-open` elsewhere.
//! They start detached from the terminal with no standard streams,
//! so an interactive terminal view and the test harness stay clean,
//! and a background thread waits for each one so no finished process is left behind.

#[cfg(windows)]
use std::ffi::OsString;
use std::io;
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};

/// Open `path` with its default application.
///
/// # Errors
/// Returns an error if the opener command cannot be started.
pub fn open_path(path: &Path) -> io::Result<()> {
    spawn_detached(open_command(path))
}

/// Show `path` selected in the file manager, or its folder where the file manager cannot select it.
///
/// # Errors
/// Returns an error if the file manager command cannot be started.
pub fn reveal_path(path: &Path) -> io::Result<()> {
    spawn_detached(reveal_command(path))
}

/// The command that opens `path` with its default application.
fn open_command(path: &Path) -> Command {
    let program = if cfg!(windows) {
        "explorer"
    } else if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let mut command = Command::new(program);
    command.arg(path);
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
    use std::ffi::OsStr;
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
        let command = open_command(&path);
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
