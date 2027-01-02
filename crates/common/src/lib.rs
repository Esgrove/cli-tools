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
mod config_path;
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
#[cfg(feature = "transfer")]
mod power;
mod print;
mod prompt;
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
pub use config_path::{CONFIG_PATH_ENV, config_path, current_process_is_workspace_test};
pub use desktop::{open_path, open_url, reveal_path};
#[cfg(feature = "diff")]
pub use diff::{color_diff, diff_lines, show_diff};
pub use drive::{
    available_disk_space, is_definitively_missing, is_network_path, is_read_only_filesystem, is_unc_path,
    mount_root_is_available, nearest_existing_directory, try_available_disk_space, volume_mount_root,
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
    get_relative_path_from_current_working_directory, get_relative_path_or_filename, get_unique_path,
    get_unique_path_with_reservations, get_unique_path_with_reservations_from, has_name_windows_trims,
    insert_suffix_before_extension, into_nfc, is_directory_empty, is_hidden, is_hidden_path, is_system_directory,
    is_system_directory_path, lowercase_extension, move_to_trash, nearest_containing_root, os_str_to_string,
    path_to_file_extension_string, path_to_file_stem_string, path_to_filename_string, path_to_slash_string,
    path_to_string, path_to_string_relative, path_to_string_relative_to, relative_path_within, resolve_input_path,
    resolve_input_path_preserving_symlink, resolve_input_path_str, resolve_input_paths, resolve_output_path,
    resolve_required_input_path, resolve_required_input_path_str, should_skip_entry, should_skip_path, split_file_name,
    trash_or_delete, trash_or_delete_file, with_verbatim_prefix, without_verbatim_prefix,
};
#[cfg(windows)]
pub use physical_drive::mapped_share;
pub use physical_drive::{DriveId, PhysicalDrive, normalize_drive_name, physical_drive};
#[cfg(feature = "transfer")]
pub use power::PowerRequest;
pub use print::{
    ColorEnv, ColorStyle, colors_enabled_for_stderr, colors_enabled_for_stdout, init_colors, print_bold, print_cyan,
    print_dimmed, print_error, print_green, print_magenta, print_magenta_bold, print_note, print_red_bold,
    print_warning, print_yellow, print_yellow_bold,
};
pub use prompt::get_user_confirmation;
pub use unix_time::{system_time_to_unix_nanos, system_time_to_unix_seconds, unix_now_seconds};
pub use utils::{
    NameFilter, WalkOptions, collect_entries, command_exists, count_files, data_dir, data_file_path, detach_process,
    file_name_problem, find_command, find_command_in, glob_to_regex, leading_whitespace, normalize_extensions,
    original_end_for_lowercase_prefix, replace_control_characters, starts_with_ignore_case, strings_from,
    strip_ansi_codes, unique_in_order, windows_file_name_problem,
};

use std::sync::LazyLock;

use regex::Regex;

/// Shared regex to match video resolutions like 1080p, 2160p, or 1920x1080.
pub static RE_RESOLUTION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(\d{3,4}p|\d{3,4}x\d{3,4})\b").expect("Invalid resolution regex"));

/// Shared regex to match repeated filename separators.
pub static RE_REPEATED_SEPARATORS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[.\-_\s]{2,}").expect("Invalid repeated separators regex"));
