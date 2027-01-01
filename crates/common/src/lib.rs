//! Shared helpers for the `cli-tools` binaries.
//!
//! This crate provides reusable path handling, text formatting, coloured printing, date parsing,
//! diff rendering (behind the `diff` feature), user config lookup,
//! and shell completion generation (behind the `completion` feature).

#![cfg_attr(test, allow(clippy::panic_in_result_fn))]

pub mod batch_rename;
#[cfg(feature = "completion")]
pub mod completion;
#[cfg(feature = "config")]
pub mod config;
pub mod date;
mod desktop;
#[cfg(feature = "diff")]
pub mod diff;
mod drive;
pub mod file_handling;
mod formatting;
#[cfg(feature = "ipc")]
pub mod ipc;
mod name_normalization;
mod paths;
mod physical_drive;
mod print;
pub mod simd;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
mod unix_time;
pub mod utils;

pub use batch_rename::{
    BatchRenameEntry, BatchRenameError, BatchRenameOutcome, BatchRenameStatus, BatchRenamer, StrandedFile,
};
#[cfg(feature = "completion")]
pub use completion::{CompletionArgs, generate_shell_completion};
#[cfg(feature = "config")]
pub use config::{load_user_config_section, load_user_config_section_at, parse_user_config_section};
pub use desktop::{open_path, open_url, reveal_path};
#[cfg(feature = "diff")]
pub use diff::{color_diff, diff_lines, show_diff};
pub use drive::{
    available_disk_space, is_definitively_missing, is_network_path, is_read_only_filesystem, is_unc_path,
    mount_root_is_available, try_available_disk_space, volume_mount_root,
};
pub use file_handling::{
    CopyOptions, CopyOutcome, CopyProgress, CopyVerifier, MoveResult, OverwritePolicy, PathChange, RegularFileIdentity,
    RenameOutcome, StagedCopy, StagedFile, TargetReservations, check_destination_parents, copy_dir_recursive,
    copy_dir_recursive_exclusive, copy_file_with_progress, copy_file_with_times, create_unique_sibling_directory,
    directory_is_case_sensitive, dispose_verified_regular_file, dispose_verified_regular_file_with, file_reference,
    is_case_only_change, move_file_by_copy, paths_refer_to_same_entry, paths_refer_to_same_file, remove_copied_source,
    remove_empty_directories, safe_move_file, safe_move_file_with_progress, safe_rename, stage_dir_copy,
    stage_file_copy, stage_file_copy_observed, unique_sibling_path, write_atomically,
};
pub use formatting::{
    MatchRange, assert_f64_eq, collapse_repeated_separators, colorize_bool, count_label, format_duration,
    format_duration_seconds, format_number, format_size, format_text_with_highlight, format_timestamp, parse_size,
    pluralize,
};
pub use name_normalization::{CODEC_PATTERNS, normalize_stem, normalize_stem_cow, strip_ignored_prefixes};
pub use paths::{
    FileNameParts, append_extension_to_path, get_normalized_dir_name, get_normalized_file_name_and_extension,
    get_unique_path, get_unique_path_with_reservations, get_unique_path_with_reservations_from, has_name_windows_trims,
    insert_suffix_before_extension, into_nfc, is_directory_empty, is_hidden, is_hidden_path, is_system_directory,
    is_system_directory_path, move_to_trash, resolve_input_path, resolve_input_path_preserving_symlink,
    resolve_input_path_str, resolve_output_path, resolve_required_input_path, resolve_required_input_path_str,
    should_skip_entry, should_skip_path, split_file_name, trash_or_delete, trash_or_delete_file, with_verbatim_prefix,
    without_verbatim_prefix,
};
#[cfg(feature = "async")]
pub use paths::{is_hidden_tokio, is_system_directory_tokio};
#[cfg(windows)]
pub use physical_drive::mapped_share;
pub use physical_drive::{DriveId, PhysicalDrive, normalize_drive_name, physical_drive};
pub use print::{
    ColorEnv, ColorStyle, colors_enabled_for_stderr, colors_enabled_for_stdout, init_colors, print_bold, print_cyan,
    print_dimmed, print_error, print_green, print_magenta, print_magenta_bold, print_note, print_red_bold,
    print_warning, print_yellow, print_yellow_bold,
};
pub use unix_time::{system_time_to_unix_nanos, system_time_to_unix_seconds, unix_now_seconds};
pub use utils::{
    NameFilter, WalkOptions, collect_entries, command_exists, count_files, data_dir, data_file_path, detach_process,
    file_name_problem, find_command, find_command_in, get_relative_path_from_current_working_directory,
    get_relative_path_or_filename, glob_to_regex, leading_whitespace, lowercase_extension, nearest_containing_root,
    normalize_extensions, original_end_for_lowercase_prefix, os_str_to_string, path_to_file_extension_string,
    path_to_file_stem_string, path_to_filename_string, path_to_slash_string, path_to_string, path_to_string_relative,
    path_to_string_relative_to, relative_path_within, resolve_input_paths, starts_with_ignore_case, strings_from,
    strip_ansi_codes, unique_in_order, windows_file_name_problem,
};

use std::env;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
#[cfg(feature = "async")]
use std::sync::Arc;
use std::sync::LazyLock;

use regex::Regex;
#[cfg(feature = "async")]
use tokio::sync::Semaphore;

/// Shared regex to match video resolutions like 1080p, 2160p, or 1920x1080.
pub static RE_RESOLUTION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(\d{3,4}p|\d{3,4}x\d{3,4})\b").expect("Invalid resolution regex"));

/// Shared regex to match repeated filename separators.
pub static RE_REPEATED_SEPARATORS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[.\-_\s]{2,}").expect("Invalid repeated separators regex"));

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

/// Prompt the user for confirmation with a yes or no question.
///
/// Returns `true` if the user answers "y" or "yes".
/// Returns `false` if the user answers anything else or if stdin reaches EOF.
/// The default value is used when the user presses Enter without input.
///
/// # Errors
/// Returns an error if reading from stdin fails.
pub fn get_user_confirmation(message: &str, default: bool) -> std::io::Result<bool> {
    let hint = if default { "[Y/n]" } else { "[y/N]" };
    print!("{message} {hint} ");
    io::stdout().flush()?;
    read_confirmation(io::stdin().lock(), default)
}

/// Create a semaphore for I/O-bound work.
///
/// Uses `num_cpus * 2` permits, which allows enough concurrency for I/O-bound tasks
/// (like running ffprobe) without overwhelming the system.
#[cfg(feature = "async")]
#[must_use]
pub fn create_semaphore_for_io_bound() -> Arc<Semaphore> {
    Arc::new(Semaphore::new(num_cpus::get_physical() * 2))
}

