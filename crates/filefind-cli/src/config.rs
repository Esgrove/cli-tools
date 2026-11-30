//! CLI configuration.
//!
//! This module provides the `CliConfig` struct that combines user configuration with CLI arguments,
//! where CLI arguments take precedence.

use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::{Context, Result};
use regex::Regex;

use filefind_common::IndexScope;
use filefind_common::config::{OutputFormat, UserConfig};
use filefind_common::{build_path_mappings, resolve_unc_to_mapped_path};

use crate::hyperlink::Hyperlinker;
use crate::{Command, FileFindCli, OutputFormatArg, SortBy};

/// Combined configuration from user config and CLI arguments.
///
/// CLI arguments take precedence over user config.
pub struct CliConfig {
    /// Subcommand to execute
    pub command: Option<Command>,

    /// Search patterns
    pub patterns: Vec<String>,

    /// Match all patterns (AND) instead of any pattern (OR)
    pub match_all: bool,

    /// Use regex pattern for search
    pub regex: bool,

    /// Case-sensitive search
    pub case_sensitive: bool,

    /// Filter results to specific drives
    pub drives: Vec<String>,

    /// Only show files
    pub files_only: bool,

    /// Only show directories
    pub directories_only: bool,

    /// Maximum files to show per directory in grouped output
    pub files_per_dir: usize,

    /// Maximum number of results to show (0 for unlimited)
    pub max_results: usize,

    /// Enable colored output
    pub color: bool,

    /// Output format
    pub output_format: OutputFormat,

    /// Sort order for results
    pub sort_by: SortBy,

    /// Print verbose output
    pub verbose: bool,

    /// Path to the database
    pub database_path: PathBuf,

    /// Path mappings for display (UNC prefix → drive letter prefix).
    /// Applied to search results before printing.
    pub path_mappings: HashMap<String, String>,

    /// Shared root and exclusion policy from `[daemon]` used when reconciling moved files.
    pub index_scope: IndexScope,

    /// Destination directory for moving matching files.
    pub move_to: Option<PathBuf>,

    /// Force overwrite existing files at the move destination.
    pub force_overwrite: bool,

    /// Emits clickable terminal hyperlinks for result paths.
    pub hyperlinks: Hyperlinker,
}

impl CliConfig {
    /// Build a search config by loading the user config and merging it with CLI arguments.
    ///
    /// CLI arguments take precedence over user config values.
    ///
    /// # Errors
    /// Returns an error if regex mode is enabled and the pattern is invalid.
    pub fn from_args(args: FileFindCli) -> Result<Self> {
        Self::from_args_with_config(args, &UserConfig::load())
    }

    /// Build a search config by merging an explicit `user_config` with CLI arguments.
    ///
    /// CLI arguments take precedence over user config values.
    ///
    /// # Errors
    /// Returns an error if regex mode is enabled and the pattern is invalid.
    pub fn from_args_with_config(args: FileFindCli, user_config: &UserConfig) -> Result<Self> {
        // Trim patterns and filter empty strings
        let trimmed_patterns: Vec<String> = args
            .patterns
            .iter()
            .map(|pattern| pattern.trim().to_string())
            .filter(|pattern| !pattern.is_empty())
            .collect();

        // Expand patterns unless exact mode, regex mode, or AND mode is enabled
        // (pattern expansion doesn't make sense for AND mode where all patterns must match)
        let patterns = if args.exact || args.regex || args.all {
            trimmed_patterns
        } else {
            Self::expand_patterns(&trimmed_patterns)
        };

        // Validate regex patterns if regex mode is enabled
        if args.regex {
            for pattern in &patterns {
                Regex::new(pattern).with_context(|| format!("Invalid regex pattern: {pattern}"))?;
            }
        }

        // Determine the output format: CLI arg overrides user config
        // --list and --info flags are shortcuts for --output list/info
        let output_format = if args.list {
            OutputFormat::List
        } else if args.name {
            OutputFormat::Name
        } else if args.info {
            OutputFormat::Info
        } else {
            args.output.map_or(user_config.cli.format, OutputFormat::from)
        };

        // Case sensitivity: CLI arg overrides user config
        let case_sensitive = args.case || user_config.cli.case_sensitive;

        // Hyperlink mode: CLI arg overrides user config
        let hyperlink_mode = args.links.unwrap_or(user_config.cli.hyperlinks);

        let database_path = user_config.database_path();
        let path_mappings = build_path_mappings(&[], &user_config.daemon.path_mappings);
        let index_scope = IndexScope::from_daemon_config(&user_config.daemon);

        Ok(Self {
            command: args.command,
            patterns,
            match_all: args.all,
            regex: args.regex,
            case_sensitive,
            drives: args.drive,
            files_only: args.files,
            directories_only: args.dirs,
            files_per_dir: args.limit,
            max_results: user_config.cli.max_results,
            color: user_config.cli.color,
            output_format,
            sort_by: args.sort.unwrap_or(SortBy::Name),
            verbose: args.verbose,
            database_path,
            path_mappings,
            index_scope,
            move_to: args.move_to,
            force_overwrite: args.force,
            hyperlinks: Hyperlinker::new(hyperlink_mode, &user_config.cli.hyperlink_scheme),
        })
    }

