//! Running the binary of a tool in end to end tests, apart from the config, databases, and index of the user.

use std::ffi::OsStr;
use std::path::Path;
use std::process::{Command, Output, Stdio};

/// Build a command for the tool at `program` that keeps all of its state under `home`.
///
/// The run reads no user config, its output has no colour, and it gets no standard input.
/// The shared tool database is "cli-tools.redb" and the filefind index is "filefind.redb" in `home`.
/// The paths are set one by one, since Windows finds the config and data directories without `HOME`.
/// A test that needs another value sets it on the returned command.
pub fn isolated_command(program: impl AsRef<OsStr>, home: &Path) -> Command {
    let mut command = Command::new(program);
    command
        .env_remove("CARGO_MANIFEST_DIR")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_DATA_HOME")
        .env("HOME", home)
        .env("CLI_TOOLS_CONFIG", "")
        .env("CLI_TOOLS_DB", home.join("cli-tools.redb"))
        .env("FILEFIND_DB", home.join("filefind.redb"))
        .env("FILEFIND_CONFIG", home.join("filefind.toml"))
        .env("FILEFIND_LOG_DIR", home.join("logs"))
        .env("NO_COLOR", "1")
        .stdin(Stdio::null());
    command
}

/// Standard output of a finished process as text.
pub fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// Standard error of a finished process as text.
pub fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// Check that the process exited successfully, showing its output otherwise.
#[track_caller]
pub fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "the run should succeed, but ended with {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        stdout(output),
        stderr(output)
    );
}

#[cfg(test)]
mod test_cli {
    use std::collections::HashMap;
    use std::ffi::OsString;

    use super::*;
    use crate::test_support::{TempTree, fake_tool};

    #[test]
    fn an_isolated_command_keeps_its_state_under_the_home_directory() {
        let home = Path::new("home");
        let command = isolated_command("tool", home);
        let environment: HashMap<_, _> = command
            .get_envs()
            .map(|(name, value)| (name.to_string_lossy().into_owned(), value.map(OsString::from)))
            .collect();

        assert_eq!(environment["CLI_TOOLS_CONFIG"], Some(OsString::new()));
        assert_eq!(environment["CARGO_MANIFEST_DIR"], None);
        for name in [
            "HOME",
            "CLI_TOOLS_DB",
            "FILEFIND_DB",
            "FILEFIND_CONFIG",
            "FILEFIND_LOG_DIR",
        ] {
            let value = environment[name].as_ref().expect("the path should be set");
            assert!(Path::new(value).starts_with(home), "{name} is {}", value.display());
        }
    }

    #[test]
    fn the_output_of_a_run_is_read_as_text() {
        let tree = TempTree::new();
        let tool = fake_tool(&tree.dir("bin"), "tool", "#!/bin/sh\necho result\necho note >&2\n");

        let output = isolated_command(tool, &tree.dir("home")).output().unwrap();

        assert_success(&output);
        assert_eq!(stdout(&output), "result\n");
        assert_eq!(stderr(&output), "note\n");
    }

    #[test]
    #[should_panic(expected = "broken")]
    fn a_failed_run_panics_with_its_output() {
        let tree = TempTree::new();
        let tool = fake_tool(&tree.dir("bin"), "tool", "#!/bin/sh\necho broken >&2\nexit 2\n");
        assert_success(&isolated_command(tool, &tree.dir("home")).output().unwrap());
    }
}