/// Read one answer from the reader and decide what it means.
///
/// End of input returns `false` so closed stdin never auto-confirms a prompt.
/// An empty line takes the default, "y" and "yes" are yes, and anything else is no.
/// Taking the reader as an argument keeps the decision testable.
fn read_confirmation(mut reader: impl io::BufRead, default: bool) -> std::io::Result<bool> {
    let mut input = String::new();
    if reader.read_line(&mut input)? == 0 {
        return Ok(false);
    }

    let trimmed = input.trim().to_lowercase();
    if trimmed.is_empty() {
        Ok(default)
    } else {
        Ok(trimmed == "y" || trimmed == "yes")
    }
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
mod resolve_path_tests {
    use super::*;
    use std::fs::File;
    use tempfile::tempdir;

    #[test]
    fn resolve_input_path_valid() {
        let dir = tempdir().unwrap();
        let path = dir.path();
        let resolved = resolve_input_path(Some(path));
        assert!(resolved.is_ok());
    }

    #[test]
    fn resolve_input_path_nonexistent() {
        let path = Path::new("nonexistent");
        let resolved = resolve_input_path(Some(path));
        assert!(resolved.is_err());
    }

    #[test]
    fn resolve_input_path_empty() {
        let path = Path::new("  \n");
        let resolved = resolve_input_path(Some(path));
        assert!(resolved.is_ok());
        assert_eq!(resolved.unwrap(), env::current_dir().unwrap());
    }

    #[test]
    fn resolve_input_path_default() {
        let resolved = resolve_input_path(None);
        assert!(resolved.is_ok());
        assert_eq!(resolved.unwrap(), env::current_dir().unwrap());
    }

    #[test]
    fn resolve_required_input_path_valid() {
        let dir = tempdir().unwrap();
        let path = dir.path();
        let resolved = resolve_required_input_path(path);
        assert!(resolved.is_ok());
    }

    #[test]
    fn resolve_required_input_path_nonexistent() {
        let path = Path::new("nonexistent");
        let resolved = resolve_required_input_path(path);
        assert!(resolved.is_err());
    }

    #[test]
    fn resolve_required_input_path_empty() {
        let path = Path::new("");
        let resolved = resolve_required_input_path(path);
        assert!(resolved.is_err());
        assert!(resolved.unwrap_err().to_string().contains("cannot be empty"));
    }

    #[test]
    fn resolve_required_input_path_whitespace() {
        let path = Path::new("  \n");
        let resolved = resolve_required_input_path(path);
        assert!(resolved.is_err());
        assert!(resolved.unwrap_err().to_string().contains("cannot be empty"));
    }

    #[test]
    fn resolve_output_path_with_file() {
        let input_dir = tempdir().unwrap();
        let output_dir = tempdir().unwrap();
        let output_string = output_dir.path().to_str().unwrap().to_string();

        let input_file = input_dir.path().join("input.txt");
        File::create(&input_file).unwrap();

        let output_path = resolve_output_path(Some(output_string.as_str()), &input_file);
        assert!(output_path.is_ok());
        assert_eq!(output_path.unwrap(), dunce::simplified(output_dir.path()));
    }

    #[test]
    fn resolve_output_path_default() {
        let dir = tempdir().unwrap();
        let output_path = resolve_output_path(None, dir.path());
        assert!(output_path.is_ok());
        assert_eq!(output_path.unwrap(), dunce::simplified(dir.path()));
    }
}

#[cfg(all(test, unix))]
mod test_resolve_non_utf8_path {
    use super::*;
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    #[test]
    fn missing_non_utf8_path_is_an_error_not_the_current_directory() {
        let path = Path::new(OsStr::from_bytes(b"/nonexistent-cli-tools-test/\xff\xfe"));

        let resolved = resolve_input_path(Some(path));

        assert!(resolved.is_err(), "resolved to {resolved:?}");
    }

    #[test]
    fn missing_non_utf8_required_path_reports_missing_path() {
        let path = Path::new(OsStr::from_bytes(b"/nonexistent-cli-tools-test/\xff\xfe"));

        let error = resolve_required_input_path(path).expect_err("should fail");

        assert!(error.to_string().contains("does not exist"), "{error}");
    }
}

#[cfg(test)]
mod system_directory_tests {
    use super::*;
    use std::fs::File;
    use tempfile::tempdir;
    use walkdir::WalkDir;

    #[test]
    #[cfg(unix)]
    fn is_system_directory_path_recycle_bin_unix() {
        let path = Path::new("/mnt/d/$RECYCLE.BIN");
        assert!(is_system_directory_path(path));
    }

    #[test]
    #[cfg(unix)]
    fn is_system_directory_path_recycle_bin_case_insensitive_unix() {
        let path = Path::new("/mnt/e/$Recycle.Bin");
        assert!(is_system_directory_path(path));
    }

    #[test]
    #[cfg(unix)]
    fn is_system_directory_path_system_volume_information_unix() {
        let path = Path::new("/mnt/c/System Volume Information");
        assert!(is_system_directory_path(path));
    }

    #[test]
    #[cfg(unix)]
    fn is_system_directory_path_normal_directory_unix() {
        let path = Path::new("/home/user/Documents");
        assert!(!is_system_directory_path(path));
    }

    #[test]
    #[cfg(unix)]
    fn is_system_directory_path_similar_name_unix() {
        // Without the $ prefix, this should NOT match $RECYCLE.BIN
        let path = Path::new("/mnt/c/RECYCLE.BIN");
        assert!(!is_system_directory_path(path));
    }

    #[test]
    #[cfg(windows)]
    fn is_system_directory_path_recycle_bin_windows() {
        let path = Path::new("D:\\$RECYCLE.BIN");
        assert!(is_system_directory_path(path));
    }

    #[test]
    #[cfg(windows)]
    fn is_system_directory_path_recycle_bin_case_insensitive_windows() {
        let path = Path::new("E:\\$Recycle.Bin");
        assert!(is_system_directory_path(path));
    }

    #[test]
    #[cfg(windows)]
    fn is_system_directory_path_system_volume_information_windows() {
        let path = Path::new("C:\\System Volume Information");
        assert!(is_system_directory_path(path));
    }

    #[test]
    #[cfg(windows)]
    fn is_system_directory_path_normal_directory_windows() {
        let path = Path::new("C:\\Users\\Documents");
        assert!(!is_system_directory_path(path));
    }

    #[test]
    #[cfg(windows)]
    fn is_system_directory_path_similar_name_windows() {
        // Without the $ prefix, this should NOT match $RECYCLE.BIN
        let path = Path::new("C:\\RECYCLE.BIN");
        assert!(!is_system_directory_path(path));
    }

    #[test]
    fn is_system_directory_walkdir() {
        let dir = tempdir().unwrap();
        let recycle_bin = dir.path().join("$RECYCLE.BIN");
        std::fs::create_dir(&recycle_bin).unwrap();

        for entry in WalkDir::new(dir.path()).min_depth(1) {
            let entry = entry.unwrap();
            if entry.file_name().to_string_lossy() == "$RECYCLE.BIN" {
                assert!(is_system_directory(&entry));
            }
        }
    }

    #[test]
    fn should_skip_entry_system_dir() {
        let dir = tempdir().unwrap();
        let recycle_bin = dir.path().join("$RECYCLE.BIN");
        std::fs::create_dir(&recycle_bin).unwrap();

        for entry in WalkDir::new(dir.path()).min_depth(1) {
            let entry = entry.unwrap();
            if entry.file_name().to_string_lossy() == "$RECYCLE.BIN" {
                assert!(should_skip_entry(&entry));
            }
        }
    }

    #[test]
    fn should_skip_entry_hidden_file() {
        let dir = tempdir().unwrap();
        let hidden = dir.path().join(".hidden");
        File::create(&hidden).unwrap();

        for entry in WalkDir::new(dir.path()).min_depth(1) {
            let entry = entry.unwrap();
            if entry.file_name().to_string_lossy() == ".hidden" {
                assert!(should_skip_entry(&entry));
            }
        }
    }

    #[test]
    fn should_skip_entry_normal_file() {
        let dir = tempdir().unwrap();
        let normal = dir.path().join("normal.txt");
        File::create(&normal).unwrap();

        for entry in WalkDir::new(dir.path()).min_depth(1) {
            let entry = entry.unwrap();
            if entry.file_name().to_string_lossy() == "normal.txt" {
                assert!(!should_skip_entry(&entry));
            }
        }
    }

    #[test]
    fn should_skip_entry_keeps_hidden_walk_root() {
        let dir = tempdir().expect("Failed to create temp dir");
        let hidden_root = dir.path().join(".hidden_root");
        let hidden_child = hidden_root.join(".hidden_child");
        std::fs::create_dir_all(&hidden_child).expect("Failed to create hidden directories");
        File::create(hidden_root.join("visible.txt")).expect("Failed to create file");

        let visited: Vec<PathBuf> = WalkDir::new(&hidden_root)
            .into_iter()
            .filter_entry(|entry| !should_skip_entry(entry))
            .map(|entry| entry.expect("Failed to read entry").into_path())
            .collect();

        assert!(visited.contains(&hidden_root));
        assert!(visited.contains(&hidden_root.join("visible.txt")));
        assert!(!visited.contains(&hidden_child));
    }

    #[test]
    fn is_system_directory_macos_spotlight() {
        let dir = tempdir().unwrap();
        let spotlight = dir.path().join(".Spotlight-V100");
        std::fs::create_dir(&spotlight).unwrap();

        for entry in WalkDir::new(dir.path()).min_depth(1) {
            let entry = entry.unwrap();
            if entry.file_name().to_string_lossy() == ".Spotlight-V100" {
                assert!(is_system_directory(&entry));
            }
        }
    }

    #[test]
    fn is_system_directory_macos_trashes() {
        let dir = tempdir().unwrap();
        let trashes = dir.path().join(".Trashes");
        std::fs::create_dir(&trashes).unwrap();

        for entry in WalkDir::new(dir.path()).min_depth(1) {
            let entry = entry.unwrap();
            if entry.file_name().to_string_lossy() == ".Trashes" {
                assert!(is_system_directory(&entry));
            }
        }
    }

    #[test]
    fn is_system_directory_linux_lost_found() {
        let dir = tempdir().unwrap();
        let lost_found = dir.path().join("lost+found");
        std::fs::create_dir(&lost_found).unwrap();

        for entry in WalkDir::new(dir.path()).min_depth(1) {
            let entry = entry.unwrap();
            if entry.file_name().to_string_lossy() == "lost+found" {
                assert!(is_system_directory(&entry));
            }
        }
    }

    #[test]
    fn is_system_directory_serato() {
        let dir = tempdir().unwrap();
        let serato = dir.path().join("_Serato_");
        std::fs::create_dir(&serato).unwrap();

        for entry in WalkDir::new(dir.path()).min_depth(1) {
            let entry = entry.unwrap();
            if entry.file_name().to_string_lossy() == "_Serato_" {
                assert!(is_system_directory(&entry));
            }
        }
    }

    #[test]
    fn is_system_directory_path_serato() {
        let path = Path::new("/music/_Serato_");
        assert!(is_system_directory_path(path));
    }

    #[test]
    fn should_skip_entry_serato() {
        let dir = tempdir().unwrap();
        let serato = dir.path().join("_Serato_");
        std::fs::create_dir(&serato).unwrap();

        for entry in WalkDir::new(dir.path()).min_depth(1) {
            let entry = entry.unwrap();
            if entry.file_name().to_string_lossy() == "_Serato_" {
                assert!(should_skip_entry(&entry));
            }
        }
    }

    #[test]
    fn is_system_directory_nas_recycle() {
        let dir = tempdir().unwrap();
        let recycle = dir.path().join("#recycle");
        std::fs::create_dir(&recycle).unwrap();

        for entry in WalkDir::new(dir.path()).min_depth(1) {
            let entry = entry.unwrap();
            if entry.file_name().to_string_lossy() == "#recycle" {
                assert!(is_system_directory(&entry));
            }
        }
    }

    #[test]
    fn is_system_directory_nas_recycle_mixed_case() {
        let dir = tempdir().unwrap();
        let recycle = dir.path().join("#Recycle");
        std::fs::create_dir(&recycle).unwrap();

        for entry in WalkDir::new(dir.path()).min_depth(1) {
            let entry = entry.unwrap();
            if entry.file_name().to_string_lossy() == "#Recycle" {
                assert!(is_system_directory(&entry));
            }
        }
    }

    #[test]
    fn is_system_directory_path_nas_recycle() {
        let path = Path::new("/volume1/share/#recycle");
        assert!(is_system_directory_path(path));
    }

    #[test]
    fn is_system_directory_path_nas_recycle_mixed_case() {
        let path = Path::new("/volume1/share/#Recycle");
        assert!(is_system_directory_path(path));
    }

    #[test]
    fn should_skip_entry_nas_recycle() {
        let dir = tempdir().unwrap();
        let recycle = dir.path().join("#recycle");
        std::fs::create_dir(&recycle).unwrap();

        for entry in WalkDir::new(dir.path()).min_depth(1) {
            let entry = entry.unwrap();
            if entry.file_name().to_string_lossy() == "#recycle" {
                assert!(should_skip_entry(&entry));
            }
        }
    }
}

#[cfg(test)]
mod repeated_separator_tests {
    use super::*;

    #[test]
    fn leaves_empty_string_empty() {
        assert_eq!(collapse_repeated_separators(""), "");
    }

    #[test]
    fn leaves_string_without_separators_unchanged() {
        assert_eq!(collapse_repeated_separators("MovieTitle2024"), "MovieTitle2024");
    }

    #[test]
    fn collapses_repeated_dots() {
        assert_eq!(collapse_repeated_separators("movie..title"), "movie.title");
        assert_eq!(collapse_repeated_separators("movie....title"), "movie.title");
    }

    #[test]
    fn collapses_repeated_hyphens() {
        assert_eq!(collapse_repeated_separators("movie--title"), "movie-title");
        assert_eq!(collapse_repeated_separators("movie----title"), "movie-title");
    }

    #[test]
    fn collapses_repeated_underscores() {
        assert_eq!(collapse_repeated_separators("movie__title"), "movie_title");
        assert_eq!(collapse_repeated_separators("movie____title"), "movie_title");
    }

    #[test]
    fn collapses_repeated_spaces() {
        assert_eq!(collapse_repeated_separators("movie  title"), "movie title");
        assert_eq!(collapse_repeated_separators("movie    title"), "movie title");
    }

    #[test]
    fn collapses_repeated_tabs_and_newlines() {
        assert_eq!(collapse_repeated_separators("movie\t\ttitle"), "movie\ttitle");
        assert_eq!(collapse_repeated_separators("movie\n\n\ntitle"), "movie\ntitle");
    }

    #[test]
    fn collapses_mixed_separator_sequence_to_first_separator() {
        assert_eq!(collapse_repeated_separators("movie.-_ title"), "movie.title");
        assert_eq!(collapse_repeated_separators("movie_-. title"), "movie_title");
        assert_eq!(collapse_repeated_separators("movie -_.title"), "movie title");
    }

    #[test]
    fn collapses_multiple_sequences_independently() {
        assert_eq!(
            collapse_repeated_separators("movie..title__2024--1080p"),
            "movie.title_2024-1080p"
        );
    }

    #[test]
    fn trims_separators_from_ends() {
        assert_eq!(collapse_repeated_separators("--movie.title__"), "movie.title");
        assert_eq!(collapse_repeated_separators("  movie.title  "), "movie.title");
        assert_eq!(collapse_repeated_separators("..movie.title.."), "movie.title");
    }

    #[test]
    fn all_separators_becomes_empty() {
        assert_eq!(collapse_repeated_separators("..."), "");
        assert_eq!(collapse_repeated_separators("---___   "), "");
    }

    #[test]
    fn preserves_single_inner_separators() {
        assert_eq!(
            collapse_repeated_separators("movie-title_part one.two"),
            "movie-title_part one.two"
        );
    }

    #[test]
    fn preserves_unicode_text() {
        assert_eq!(collapse_repeated_separators("Tähtien..Sota"), "Tähtien.Sota");
        assert_eq!(collapse_repeated_separators("映画__タイトル"), "映画_タイトル");
    }

    #[test]
    fn handles_realistic_codec_label_removal_leftovers() {
        assert_eq!(collapse_repeated_separators("Movie..Title..1080p"), "Movie.Title.1080p");
        assert_eq!(collapse_repeated_separators("Movie.Title."), "Movie.Title");
        assert_eq!(collapse_repeated_separators(".Movie.Title"), "Movie.Title");
    }
}

#[cfg(test)]
mod format_size_tests {
    use super::*;

    #[test]
    fn bytes_only() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(1), "1 B");
        assert_eq!(format_size(512), "512 B");
        assert_eq!(format_size(1023), "1023 B");
    }

    #[test]
    fn kilobytes() {
        assert_eq!(format_size(1024), "1.00 KB");
        assert_eq!(format_size(1536), "1.50 KB");
        assert_eq!(format_size(10240), "10.00 KB");
    }

    #[test]
    fn megabytes() {
        assert_eq!(format_size(1024 * 1024), "1.00 MB");
        assert_eq!(format_size(1024 * 1024 + 512 * 1024), "1.50 MB");
        assert_eq!(format_size(100 * 1024 * 1024), "100.00 MB");
    }

    #[test]
    fn gigabytes() {
        assert_eq!(format_size(1024 * 1024 * 1024), "1.00 GB");
        assert_eq!(format_size(2 * 1024 * 1024 * 1024), "2.00 GB");
    }

    #[test]
    fn terabytes() {
        assert_eq!(format_size(1024 * 1024 * 1024 * 1024), "1.00 TB");
        assert_eq!(format_size(2 * 1024 * 1024 * 1024 * 1024), "2.00 TB");
    }

    #[test]
    fn formats_bytes_below_one_kilobyte() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(1), "1 B");
        assert_eq!(format_size(512), "512 B");
        assert_eq!(format_size(1023), "1023 B");
    }

    #[test]
    fn formats_kilobytes() {
        assert_eq!(format_size(1024), "1.00 KB");
        assert_eq!(format_size(1536), "1.50 KB");
        assert_eq!(format_size(2048), "2.00 KB");
        assert_eq!(format_size(1024 * 1023), "1023.00 KB");
    }

    #[test]
    fn formats_megabytes() {
        assert_eq!(format_size(1_048_576), "1.00 MB");
        assert_eq!(format_size(1_572_864), "1.50 MB");
        assert_eq!(format_size(10_485_760), "10.00 MB");
        assert_eq!(format_size(104_857_600), "100.00 MB");
    }

    #[test]
    fn formats_gigabytes() {
        assert_eq!(format_size(1_073_741_824), "1.00 GB");
        assert_eq!(format_size(1_610_612_736), "1.50 GB");
        assert_eq!(format_size(10_737_418_240), "10.00 GB");
        assert_eq!(format_size(107_374_182_400), "100.00 GB");
    }

    #[test]
    fn formats_terabytes() {
        assert_eq!(format_size(1_099_511_627_776), "1.00 TB");
        assert_eq!(format_size(1_649_267_441_664), "1.50 TB");
        assert_eq!(format_size(10_995_116_277_760), "10.00 TB");
    }

    #[test]
    fn formats_petabyte_range_values_as_terabytes() {
        assert_eq!(format_size(1_125_899_906_842_624), "1024.00 TB");
        assert_eq!(format_size(u64::MAX), "16777216.00 TB");
    }

    #[test]
    fn formats_values_just_below_each_unit_boundary() {
        assert_eq!(format_size(1023), "1023 B");
        assert_eq!(format_size(1024 * 1024 - 1), "1024.00 KB");
        assert_eq!(format_size(1024 * 1024 * 1024 - 1), "1024.00 MB");
        assert_eq!(format_size(1024u64 * 1024 * 1024 * 1024 - 1), "1024.00 GB");
    }

    #[test]
    fn formats_two_decimal_places() {
        assert_eq!(format_size(1536), "1.50 KB");
        // 2047 / 1024 = 1.9990234375, which rounds to two decimals
        assert_eq!(format_size(2047), "2.00 KB");
    }
}