    /// Apply path mappings to a path for display purposes.
    ///
    /// If the path matches a configured UNC prefix, returns the path with the mapped drive letter prefix.
    /// Otherwise returns the original path unchanged.
    pub fn display_path<'a>(&self, path: &'a str) -> std::borrow::Cow<'a, str> {
        if self.path_mappings.is_empty() {
            return std::borrow::Cow::Borrowed(path);
        }
        resolve_unc_to_mapped_path(path, &self.path_mappings)
            .map_or(std::borrow::Cow::Borrowed(path), std::borrow::Cow::Owned)
    }

    /// Expand patterns by adding variants for dot-separated and space-separated patterns.
    ///
    /// For individual patterns:
    /// - `some.name` becomes `["some.name", "some name", "somename"]`
    /// - `some name` becomes `["some name", "some.name", "somename"]`
    ///
    /// When multiple simple patterns are given (no dots, spaces, or globs),
    /// also adds combined forms:
    /// - `["some", "name"]` becomes `["some", "name", "somename", "some.name"]`
    ///
    /// This helps match different naming conventions (dots, spaces, or no separator).
    fn expand_patterns(patterns: &[String]) -> Vec<String> {
        let mut expanded = Vec::new();

        for pattern in patterns {
            expanded.push(pattern.clone());

            // Skip glob patterns with wildcards
            if pattern.contains('*') || pattern.contains('?') {
                continue;
            }

            // If pattern contains dots, add space-separated and no-separator variants
            if pattern.contains('.') {
                let space_variant = pattern.replace('.', " ");
                if !space_variant.is_empty() && space_variant != *pattern {
                    expanded.push(space_variant);
                }

                let empty_variant = pattern.replace('.', "");
                if !empty_variant.is_empty() && empty_variant != *pattern {
                    expanded.push(empty_variant);
                }
            }
            // If pattern contains spaces, add dot-separated and no-separator variants
            else if pattern.contains(' ') {
                let dot_variant = pattern.replace(' ', ".");
                if !dot_variant.is_empty() && dot_variant != *pattern {
                    expanded.push(dot_variant);
                }

                let empty_variant = pattern.replace(' ', "");
                if !empty_variant.is_empty() && empty_variant != *pattern {
                    expanded.push(empty_variant);
                }
            }
        }

        // When multiple simple patterns are given (no dots, spaces, or globs),
        // also add combined forms so e.g. "some name" also matches "somename" and "some.name"
        let simple_patterns: Vec<&str> = patterns
            .iter()
            .filter(|pattern| {
                !pattern.contains('*') && !pattern.contains('?') && !pattern.contains('.') && !pattern.contains(' ')
            })
            .map(String::as_str)
            .collect();

        if simple_patterns.len() > 1 {
            let concatenated: String = simple_patterns.concat();
            if !expanded.contains(&concatenated) {
                expanded.push(concatenated);
            }

            let dot_joined = simple_patterns.join(".");
            if !expanded.contains(&dot_joined) {
                expanded.push(dot_joined);
            }
        }

        expanded
    }
}

