//! Fake command line tools for tests that run binaries with an isolated `PATH`.
//!
//! A fake tool is a POSIX shell script.
//! On Unix the script itself is the executable.
//! Windows only starts `.exe` files found on `PATH`,
//! so there the script sits next to a small launcher that runs it with the Git Bash shell.
//! The launcher is compiled once with `rustc` and cached in the system temporary directory.

use std::fs;
#[cfg(windows)]
use std::hash::{DefaultHasher, Hash, Hasher};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
#[cfg(windows)]
use std::process::Command;
#[cfg(windows)]
use std::sync::OnceLock;

/// Source of the Windows launcher, which follows a `SHELL` constant holding the shell path.
///
/// The launcher runs the script with its own name minus the `.exe` extension,
/// passing on the arguments and returning the exit code of the script.
#[cfg(windows)]
const LAUNCHER_SOURCE: &str = r#"
fn main() {
    let launcher = std::env::current_exe().expect("the launcher should know its own path");
    let script = launcher.with_extension("");
    let status = std::process::Command::new(SHELL)
        .arg(&script)
        .args(std::env::args_os().skip(1))
        .status()
        .unwrap_or_else(|error| panic!("{SHELL} could not run {}: {error}", script.display()));
    std::process::exit(status.code().unwrap_or(1));
}
"#;

/// Write a fake tool named `name` into `directory` that runs `script` with a POSIX shell.
///
/// Returns the path a `PATH` lookup finds, which is the script on Unix and the launcher on Windows.
/// The script gets the arguments, standard streams, and environment of the call, and its exit code is returned.
/// On Windows the script runs in Git Bash and gets paths with backslashes,
/// so patterns that match a path separator should accept both "/" and "\".
/// Writing the same name again replaces the script.
pub fn fake_tool(directory: &Path, name: &str, script: &str) -> PathBuf {
    fs::create_dir_all(directory).expect("fake tool directory should be created");
    let script_path = directory.join(name);
    fs::write(&script_path, script).expect("fake tool script should be written");
    #[cfg(unix)]
    {
        make_executable(&script_path);
        script_path
    }
    #[cfg(windows)]
    {
        let launcher = directory.join(format!("{name}.exe"));
        let built = windows_launcher();
        // Copy again when the file is missing or was replaced, for example by an unstartable tool.
        let is_current = fs::metadata(&launcher)
            .ok()
            .zip(fs::metadata(built).ok())
            .is_some_and(|(existing, expected)| existing.len() == expected.len());
        if !is_current {
            fs::copy(built, &launcher).expect("fake tool launcher should be copied");
        }
        launcher
    }
}

/// Write a tool named `name` into `directory` that a `PATH` lookup finds but that cannot be started.
pub fn unstartable_tool(directory: &Path, name: &str) -> PathBuf {
    fs::create_dir_all(directory).expect("fake tool directory should be created");
    #[cfg(unix)]
    {
        let path = directory.join(name);
        fs::write(&path, "#!/no-such-test-interpreter\n").expect("unstartable tool should be written");
        make_executable(&path);
        path
    }
    #[cfg(windows)]
    {
        let path = directory.join(format!("{name}.exe"));
        fs::write(&path, "not a Windows executable").expect("unstartable tool should be written");
        path
    }
}

/// Let the owner, group, and others run the file.
#[cfg(unix)]
fn make_executable(path: &Path) {
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("fake tool should be made executable");
}

/// The launcher built for this process, compiled on first use.
#[cfg(windows)]
fn windows_launcher() -> &'static Path {
    static LAUNCHER: OnceLock<PathBuf> = OnceLock::new();
    LAUNCHER.get_or_init(build_windows_launcher)
}