#[cfg(test)]
mod format_number_tests {
    use super::*;

    #[test]
    fn keeps_numbers_below_one_thousand() {
        assert_eq!(format_number(0), "0");
        assert_eq!(format_number(7), "7");
        assert_eq!(format_number(999), "999");
    }

    #[test]
    fn separates_thousands() {
        assert_eq!(format_number(1_000), "1,000");
        assert_eq!(format_number(12_345), "12,345");
        assert_eq!(format_number(123_456), "123,456");
        assert_eq!(format_number(1_234_567), "1,234,567");
    }

    #[test]
    fn formats_the_largest_value() {
        assert_eq!(format_number(u64::MAX), "18,446,744,073,709,551,615");
    }

    #[test]
    fn formats_zero() {
        assert_eq!(format_number(0), "0");
    }

    #[test]
    fn formats_small_numbers_without_separators() {
        assert_eq!(format_number(1), "1");
        assert_eq!(format_number(12), "12");
        assert_eq!(format_number(123), "123");
        assert_eq!(format_number(999), "999");
    }

    #[test]
    fn formats_thousands() {
        assert_eq!(format_number(1000), "1,000");
        assert_eq!(format_number(1234), "1,234");
        assert_eq!(format_number(12345), "12,345");
        assert_eq!(format_number(123_456), "123,456");
    }