impl From<OutputFormatArg> for OutputFormat {
    fn from(value: OutputFormatArg) -> Self {
        match value {
            OutputFormatArg::List => Self::List,
            OutputFormatArg::Name => Self::Name,
            OutputFormatArg::Grouped => Self::Grouped,
            OutputFormatArg::Info => Self::Info,
        }
    }
}

#[cfg(test)]
mod tests {
    use filefind_common::config::HyperlinkMode;

    use super::*;
    use crate::FileFindCli;

    /// Helper to create Args with patterns for testing.
    fn args_with_patterns(patterns: Vec<&str>) -> FileFindCli {
        FileFindCli {
            command: None,
            patterns: patterns.into_iter().map(String::from).collect(),
            all: false,
            regex: false,
            case: false,
            drive: Vec::new(),
            files: false,
            dirs: false,
            limit: 20,
            output: None,
            list: false,
            name: false,
            sort: Some(SortBy::Name),
            links: Some(HyperlinkMode::Never),
            info: false,
            verbose: false,
            exact: false,
            move_to: None,
            force: false,
        }
    }

    #[test]
    fn test_expand_patterns_single_dot() {
        let patterns = vec!["some.name".to_string()];
        let expanded = CliConfig::expand_patterns(&patterns);
        assert_eq!(expanded, vec!["some.name", "some name", "somename"]);
    }

    #[test]
    fn test_expand_patterns_multiple_dots() {
        let patterns = vec!["some.name.here".to_string()];
        let expanded = CliConfig::expand_patterns(&patterns);
        assert_eq!(expanded, vec!["some.name.here", "some name here", "somenamehere"]);
    }

    #[test]
    fn test_expand_patterns_no_dots() {
        let patterns = vec!["somename".to_string()];
        let expanded = CliConfig::expand_patterns(&patterns);
        assert_eq!(expanded, vec!["somename"]);
    }

    #[test]
    fn test_expand_patterns_single_space() {
        let patterns = vec!["some name".to_string()];
        let expanded = CliConfig::expand_patterns(&patterns);
        assert_eq!(expanded, vec!["some name", "some.name", "somename"]);
    }

    #[test]
    fn test_expand_patterns_multiple_spaces() {
        let patterns = vec!["some name here".to_string()];
        let expanded = CliConfig::expand_patterns(&patterns);
        assert_eq!(expanded, vec!["some name here", "some.name.here", "somenamehere"]);
    }

    #[test]
    fn test_expand_patterns_glob_not_expanded() {
        let patterns = vec!["*.txt".to_string()];
        let expanded = CliConfig::expand_patterns(&patterns);
        assert_eq!(expanded, vec!["*.txt"]);
    }

    #[test]
    fn test_expand_patterns_question_mark_not_expanded() {
        let patterns = vec!["file?.txt".to_string()];
        let expanded = CliConfig::expand_patterns(&patterns);
        assert_eq!(expanded, vec!["file?.txt"]);
    }

    #[test]
    fn test_expand_patterns_multiple_patterns() {
        let patterns = vec!["some.name".to_string(), "other".to_string()];
        let expanded = CliConfig::expand_patterns(&patterns);
        assert_eq!(expanded, vec!["some.name", "some name", "somename", "other"]);
    }

    #[test]
    fn test_expand_patterns_only_dots_filtered() {
        let patterns = vec!["...".to_string()];
        let expanded = CliConfig::expand_patterns(&patterns);
        // Original is kept, space variant "   " is not empty so kept, empty variant "" is filtered
        assert_eq!(expanded, vec!["...", "   "]);
    }

    #[test]
    fn test_expand_patterns_empty_input() {
        let patterns: Vec<String> = Vec::new();
        let expanded = CliConfig::expand_patterns(&patterns);
        assert_eq!(expanded, [] as [std::string::String; 0]);
    }

    #[test]
    fn test_expand_patterns_combines_simple_patterns() {
        let patterns = vec!["some".to_string(), "name".to_string()];
        let expanded = CliConfig::expand_patterns(&patterns);
        assert_eq!(expanded, vec!["some", "name", "somename", "some.name"]);
    }