/// Compile the launcher for the Git Bash shell, or reuse one cached by an earlier test process.
///
/// Each process builds in its own directory and renames the result into the cache,
/// so test processes running in parallel never see a partly written launcher.
#[cfg(windows)]
fn build_windows_launcher() -> PathBuf {
    let shell = git_bash();
    let source = format!("const SHELL: &str = {:?};\n{LAUNCHER_SOURCE}", shell.to_string_lossy());
    let mut hasher = DefaultHasher::new();
    source.hash(&mut hasher);
    let cache = std::env::temp_dir()
        .join("cli-tools-fake-tool")
        .join(format!("{:016x}", hasher.finish()));
    let launcher = cache.join("launcher.exe");
    if launcher.is_file() {
        return launcher;
    }

    let build_directory = cache.join(format!("build-{}", std::process::id()));
    fs::create_dir_all(&build_directory).expect("launcher build directory should be created");
    let source_path = build_directory.join("launcher.rs");
    let output_path = build_directory.join("launcher.exe");
    fs::write(&source_path, source).expect("launcher source should be written");
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let output = Command::new(rustc)
        .args(["--edition", "2021", "-C", "opt-level=1", "-o"])
        .arg(&output_path)
        .arg(&source_path)
        .output()
        .expect("rustc should start to build the fake tool launcher");
    assert!(
        output.status.success(),
        "the fake tool launcher should compile:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    if let Err(error) = fs::rename(&output_path, &launcher) {
        assert!(launcher.is_file(), "the fake tool launcher should be cached: {error}");
    }
    let _ = fs::remove_dir_all(&build_directory);
    launcher
}

/// Path of the Git Bash shell that runs fake tool scripts on Windows.
///
/// Looks on `PATH` first, skipping the WSL `bash` in the Windows directory,
/// then next to `git`, then in the default Git for Windows install directory.
#[cfg(windows)]
fn git_bash() -> PathBuf {
    let on_path =
        crate::find_command("bash").filter(|path| !path.to_string_lossy().to_ascii_lowercase().contains(r"\windows\"));
    let next_to_git = || {
        crate::find_command("git").and_then(|git| {
            git.ancestors()
                .map(|directory| directory.join(r"usr\bin\bash.exe"))
                .find(|candidate| candidate.is_file())
        })
    };
    let default_install =
        || Some(PathBuf::from(r"C:\Program Files\Git\usr\bin\bash.exe")).filter(|candidate| candidate.is_file());
    on_path
        .or_else(next_to_git)
        .or_else(default_install)
        .expect("fake tools need Git Bash on Windows, install Git for Windows or put its bash on PATH")
}

#[cfg(test)]
mod test_fake_tool {
    use std::process::Command;

    use super::*;
    use crate::test_support::TempTree;

    #[test]
    fn a_fake_tool_runs_its_script_with_the_arguments_and_exit_code() {
        let tree = TempTree::new();
        let bin = tree.dir("bin");
        fake_tool(
            &bin,
            "greet",
            "#!/bin/sh\nprintf 'hello %s\\n' \"$1\" >&2\nprintf '%s\\n' \"$2\"\nexit 3\n",
        );

        let output = Command::new("greet")
            .args(["world", r"C:\path with spaces\file.mp4"])
            .env("PATH", &bin)
            .output()
            .expect("the fake tool should start");

        assert_eq!(output.status.code(), Some(3));
        assert_eq!(String::from_utf8_lossy(&output.stderr), "hello world\n");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "C:\\path with spaces\\file.mp4\n"
        );
    }

    #[test]
    fn a_fake_tool_is_found_on_the_path_and_can_be_replaced() {
        let tree = TempTree::new();
        let bin = tree.dir("bin");
        let tool = fake_tool(&bin, "probe", "#!/bin/sh\necho first\n");
        assert_eq!(crate::find_command_in("probe", bin.as_os_str()), Some(tool));

        fake_tool(&bin, "probe", "#!/bin/sh\necho second\n");
        let output = Command::new("probe")
            .env("PATH", &bin)
            .output()
            .expect("the fake tool should start");
        assert_eq!(String::from_utf8_lossy(&output.stdout), "second\n");
    }

    #[test]
    fn an_unstartable_tool_is_found_but_fails_to_start() {
        let tree = TempTree::new();
        let bin = tree.dir("bin");
        let tool = unstartable_tool(&bin, "broken");

        assert_eq!(crate::find_command_in("broken", bin.as_os_str()), Some(tool));
        assert!(Command::new("broken").env("PATH", &bin).output().is_err());
    }

    #[test]
    fn a_fake_tool_replaces_an_unstartable_one() {
        let tree = TempTree::new();
        let bin = tree.dir("bin");
        unstartable_tool(&bin, "tool");
        fake_tool(&bin, "tool", "#!/bin/sh\necho started\n");

        let output = Command::new("tool")
            .env("PATH", &bin)
            .output()
            .expect("the fake tool should start");
        assert_eq!(String::from_utf8_lossy(&output.stdout), "started\n");
    }
}