    #[test]
    fn formats_millions() {
        assert_eq!(format_number(1_000_000), "1,000,000");
        assert_eq!(format_number(1_234_567), "1,234,567");
        assert_eq!(format_number(12_345_678), "12,345,678");
        assert_eq!(format_number(123_456_789), "123,456,789");
    }

    #[test]
    fn formats_billions() {
        assert_eq!(format_number(1_000_000_000), "1,000,000,000");
        assert_eq!(format_number(1_234_567_890), "1,234,567,890");
    }
}

#[cfg(test)]
mod format_duration_tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn seconds_only() {
        assert_eq!(format_duration(Duration::from_secs(0)), "0s");
        assert_eq!(format_duration(Duration::from_secs(1)), "1s");
        assert_eq!(format_duration(Duration::from_secs(59)), "59s");
    }

    #[test]
    fn minutes_and_seconds() {
        assert_eq!(format_duration(Duration::from_mins(1)), "1m 00s");
        assert_eq!(format_duration(Duration::from_secs(90)), "1m 30s");
        assert_eq!(format_duration(Duration::from_secs(3599)), "59m 59s");
    }

    #[test]
    fn hours_minutes_seconds() {
        assert_eq!(format_duration(Duration::from_hours(1)), "1h 00m 00s");
        assert_eq!(format_duration(Duration::from_secs(3661)), "1h 01m 01s");
        assert_eq!(format_duration(Duration::from_secs(7325)), "2h 02m 05s");
    }

    #[test]
    fn format_duration_seconds_basic() {
        assert_eq!(format_duration_seconds(0.0), "0.0s");
        assert_eq!(format_duration_seconds(1.5), "1.5s");
        assert_eq!(format_duration_seconds(59.9), "59.9s");
    }

    #[test]
    fn format_duration_seconds_minutes() {
        assert_eq!(format_duration_seconds(60.0), "1m 00s");
        assert_eq!(format_duration_seconds(90.0), "1m 30s");
    }

    #[test]
    fn format_duration_seconds_hours() {
        assert_eq!(format_duration_seconds(3600.0), "1h 00m 00s");
        assert_eq!(format_duration_seconds(3661.0), "1h 01m 01s");
    }

    #[test]
    fn format_duration_seconds_negative() {
        assert_eq!(format_duration_seconds(-10.0), "0.0s");
    }
}