    #[test]
    fn test_expand_patterns_combines_three_simple_patterns() {
        let patterns = vec!["some".to_string(), "long".to_string(), "name".to_string()];
        let expanded = CliConfig::expand_patterns(&patterns);
        assert_eq!(expanded, vec!["some", "long", "name", "somelongname", "some.long.name"]);
    }

    #[test]
    fn test_expand_patterns_no_combine_with_glob() {
        let patterns = vec!["some".to_string(), "*.txt".to_string()];
        let expanded = CliConfig::expand_patterns(&patterns);
        // Only one simple pattern, so no combining
        assert_eq!(expanded, vec!["some", "*.txt"]);
    }

    #[test]
    fn test_expand_patterns_no_combine_single_simple() {
        let patterns = vec!["somename".to_string()];
        let expanded = CliConfig::expand_patterns(&patterns);
        assert_eq!(expanded, vec!["somename"]);
    }

    #[test]
    fn test_expand_patterns_combine_skips_dot_patterns() {
        // "some.name" has a dot so it's not simple; only "other" is simple (1 pattern = no combine)
        let patterns = vec!["some.name".to_string(), "other".to_string()];
        let expanded = CliConfig::expand_patterns(&patterns);
        assert_eq!(expanded, vec!["some.name", "some name", "somename", "other"]);
    }

    #[test]
    fn test_expand_patterns_combine_mixed_with_enough_simple() {
        // "some.name" is not simple, but "foo" and "bar" are -> combines foo+bar
        let patterns = vec!["some.name".to_string(), "foo".to_string(), "bar".to_string()];
        let expanded = CliConfig::expand_patterns(&patterns);
        assert_eq!(
            expanded,
            vec!["some.name", "some name", "somename", "foo", "bar", "foobar", "foo.bar"]
        );
    }

    #[test]
    fn test_expand_patterns_combine_ignores_space_and_glob_patterns() {
        // "some name" has a space (not simple), "*.log" is a glob (not simple),
        // only "config" is simple (1 pattern = no combine)
        let patterns = vec!["some name".to_string(), "config".to_string(), "*.log".to_string()];
        let expanded = CliConfig::expand_patterns(&patterns);
        assert_eq!(expanded, vec!["some name", "some.name", "somename", "config", "*.log"]);
    }

    #[test]
    fn test_from_args_trims_patterns() {
        let mut args = args_with_patterns(vec!["  some.name  ", "  other  "]);
        args.exact = true; // Use exact to see trimmed patterns without expansion
        let config = CliConfig::from_args_with_config(args, &UserConfig::default()).unwrap();
        assert_eq!(config.patterns, vec!["some.name", "other"]);
    }

    #[test]
    fn test_from_args_filters_empty_patterns() {
        let mut args = args_with_patterns(vec!["some.name", "", "  ", "other"]);
        args.exact = true;
        let config = CliConfig::from_args_with_config(args, &UserConfig::default()).unwrap();
        assert_eq!(config.patterns, vec!["some.name", "other"]);
    }

    #[test]
    fn test_from_args_exact_disables_expansion() {
        let mut args = args_with_patterns(vec!["some.name"]);
        args.exact = true;
        let config = CliConfig::from_args_with_config(args, &UserConfig::default()).unwrap();
        assert_eq!(config.patterns, vec!["some.name"]);
    }

    #[test]
    fn test_from_args_regex_disables_expansion() {
        let mut args = args_with_patterns(vec!["some.name"]);
        args.regex = true;
        let config = CliConfig::from_args_with_config(args, &UserConfig::default()).unwrap();
        assert_eq!(config.patterns, vec!["some.name"]);
    }

    #[test]
    fn test_from_args_expands_by_default() {
        let args = args_with_patterns(vec!["some.name"]);
        let config = CliConfig::from_args_with_config(args, &UserConfig::default()).unwrap();
        assert_eq!(config.patterns, vec!["some.name", "some name", "somename"]);
    }

    #[test]
    fn test_from_args_multiple_patterns_expanded() {
        let args = args_with_patterns(vec!["some.name", "test.file"]);
        let config = CliConfig::from_args_with_config(args, &UserConfig::default()).unwrap();
        assert_eq!(
            config.patterns,
            vec![
                "some.name",
                "some name",
                "somename",
                "test.file",
                "test file",
                "testfile"
            ]
        );
    }

