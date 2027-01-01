//! Location of the shared user config file, and the check that keeps tests away from it.

use std::env;
use std::path::{Path, PathBuf};

/// Environment variable that overrides the user config file path.
///
/// An empty value disables reading a user config file altogether.
pub const CONFIG_PATH_ENV: &str = "CLI_TOOLS_CONFIG";

/// Base name of the shared user config file.
const PROJECT_NAME: &str = "cli-tools";

/// Return the path to the user config file.
///
/// Checks `CLI_TOOLS_CONFIG` first so tests and callers can point to a custom config file,
/// or disable config loading by setting it to an empty string.
/// During workspace tests, returns the sample fixture at `crates/common/tests/fixtures/sample_config.toml`.
/// Otherwise, returns `$HOME/.config/cli-tools.toml`.
///
/// Returns `None` if config loading is explicitly disabled or the home directory cannot be determined.
#[must_use]
pub fn config_path() -> Option<PathBuf> {
    if let Some(override_path) = env::var_os(CONFIG_PATH_ENV) {
        return (!override_path.is_empty()).then(|| PathBuf::from(override_path));
    }

    if cfg!(test) || current_process_is_workspace_test() {
        return Some(sample_config_fixture_path());
    }

    let home_dir = dirs::home_dir()?;
    Some(home_dir.join(".config").join(format!("{PROJECT_NAME}.toml")))
}

/// Return whether the current process is running inside a Cargo or nextest test in this workspace.
///
/// Programs that a test starts count too, since they inherit its environment.
/// Shared resources use this to keep the tests away from the files of the user.
#[must_use]
pub fn current_process_is_workspace_test() -> bool {
    let manifest_dir = env::var_os("CARGO_MANIFEST_DIR").map(PathBuf::from);
    let target_tmpdir = env::var_os("CARGO_TARGET_TMPDIR").map(PathBuf::from);
    let nextest_active = env::var_os("NEXTEST").is_some();
    let current_exe = env::current_exe().ok();
    is_workspace_test_context(
        manifest_dir.as_deref(),
        target_tmpdir.as_deref(),
        nextest_active,
        current_exe.as_deref(),
    )
}

/// Path to the sample config fixture used as the user config during tests.
fn sample_config_fixture_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("sample_config.toml")
}

/// Whether the directory is inside this cargo workspace, two levels above this crate's manifest directory.
fn is_inside_workspace(directory: &Path) -> bool {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .is_some_and(|workspace_root| directory.starts_with(workspace_root))
}

/// Return whether the supplied process metadata identifies a workspace test runner or child process.
///
/// Cargo sets `CARGO_MANIFEST_DIR` for both `cargo test` and `cargo run`,
/// so `cargo run` is excluded by also requiring `CARGO_TARGET_TMPDIR` (which Cargo sets for integration tests),
/// `NEXTEST`, or a hashed Cargo test executable path.
fn is_workspace_test_context(
    manifest_dir: Option<&Path>,
    target_tmpdir: Option<&Path>,
    nextest_active: bool,
    current_exe: Option<&Path>,
) -> bool {
    if !manifest_dir.is_some_and(is_inside_workspace) {
        return false;
    }
    if target_tmpdir.is_some() || nextest_active {
        return true;
    }
    current_exe.is_some_and(exe_is_cargo_test_binary)
}

/// Return whether an executable path looks like a Cargo test binary (`<name>-<16 hex chars>` in `deps` or `build`).
fn exe_is_cargo_test_binary(exe_path: &Path) -> bool {
    let Some(stem) = exe_path.file_stem().and_then(|value| value.to_str()) else {
        return false;
    };
    let has_cargo_hash = stem
        .rsplit_once('-')
        .is_some_and(|(_, hash)| hash.len() == 16 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()));
    if !has_cargo_hash {
        return false;
    }
    exe_path
        .components()
        .any(|component| matches!(component.as_os_str().to_str(), Some("deps" | "build")))
}

#[cfg(test)]
mod test_workspace_test_context {
    use super::*;

    #[test]
    fn workspace_test_context_excludes_cargo_run_binaries() {
        let workspace_manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
        let cargo_run_exe = Path::new("/tmp/target/debug/vstats");
        let deps_test_exe = Path::new("/tmp/target/debug/deps/cli_tools_db-0123456789abcdef");
        let build_test_exe = Path::new("/tmp/target/debug/build/cli-tools-db/out/cli_tools_db-0123456789abcdef");
        let external_manifest = Path::new("/tmp/external-crate");

        assert!(!is_workspace_test_context(
            Some(workspace_manifest),
            None,
            false,
            Some(cargo_run_exe),
        ));
        assert!(is_workspace_test_context(
            Some(workspace_manifest),
            None,
            false,
            Some(deps_test_exe),
        ));
        assert!(is_workspace_test_context(
            Some(workspace_manifest),
            None,
            false,
            Some(build_test_exe),
        ));
        assert!(is_workspace_test_context(
            Some(workspace_manifest),
            Some(Path::new("/tmp/target/tmp")),
            false,
            Some(cargo_run_exe),
        ));
        assert!(is_workspace_test_context(
            Some(workspace_manifest),
            None,
            true,
            Some(cargo_run_exe),
        ));
        assert!(!is_workspace_test_context(
            Some(external_manifest),
            Some(Path::new("/tmp/target/tmp")),
            true,
            Some(deps_test_exe),
        ));
        assert!(current_process_is_workspace_test());
    }
}