#[cfg(test)]
mod path_utility_tests {
    use std::ffi::OsStr;

    use super::*;

    use std::fs::File;
    use tempfile::tempdir;

    #[test]
    fn append_extension_to_path_basic() {
        let path = Path::new("file.txt");
        let result = append_extension_to_path(path, "bak");
        assert_eq!(result, PathBuf::from("file.txt.bak"));
    }

    #[test]
    fn append_extension_to_path_no_extension() {
        let path = Path::new("README");
        let result = append_extension_to_path(path, "md");
        assert_eq!(result, PathBuf::from("README.md"));
    }

    #[test]
    fn append_extension_to_path_with_directory() {
        let path = Path::new("dir/subdir/file.txt");
        let result = append_extension_to_path(path, "backup");
        assert_eq!(result, PathBuf::from("dir/subdir/file.txt.backup"));
    }

    #[test]
    fn insert_suffix_before_extension_basic() {
        let path = Path::new("video.mp4");
        let result = insert_suffix_before_extension(path, ".x265");
        assert_eq!(result, PathBuf::from("video.x265.mp4"));
    }

    #[test]
    fn insert_suffix_before_extension_no_extension() {
        let path = Path::new("README");
        let result = insert_suffix_before_extension(path, ".backup");
        assert_eq!(result, PathBuf::from("README.backup"));
    }

    #[test]
    fn insert_suffix_before_extension_with_directory() {
        let path = Path::new("subdir/video.mp4");
        let result = insert_suffix_before_extension(path, ".converted");
        assert_eq!(result, PathBuf::from("subdir/video.converted.mp4"));
    }

    #[test]
    fn insert_suffix_before_extension_multiple_dots() {
        let path = Path::new("video.1080p.mp4");
        let result = insert_suffix_before_extension(path, ".x265");
        assert_eq!(result, PathBuf::from("video.1080p.x265.mp4"));
    }

    #[test]
    fn get_unique_path_no_conflict() {
        let dir = tempdir().unwrap();
        let result = get_unique_path(dir.path(), "test.txt", "test", "txt");
        assert_eq!(result, dir.path().join("test.txt"));
    }

    #[test]
    fn get_unique_path_with_conflict() {
        let dir = tempdir().unwrap();
        File::create(dir.path().join("test.txt")).unwrap();

        let result = get_unique_path(dir.path(), "test.txt", "test", "txt");
        assert_eq!(result, dir.path().join("test.1.txt"));
    }

    #[test]
    fn get_unique_path_multiple_conflicts() {
        let dir = tempdir().unwrap();
        File::create(dir.path().join("test.txt")).unwrap();
        File::create(dir.path().join("test.1.txt")).unwrap();
        File::create(dir.path().join("test.2.txt")).unwrap();

        let result = get_unique_path(dir.path(), "test.txt", "test", "txt");
        assert_eq!(result, dir.path().join("test.3.txt"));
    }

    #[test]
    fn get_unique_path_no_extension() {
        let dir = tempdir().unwrap();
        File::create(dir.path().join("README")).unwrap();

        let result = get_unique_path(dir.path(), "README", "README", "");
        assert_eq!(result, dir.path().join("README.1"));
    }

    #[test]
    fn paths_refer_to_same_file_for_same_path() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("test.txt");
        std::fs::write(&path, "content").unwrap();