    #[test]
    fn test_from_args_mixed_patterns() {
        let args = args_with_patterns(vec!["some.name", "plain", "*.txt"]);
        let config = CliConfig::from_args_with_config(args, &UserConfig::default()).unwrap();
        assert_eq!(
            config.patterns,
            vec!["some.name", "some name", "somename", "plain", "*.txt"]
        );
    }

    #[test]
    fn test_from_args_all_mode_disables_expansion() {
        let mut args = args_with_patterns(vec!["some.name", "test.file"]);
        args.all = true;
        let config = CliConfig::from_args_with_config(args, &UserConfig::default()).unwrap();
        // AND mode should not expand patterns
        assert_eq!(config.patterns, vec!["some.name", "test.file"]);
        assert!(config.match_all);
    }

    #[test]
    fn test_from_args_all_mode_single_pattern() {
        let mut args = args_with_patterns(vec!["config"]);
        args.all = true;
        let config = CliConfig::from_args_with_config(args, &UserConfig::default()).unwrap();
        assert_eq!(config.patterns, vec!["config"]);
        assert!(config.match_all);
    }

    #[test]
    fn test_from_args_all_mode_with_globs() {
        let mut args = args_with_patterns(vec!["*.txt", "*config*"]);
        args.all = true;
        let config = CliConfig::from_args_with_config(args, &UserConfig::default()).unwrap();
        assert_eq!(config.patterns, vec!["*.txt", "*config*"]);
        assert!(config.match_all);
    }

    #[test]
    fn test_from_args_all_mode_with_regex() {
        let mut args = args_with_patterns(vec![r"\d+", r"\.txt$"]);
        args.all = true;
        args.regex = true;
        let config = CliConfig::from_args_with_config(args, &UserConfig::default()).unwrap();
        assert_eq!(config.patterns, vec![r"\d+", r"\.txt$"]);
        assert!(config.match_all);
        assert!(config.regex);
    }

    #[test]
    fn test_from_args_all_mode_empty_patterns() {
        let mut args = args_with_patterns(vec![]);
        args.all = true;
        let config = CliConfig::from_args_with_config(args, &UserConfig::default()).unwrap();
        assert_eq!(config.patterns, [] as [std::string::String; 0]);
        assert!(config.match_all);
    }

    #[test]
    fn test_from_args_all_mode_trims_and_filters() {
        let mut args = args_with_patterns(vec!["  config  ", "", "  ", "json"]);
        args.all = true;
        let config = CliConfig::from_args_with_config(args, &UserConfig::default()).unwrap();
        // Should trim whitespace and filter empty patterns
        assert_eq!(config.patterns, vec!["config", "json"]);
        assert!(config.match_all);
    }

    #[test]
    fn test_from_args_all_mode_preserves_dot_patterns() {
        // In AND mode, dot patterns should NOT be expanded
        let mut args = args_with_patterns(vec!["some.config", "test.json"]);
        args.all = true;
        let config = CliConfig::from_args_with_config(args, &UserConfig::default()).unwrap();
        // Patterns should remain as-is, not expanded
        assert_eq!(config.patterns, vec!["some.config", "test.json"]);
    }

    #[test]
    fn test_from_args_all_mode_mixed_pattern_types() {
        // Mix of plain, glob, and dot-separated patterns
        let mut args = args_with_patterns(vec!["config", "*.json", "test.file"]);
        args.all = true;
        let config = CliConfig::from_args_with_config(args, &UserConfig::default()).unwrap();
        assert_eq!(config.patterns, vec!["config", "*.json", "test.file"]);
        assert!(config.match_all);
    }

    #[test]
    fn test_from_args_all_mode_with_case_sensitive() {
        let mut args = args_with_patterns(vec!["Config", "JSON"]);
        args.all = true;
        args.case = true;
        let config = CliConfig::from_args_with_config(args, &UserConfig::default()).unwrap();
        assert_eq!(config.patterns, vec!["Config", "JSON"]);
        assert!(config.match_all);
        assert!(config.case_sensitive);
    }

    #[test]
    fn test_from_args_default_is_or_mode() {
        let args = args_with_patterns(vec!["config", "json"]);
        let config = CliConfig::from_args_with_config(args, &UserConfig::default()).unwrap();
        assert!(!config.match_all); // Default should be OR mode (match_all = false)
    }

    #[test]
    fn test_from_args_all_mode_with_exact_flag() {
        // Both --all and --exact should disable expansion
        let mut args = args_with_patterns(vec!["some.name"]);
        args.all = true;
        args.exact = true;
        let config = CliConfig::from_args_with_config(args, &UserConfig::default()).unwrap();
        assert_eq!(config.patterns, vec!["some.name"]);
        assert!(config.match_all);
    }

    #[test]
    fn test_from_args_all_mode_many_patterns() {
        let mut args = args_with_patterns(vec!["a", "b", "c", "d", "e"]);
        args.all = true;
        let config = CliConfig::from_args_with_config(args, &UserConfig::default()).unwrap();
        assert_eq!(config.patterns, vec!["a", "b", "c", "d", "e"]);
        assert!(config.match_all);
    }

    #[test]
    fn test_from_args_regex_default_is_or_mode() {
        // Multiple regex patterns should use OR mode by default (match_all = false)
        let mut args = args_with_patterns(vec![r"\d+", r"\.txt$"]);
        args.regex = true;
        let config = CliConfig::from_args_with_config(args, &UserConfig::default()).unwrap();
        assert!(!config.match_all); // Should be OR mode by default
        assert!(config.regex);
        assert_eq!(config.patterns, vec![r"\d+", r"\.txt$"]);
    }

    #[test]
    fn test_from_args_regex_with_all_flag_is_and_mode() {
        // Regex patterns with --all flag should use AND mode
        let mut args = args_with_patterns(vec![r"\d+", r"\.txt$"]);
        args.regex = true;
        args.all = true;
        let config = CliConfig::from_args_with_config(args, &UserConfig::default()).unwrap();
        assert!(config.match_all); // Should be AND mode with --all
        assert!(config.regex);
        assert_eq!(config.patterns, vec![r"\d+", r"\.txt$"]);
    }

    #[test]
    fn test_from_args_regex_single_pattern_or_mode() {
        // Single regex pattern in OR mode
        let mut args = args_with_patterns(vec![r"test.*file"]);
        args.regex = true;
        let config = CliConfig::from_args_with_config(args, &UserConfig::default()).unwrap();
        assert!(!config.match_all);
        assert!(config.regex);
    }

    #[test]
    fn test_from_args_regex_single_pattern_and_mode() {
        // Single regex pattern in AND mode (--all flag)
        let mut args = args_with_patterns(vec![r"test.*file"]);
        args.regex = true;
        args.all = true;
        let config = CliConfig::from_args_with_config(args, &UserConfig::default()).unwrap();
        assert!(config.match_all);
        assert!(config.regex);
    }

    #[test]
    fn test_from_args_multiple_regex_patterns_no_expansion() {
        // Regex mode should not expand patterns regardless of dots
        let mut args = args_with_patterns(vec![r"some\.name", r"test\.file"]);
        args.regex = true;
        let config = CliConfig::from_args_with_config(args, &UserConfig::default()).unwrap();
        // Patterns should NOT be expanded in regex mode
        assert_eq!(config.patterns, vec![r"some\.name", r"test\.file"]);
        assert!(!config.match_all); // Default OR mode
    }

    #[test]
    fn test_from_args_regex_and_mode_no_expansion() {
        // Regex + AND mode should not expand patterns
        let mut args = args_with_patterns(vec![r"config\.json", r"settings"]);
        args.regex = true;
        args.all = true;
        let config = CliConfig::from_args_with_config(args, &UserConfig::default()).unwrap();
        assert_eq!(config.patterns, vec![r"config\.json", r"settings"]);
        assert!(config.match_all);
        assert!(config.regex);
    }

    // ── Hyperlinks ────────────────────────────────────────────────

    #[test]
    fn test_from_args_links_never_disables_hyperlinks() {
        let mut args = args_with_patterns(vec!["test"]);
        args.links = Some(HyperlinkMode::Never);
        let config = CliConfig::from_args_with_config(args, &UserConfig::default()).expect("Failed to build config");
        assert!(!config.hyperlinks.is_enabled());
    }