        assert!(paths_refer_to_same_file(&path, &path));
    }

    #[test]
    fn paths_refer_to_same_file_for_equivalent_paths() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("test.txt");
        std::fs::write(&path, "content").unwrap();
        let equivalent = dir.path().join(".").join("test.txt");

        assert!(paths_refer_to_same_file(&path, &equivalent));
    }

    #[test]
    fn paths_refer_to_same_file_returns_false_for_different_paths() {
        let dir = tempdir().unwrap();
        let left = dir.path().join("left.txt");
        let right = dir.path().join("right.txt");
        std::fs::write(&left, "left").unwrap();
        std::fs::write(&right, "right").unwrap();

        assert!(!paths_refer_to_same_file(&left, &right));
    }

    #[test]
    fn get_normalized_file_name_and_extension_basic() {
        let path = Path::new("test/file.txt");
        let (stem, ext) = get_normalized_file_name_and_extension(path).unwrap();
        assert_eq!(stem, "file");
        assert_eq!(ext, "txt");
    }

    #[test]
    fn text_with_spaces_after_a_dot_is_not_an_extension() {
        for (name, stem, extension) in [
            ("Dr. Strangelove 1964", "Dr. Strangelove 1964", ""),
            ("Vol. 2 notes", "Vol. 2 notes", ""),
            ("Dr. Strangelove 1964.mkv", "Dr. Strangelove 1964", "mkv"),
            ("archive.tar.gz", "archive.tar", "gz"),
            (".gitignore", ".gitignore", ""),
            ("name.", "name", ""),
        ] {
            let parts = split_file_name(Path::new(name)).unwrap();
            assert_eq!(parts.stem, OsStr::new(stem));
            assert_eq!(parts.extension.unwrap_or_default(), OsStr::new(extension));
            assert_eq!(
                get_normalized_file_name_and_extension(Path::new(name)).unwrap(),
                (stem.to_string(), extension.to_string())
            );
        }
        assert!(split_file_name(Path::new("..")).is_none());
    }

    #[test]
    fn get_normalized_file_name_and_extension_no_extension() {
        let path = Path::new("README");
        let (stem, ext) = get_normalized_file_name_and_extension(path).unwrap();
        assert_eq!(stem, "README");
        assert_eq!(ext, "");
    }

    #[test]
    fn get_normalized_dir_name_basic() {
        let path = Path::new("parent/subdir");
        let name = get_normalized_dir_name(path).unwrap();
        assert_eq!(name, "subdir");
    }
}

#[cfg(test)]
mod directory_utility_tests {
    use super::*;
    use std::fs::File;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use tempfile::tempdir;

    #[test]
    fn is_directory_empty_true() {
        let dir = tempdir().unwrap();
        assert!(is_directory_empty(dir.path()));
    }

    #[test]
    fn is_directory_empty_with_file() {
        let dir = tempdir().unwrap();
        File::create(dir.path().join("file.txt")).unwrap();
        assert!(!is_directory_empty(dir.path()));
    }

    #[test]
    fn is_directory_empty_with_subdir() {
        let dir = tempdir().unwrap();
        std::fs::create_dir(dir.path().join("subdir")).unwrap();
        assert!(!is_directory_empty(dir.path()));
    }

    #[test]
    fn is_directory_empty_false_for_missing_path_and_regular_file() {
        let dir = tempdir().unwrap();
        let missing = dir.path().join("missing");
        let file_path = dir.path().join("file.txt");
        File::create(&file_path).unwrap();

        assert!(!is_directory_empty(&missing));
        assert!(!is_directory_empty(&file_path));
    }

    #[cfg(unix)]
    #[test]
    fn is_directory_empty_false_for_unreadable_non_empty_directory() {
        let dir = tempdir().unwrap();
        let locked = dir.path().join("locked");
        std::fs::create_dir(&locked).unwrap();
        File::create(locked.join("secret.txt")).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();

        let empty = is_directory_empty(&locked);

        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(!empty);
    }
}

#[cfg(test)]
mod colorize_bool_tests {
    use super::*;

    #[test]
    fn colorize_true() {
        let result = colorize_bool(true);
        assert!(result.to_string().contains("true"));
    }

    #[test]
    fn colorize_false() {
        let result = colorize_bool(false);
        assert!(result.to_string().contains("false"));
    }
}

#[cfg(test)]
mod assert_f64_eq_tests {
    use super::*;

    #[test]
    fn equal_values() {
        assert_f64_eq(1.0, 1.0);
        assert_f64_eq(0.0, 0.0);
        assert_f64_eq(-1.0, -1.0);
    }

    #[test]
    fn very_close_values() {
        assert_f64_eq(1.0, 1.0 + f64::EPSILON / 2.0);
    }

    #[test]
    #[should_panic(expected = "Values are not equal")]
    fn different_values() {
        assert_f64_eq(1.0, 2.0);
    }

    #[test]
    #[should_panic(expected = "Values are not equal")]
    fn close_values() {
        assert_f64_eq(1.0, 1.0 + f64::EPSILON + f64::EPSILON);
    }
}

#[cfg(test)]
mod hidden_file_tests {
    use super::*;
    use std::fs::File;
    use tempfile::tempdir;
    use walkdir::WalkDir;

    #[test]
    fn is_hidden_file() {
        let dir = tempdir().unwrap();
        let hidden_file_path = dir.path().join(".hidden");
        File::create(hidden_file_path).unwrap();

        let entry = WalkDir::new(dir.path())
            .into_iter()
            .filter_map(Result::ok)
            .find(|e| e.file_name().to_string_lossy().eq(".hidden"))
            .unwrap();

        assert!(is_hidden(&entry));
    }

    #[test]
    fn is_not_hidden_file() {
        let dir = tempdir().unwrap();
        let normal_file_path = dir.path().join("visible");
        File::create(normal_file_path).unwrap();

        let entry = WalkDir::new(dir.path())
            .into_iter()
            .filter_map(Result::ok)
            .find(|e| e.file_name().to_string_lossy().eq("visible"))
            .unwrap();

        assert!(!is_hidden(&entry));
    }

    #[test]
    fn is_hidden_directory() {
        let dir = tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".hidden_dir")).unwrap();

        let entry = WalkDir::new(dir.path())
            .into_iter()
            .filter_map(Result::ok)
            .find(|e| e.file_name().to_string_lossy().eq(".hidden_dir"))
            .unwrap();

        assert!(is_hidden(&entry));
    }
}

#[cfg(test)]
mod trash_or_delete_tests {
    use super::*;
    use std::fs::File;
    use tempfile::tempdir;

    #[test]
    fn deletes_local_file() {
        let dir = tempdir().unwrap();
        let file_path = dir.path().join("test_file.txt");
        File::create(&file_path).unwrap();

        assert!(file_path.exists());
        let mut trashed = Vec::new();
        paths::trash_or_delete_with(&file_path, |path| {
            trashed.push(path.to_path_buf());
            std::fs::remove_file(path)
        })
        .unwrap();
        assert_eq!(trashed.as_slice(), std::slice::from_ref(&file_path));
        assert!(!file_path.exists());
        let remaining: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
        assert!(
            remaining.is_empty(),
            "trashing a file must not leave extra files in the parent directory: {remaining:?}"
        );
    }

    #[test]
    fn deletes_local_directory_without_parent_side_effects() {
        let dir = tempdir().unwrap();
        let subdir = dir.path().join(".unwanted");
        std::fs::create_dir(&subdir).unwrap();
        File::create(subdir.join("junk.txt")).unwrap();

        let mut trashed = Vec::new();
        paths::trash_or_delete_with(&subdir, |path| {
            trashed.push(path.to_path_buf());
            std::fs::remove_dir_all(path)
        })
        .unwrap();
        assert_eq!(trashed.as_slice(), std::slice::from_ref(&subdir));
        assert!(!subdir.exists());
        let remaining: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
        assert!(
            remaining.is_empty(),
            "trashing a directory must not leave extra files in the parent directory: {remaining:?}"
        );
    }

    #[test]
    fn returns_error_for_nonexistent_file() {
        let dir = tempdir().unwrap();
        let file_path = dir.path().join("nonexistent.txt");

        let result = trash_or_delete(&file_path);
        assert!(result.is_err());
    }
}

#[cfg(test)]
mod additional_path_utility_tests {
    #[cfg(unix)]
    use std::ffi::OsStr;
    #[cfg(unix)]
    use std::os::unix::ffi::OsStrExt;

    use super::*;
    use tempfile::tempdir;

    #[test]
    fn get_unique_path_returns_original_when_no_conflict() {
        let dir = tempdir().unwrap();
        let result = get_unique_path(dir.path(), "newfile.txt", "newfile", "txt");
        assert_eq!(result, dir.path().join("newfile.txt"));
    }

    #[test]
    fn get_unique_path_increments_counter() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("file.txt"), "content").unwrap();

        let result = get_unique_path(dir.path(), "file.txt", "file", "txt");
        assert_eq!(result, dir.path().join("file.1.txt"));
    }

    #[test]
    fn get_unique_path_increments_multiple_times() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("file.txt"), "content").unwrap();
        std::fs::write(dir.path().join("file.1.txt"), "content").unwrap();
        std::fs::write(dir.path().join("file.2.txt"), "content").unwrap();

        let result = get_unique_path(dir.path(), "file.txt", "file", "txt");
        assert_eq!(result, dir.path().join("file.3.txt"));
    }

    #[test]
    fn get_unique_path_does_not_collide_with_dangling_symlink() {
        let dir = tempdir().unwrap();
        let dangling = dir.path().join("report.pdf");
        if !crate::test_support::create_symlink(&dir.path().join("missing.pdf"), &dangling) {
            return;
        }

        let result = get_unique_path(dir.path(), "report.pdf", "report", "pdf");
        assert_eq!(result, dir.path().join("report.1.pdf"));
    }

    #[cfg(unix)]
    #[test]
    fn insert_suffix_before_extension_preserves_non_utf8_bytes() {
        let path = Path::new(OsStr::from_bytes(b"dir/movie\xff.mp4"));
        let result = insert_suffix_before_extension(path, ".x265");
        assert_eq!(result.as_os_str().as_bytes(), b"dir/movie\xff.x265.mp4");
    }

    #[test]
    fn get_unique_path_handles_no_extension() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("file"), "content").unwrap();

        let result = get_unique_path(dir.path(), "file", "file", "");
        assert_eq!(result, dir.path().join("file.1"));
    }

    #[test]
    fn append_extension_preserves_directory() {
        let path = Path::new("/dir/subdir/file.txt");
        let result = append_extension_to_path(path, "bak");
        assert_eq!(result, PathBuf::from("/dir/subdir/file.txt.bak"));
    }

    #[test]
    fn insert_suffix_preserves_directory() {
        let path = Path::new("/dir/subdir/file.txt");
        let result = insert_suffix_before_extension(path, ".backup");
        assert_eq!(result, PathBuf::from("/dir/subdir/file.backup.txt"));
    }
}

#[cfg(test)]
mod text_highlight_tests {
    use super::*;

    #[test]
    fn match_range_extracts_selected_substring() {
        let range = MatchRange { start: 6, end: 11 };
        assert_eq!(range.extract_from("hello world"), Some("world"));
    }

    #[test]
    fn format_text_without_range_returns_original_text() {
        assert_eq!(format_text_with_highlight("hello world", None), "hello world");
    }

    #[test]
    fn format_text_with_range_preserves_prefix_match_and_suffix() {
        let formatted = format_text_with_highlight("before MATCH after", Some(MatchRange { start: 7, end: 12 }));

        assert!(formatted.starts_with("before "));
        assert!(formatted.contains("MATCH"));
        assert!(formatted.ends_with(" after"));
    }
}

#[cfg(test)]
mod additional_shared_helper_tests {
    use super::*;

    #[test]
    fn pluralization_handles_zero_one_and_many() {
        assert_eq!(pluralize(0, "file", "files"), "files");
        assert_eq!(pluralize(1, "file", "files"), "file");
        assert_eq!(pluralize(2, "file", "files"), "files");
        assert_eq!(count_label(0, "file", "files"), "0 files");
        assert_eq!(count_label(2, "file", "files"), "2 files");
    }

    #[test]
    fn resolve_output_path_defaults_to_input_file_parent() -> anyhow::Result<()> {
        let temp_directory = tempfile::TempDir::new()?;
        let input_file = temp_directory.path().join("input.txt");
        std::fs::write(&input_file, b"input")?;

        let output = resolve_output_path(None, &input_file)?;
        let whitespace_output = resolve_output_path(Some("  \n"), &input_file)?;

        assert_eq!(output, dunce::simplified(temp_directory.path()));
        assert_eq!(whitespace_output, output);
        Ok(())
    }

    #[test]
    fn missing_paths_do_not_refer_to_same_file() {
        let temp_directory = tempfile::TempDir::new().expect("should create temp directory");
        let missing_left = temp_directory.path().join("missing-left");
        let missing_right = temp_directory.path().join("missing-right");

        assert!(!paths_refer_to_same_file(&missing_left, &missing_right));
    }

    #[test]
    fn formats_valid_and_out_of_range_timestamps() {
        assert_ne!(format_timestamp(0), "unknown");
        assert_eq!(format_timestamp(i64::MAX), "unknown");
    }

    #[cfg(feature = "async")]
    #[test]
    fn io_semaphore_uses_twice_the_physical_cpu_count() {
        let semaphore = create_semaphore_for_io_bound();
        assert_eq!(semaphore.available_permits(), num_cpus::get_physical() * 2);
    }
}

#[cfg(all(test, feature = "async"))]
mod tokio_directory_entry_tests {
    use super::*;

    #[tokio::test]
    async fn identifies_hidden_visible_system_and_normal_entries() -> anyhow::Result<()> {
        let temp_directory = tempfile::TempDir::new()?;
        tokio::fs::write(temp_directory.path().join(".hidden"), b"hidden").await?;
        tokio::fs::write(temp_directory.path().join("visible.txt"), b"visible").await?;
        tokio::fs::create_dir(temp_directory.path().join("lost+found")).await?;
        tokio::fs::create_dir(temp_directory.path().join("ordinary")).await?;
        let mut entries = tokio::fs::read_dir(temp_directory.path()).await?;
        let mut hidden_found = false;
        let mut visible_found = false;
        let mut system_found = false;
        let mut ordinary_found = false;

        while let Some(entry) = entries.next_entry().await? {
            match entry.file_name().to_string_lossy().as_ref() {
                ".hidden" => hidden_found = is_hidden_tokio(&entry),
                "visible.txt" => visible_found = !is_hidden_tokio(&entry),
                "lost+found" => system_found = is_system_directory_tokio(&entry),
                "ordinary" => ordinary_found = !is_system_directory_tokio(&entry),
                _ => {}
            }
        }

        assert!(hidden_found);
        assert!(visible_found);
        assert!(system_found);
        assert!(ordinary_found);
        Ok(())
    }
}