    #[test]
    fn test_from_args_links_always_enables_hyperlinks() {
        let mut args = args_with_patterns(vec!["test"]);
        args.links = Some(HyperlinkMode::Always);
        let config = CliConfig::from_args_with_config(args, &UserConfig::default()).expect("Failed to build config");
        assert!(config.hyperlinks.is_enabled());
    }

    // ── From<OutputFormatArg> for OutputFormat ────────────────────

    #[test]
    fn test_output_format_from_arg_list() {
        let format: OutputFormat = OutputFormatArg::List.into();
        assert_eq!(format, OutputFormat::List);
    }

    #[test]
    fn test_output_format_from_arg_name() {
        let format: OutputFormat = OutputFormatArg::Name.into();
        assert_eq!(format, OutputFormat::Name);
    }

    #[test]
    fn test_output_format_from_arg_grouped() {
        let format: OutputFormat = OutputFormatArg::Grouped.into();
        assert_eq!(format, OutputFormat::Grouped);
    }

    #[test]
    fn test_output_format_from_arg_info() {
        let format: OutputFormat = OutputFormatArg::Info.into();
        assert_eq!(format, OutputFormat::Info);
    }

    #[test]
    fn test_output_format_from_arg_all_variants() {
        let cases: Vec<(OutputFormatArg, OutputFormat)> = vec![
            (OutputFormatArg::List, OutputFormat::List),
            (OutputFormatArg::Name, OutputFormat::Name),
            (OutputFormatArg::Grouped, OutputFormat::Grouped),
            (OutputFormatArg::Info, OutputFormat::Info),
        ];
        for (arg, expected) in cases {
            let result: OutputFormat = arg.into();
            assert_eq!(
                result, expected,
                "OutputFormatArg::{arg:?} should convert to OutputFormat::{expected:?}"
            );
        }
    }
}

#[cfg(test)]
mod test_user_config_integration {
    use filefind_common::config::HyperlinkMode;

    use super::*;

    fn default_args(patterns: Vec<&str>) -> FileFindCli {
        FileFindCli {
            command: None,
            patterns: patterns.into_iter().map(String::from).collect(),
            all: false,
            regex: false,
            case: false,
            drive: Vec::new(),
            files: false,
            dirs: false,
            limit: 20,
            output: None,
            list: false,
            name: false,
            sort: Some(SortBy::Name),
            links: Some(HyperlinkMode::Never),
            info: false,
            verbose: false,
            exact: false,
            move_to: None,
            force: false,
        }
    }

    #[test]
    fn from_args_with_config_reads_cli_and_daemon_scope_settings() {
        let mut user_config = UserConfig::default();
        user_config.cli.max_results = 42;
        user_config.cli.color = false;
        user_config.cli.case_sensitive = true;
        user_config.daemon.paths = vec!["/data/indexed".to_string()];
        user_config.daemon.exclude = vec!["cache".to_string()];
        user_config.daemon.exclude_patterns = vec!["*.tmp".to_string()];

        let config = CliConfig::from_args_with_config(default_args(vec!["report"]), &user_config).unwrap();

        assert_eq!(config.max_results, 42);
        assert!(!config.color);
        assert!(config.case_sensitive);
        assert!(
            config
                .index_scope
                .is_included("/data/indexed/report.txt", Some("/data/indexed"))
        );
        assert!(!config.index_scope.is_included("/data/outside/report.txt", None));
        assert!(
            !config
                .index_scope
                .is_included("/data/indexed/cache/report.txt", Some("/data/indexed"))
        );
        assert!(
            !config
                .index_scope
                .is_included("/data/indexed/report.tmp", Some("/data/indexed"))
        );
    }

    #[test]
    fn default_user_config_sets_unlimited_results_and_color_enabled() {
        let config = CliConfig::from_args_with_config(default_args(vec!["report"]), &UserConfig::default()).unwrap();

        assert_eq!(config.max_results, 0);
        assert!(config.color);
        assert!(!config.case_sensitive);
    }
}