#[cfg(test)]
mod test_read_confirmation {
    use super::*;

    #[test]
    fn an_empty_answer_takes_the_default() {
        assert!(read_confirmation(&b"\n"[..], true).expect("should read"));
        assert!(!read_confirmation(&b"\n"[..], false).expect("should read"));
        assert!(read_confirmation(&b"   \n"[..], true).expect("should read"));
    }

    #[test]
    fn yes_answers_are_accepted_in_any_case() {
        for answer in ["y\n", "Y\n", "yes\n", "YES\n", " Yes \n"] {
            assert!(
                read_confirmation(answer.as_bytes(), false).expect("should read"),
                "{answer:?} should mean yes"
            );
        }
    }

    #[test]
    fn anything_else_means_no_even_when_the_default_is_yes() {
        for answer in ["n\n", "no\n", "nope\n", "maybe\n", "1\n"] {
            assert!(
                !read_confirmation(answer.as_bytes(), true).expect("should read"),
                "{answer:?} should mean no"
            );
        }
    }

    #[test]
    fn a_closed_input_returns_false_regardless_of_default() {
        assert!(!read_confirmation(&b""[..], true).expect("should read"));
        assert!(!read_confirmation(&b""[..], false).expect("should read"));
    }
}

#[cfg(test)]
mod test_core_bugfixes {
    use super::*;
    use std::fs::File;
    use tempfile::tempdir;

    #[test]
    fn format_duration_seconds_rounds_boundary_and_rejects_non_finite() {
        assert_eq!(format_duration_seconds(59.96), "1m 00s");
        assert_eq!(format_duration_seconds(f64::INFINITY), "0.0s");
        assert_eq!(format_duration_seconds(f64::NAN), "0.0s");
    }

    #[test]
    fn available_disk_space_returns_positive_bytes_on_unix_and_windows() {
        let dir = tempdir().unwrap();
        let space = available_disk_space(dir.path());
        assert!(
            space.is_some_and(|bytes| bytes > 0),
            "expected disk space, got {space:?}"
        );

        let nested_missing = dir.path().join("missing_parent").join("file.mp4");
        let nested_space = available_disk_space(&nested_missing);
        assert!(
            nested_space.is_some_and(|bytes| bytes > 0),
            "expected disk space via existing ancestor, got {nested_space:?}"
        );
    }

    #[test]
    fn resolve_input_path_preserves_existing_path_with_surrounding_spaces() {
        let dir = tempdir().unwrap();
        let spaced = dir.path().join(" padded.txt ");
        File::create(&spaced).unwrap();

        let resolved = resolve_input_path(Some(&spaced)).expect("existing spaced file should resolve");
        assert_eq!(resolved, dunce::canonicalize(&spaced).unwrap());
    }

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

#[cfg(test)]
mod test_common_lib_mutation_gaps {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn is_hidden_path_and_should_skip_path_check_hidden_and_system_entries() {
        assert!(is_hidden_path(Path::new("/data/.git")));
        assert!(is_hidden_path(Path::new(".hidden")));
        assert!(!is_hidden_path(Path::new("/data/visible.txt")));
        assert!(!is_hidden_path(Path::new(".")));
        assert!(!is_hidden_path(Path::new("..")));

        assert!(should_skip_path(Path::new("/data/.hidden")));
        assert!(should_skip_path(Path::new("/data/#recycle")));
        assert!(!should_skip_path(Path::new("/data/normal")));
    }

    #[test]
    fn resolve_input_path_str_helpers_resolve_existing_paths() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("sample.txt");
        std::fs::write(&file, "x").unwrap();
        let path_str = file.to_string_lossy().into_owned();

        let resolved = resolve_input_path_str(Some(&path_str)).unwrap();
        let required = resolve_required_input_path_str(&path_str).unwrap();
        let canonical = dunce::canonicalize(&file).unwrap();
        assert_eq!(resolved, canonical);
        assert_eq!(required, canonical);
    }

    #[test]
    fn assert_f64_eq_scales_epsilon_for_large_magnitudes() {
        assert_f64_eq(1_000_000.0, 1_000_000.0 + 1e-11);
    }
}

#[cfg(test)]
mod test_parse_size {
    use super::*;

    #[test]
    fn parses_bare_bytes_and_decimal_units() {
        assert_eq!(parse_size("0").unwrap(), 0);
        assert_eq!(parse_size("512").unwrap(), 512);
        assert_eq!(parse_size("512B").unwrap(), 512);
        assert_eq!(parse_size(" 512 b ").unwrap(), 512);
        assert_eq!(parse_size("10KB").unwrap(), 10_000);
        assert_eq!(parse_size("10k").unwrap(), 10_000);
        assert_eq!(parse_size("10MB").unwrap(), 10_000_000);
        assert_eq!(parse_size("10m").unwrap(), 10_000_000);
        assert_eq!(parse_size("2GB").unwrap(), 2_000_000_000);
        assert_eq!(parse_size("2g").unwrap(), 2_000_000_000);
        assert_eq!(parse_size("3TB").unwrap(), 3_000_000_000_000);
        assert_eq!(parse_size("3t").unwrap(), 3_000_000_000_000);
    }

    #[test]
    fn parses_binary_units_case_insensitively() {
        assert_eq!(parse_size("1KiB").unwrap(), 1024);
        assert_eq!(parse_size("1 kib").unwrap(), 1024);
        assert_eq!(parse_size("2MiB").unwrap(), 2 * 1024 * 1024);
        assert_eq!(parse_size("4GiB").unwrap(), 4 * 1024 * 1024 * 1024);
        assert_eq!(parse_size("1TiB").unwrap(), 1024 * 1024 * 1024 * 1024);
    }

    #[test]
    fn parses_fractional_values_with_rounding() {
        assert_eq!(parse_size("1.5KB").unwrap(), 1_500);
        assert_eq!(parse_size("1.5 KiB").unwrap(), 1_536);
        assert_eq!(parse_size("1.5GiB").unwrap(), 1_610_612_736);
        assert_eq!(parse_size(".5KB").unwrap(), 500);
        assert_eq!(parse_size("2.0MB").unwrap(), 2_000_000);
        assert_eq!(parse_size("1.000000000000000000001GB").unwrap(), 1_000_000_000);
    }

    #[test]
    fn accepts_max_u64_bytes_and_rejects_overflow() {
        assert_eq!(parse_size(&u64::MAX.to_string()).unwrap(), u64::MAX);
        assert!(parse_size("18446744073709551616").is_err());
        assert!(parse_size("999999999TiB").is_err());
    }

    #[test]
    fn rejects_empty_negative_non_numeric_and_unknown_units() {
        for invalid in [
            "",
            "   ",
            "-10MB",
            "+10MB",
            "NaN",
            "inf",
            "MB",
            ".",
            "1.2.3MB",
            "10XB",
            "10 MB extra",
            "10_000",
        ] {
            assert!(parse_size(invalid).is_err(), "expected error for {invalid:?}");
        }
    }
}
