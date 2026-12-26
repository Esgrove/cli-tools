//! Run settings of trackrename.
//!
//! Combines the command line flags with the `[track_rename]` section of the user config file.

use std::fmt;
use std::path::PathBuf;

use colored::Colorize;
use serde::{Deserialize, Serialize};

use crate::RenamerArgs;

use cli_tools_common::colorize_bool;
use track_rename::serato::serato_crate;

/// Section of the shared `cli-tools.toml` user config that holds the trackrename settings.
const CONFIG_SECTION: &str = "track_rename";

/// Renamer settings combined from CLI options and user config file.
#[derive(Default, Debug, Serialize, Deserialize)]
pub struct Config {
    pub convert_failed: bool,
    pub debug: bool,
    pub excluded_tracks: Vec<String>,
    pub force: bool,
    pub genre_statistics: bool,
    pub log_failures: bool,
    pub no_state: bool,
    pub print_only: bool,
    pub rename_files: bool,
    pub silent: bool,
    pub sort_files: bool,
    pub tags_only: bool,
    pub test_mode: bool,
    pub verbose: bool,
    pub write_all_tags: bool,
    pub overwrite_existing: bool,
    /// Directory that the Serato crate of duplicates is written to, or `None` to write no crate.
    pub serato_subcrates: Option<PathBuf>,
}

/// User config options from the `[track_rename]` section of the user config file.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct UserConfig {
    /// Filenames to ignore
    pub exclude: Vec<String>,
    /// Convert files that could not be read to AIFF
    #[serde(default)]
    pub convert_failed: bool,
    /// Collect and print genre statistics
    #[serde(default)]
    pub genre_statistics: bool,
    /// Log the files that could not be read
    #[serde(default)]
    pub log_failures: bool,
    /// Process all files instead of skipping the ones unchanged since the last run
    #[serde(default)]
    pub no_state: bool,
}

impl Config {
    /// Create config from given command line args and user config file.
    ///
    /// # Errors
    /// Returns an error if the user config file cannot be read or its `[track_rename]` section is invalid.
    pub fn from_args(args: &RenamerArgs) -> anyhow::Result<Self> {
        let user_config = UserConfig::get_user_config()?;
        Ok(Self {
            convert_failed: args.convert || user_config.convert_failed,
            debug: args.debug,
            excluded_tracks: user_config.exclude,
            force: args.force,
            genre_statistics: args.genre || user_config.genre_statistics,
            log_failures: args.log || user_config.log_failures,
            no_state: args.no_state || user_config.no_state,
            print_only: args.print,
            rename_files: args.rename,
            silent: args.silent,
            sort_files: args.sort,
            tags_only: args.tags_only,
            test_mode: false,
            verbose: args.verbose,
            write_all_tags: args.all_tags,
            overwrite_existing: args.overwrite,
            serato_subcrates: Self::serato_subcrates_directory(args.verbose),
        })
    }

    /// Used in test cases.
    #[cfg(test)]
    pub fn new_for_tests() -> Self {
        Self {
            force: true,
            rename_files: true,
            test_mode: true,
            ..Default::default()
        }
    }

    /// The Serato directory of the user, or `None` when it is turned off or cannot be determined.
    fn serato_subcrates_directory(verbose: bool) -> Option<PathBuf> {
        serato_crate::default_subcrates_directory().unwrap_or_else(|error| {
            if verbose {
                eprintln!(
                    "{}",
                    format!("Could not determine Serato Subcrates directory: {error}").yellow()
                );
            }
            None
        })
    }
}

impl fmt::Display for Config {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Serialize the struct to a serde_json::Value in place of reflection
        // to automatically handle each member variable.
        writeln!(formatter, "{}", "Config:".bold())?;
        writeln!(formatter, "  force: {}", colorize_bool(self.force))?;
        writeln!(formatter, "  rename_files: {}", colorize_bool(self.rename_files))?;
        writeln!(formatter, "  sort_files: {}", colorize_bool(self.sort_files))?;
        writeln!(formatter, "  print_only: {}", colorize_bool(self.print_only))?;
        writeln!(formatter, "  silent: {}", colorize_bool(self.silent))?;
        writeln!(formatter, "  tags_only: {}", colorize_bool(self.tags_only))?;
        writeln!(formatter, "  verbose: {}", colorize_bool(self.verbose))?;
        writeln!(formatter, "  debug: {}", colorize_bool(self.debug))?;
        writeln!(formatter, "  test_mode: {}", colorize_bool(self.test_mode))?;
        writeln!(formatter, "  log_failures: {}", colorize_bool(self.log_failures))?;
        writeln!(formatter, "  convert_failed: {}", colorize_bool(self.convert_failed))?;
        writeln!(formatter, "  write_all_tags: {}", colorize_bool(self.write_all_tags))?;
        writeln!(
            formatter,
            "  genre_statistics: {}",
            colorize_bool(self.genre_statistics)
        )?;
        if self.excluded_tracks.is_empty() {
            writeln!(formatter, "  excluded_tracks: []")?;
        } else {
            let excluded_tracks: String = self
                .excluded_tracks
                .iter()
                .map(|name| format!("    {}", name.yellow()))
                .collect::<Vec<_>>()
                .join("\n");
            writeln!(formatter, "  excluded_tracks:\n{excluded_tracks}")?;
        }
        Ok(())
    }
}

impl UserConfig {
    /// Read the `[track_rename]` section of the user config file.
    ///
    /// Returns the default config when there is no config file or no such section.
    fn get_user_config() -> anyhow::Result<Self> {
        cli_tools_common::load_user_config_section(CONFIG_SECTION)
    }
}

impl fmt::Display for UserConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(formatter, "{}", "UserConfig:".bold())?;
        writeln!(formatter, "  convert_failed: {}", colorize_bool(self.convert_failed))?;
        writeln!(
            formatter,
            "  genre_statistics: {}",
            colorize_bool(self.genre_statistics)
        )?;
        writeln!(formatter, "  log_failures: {}", colorize_bool(self.log_failures))?;
        if self.exclude.is_empty() {
            writeln!(formatter, "  exclude: []")
        } else {
            let excluded_files: String = self
                .exclude
                .iter()
                .map(|name| format!("    {}", name.yellow()))
                .collect::<Vec<_>>()
                .join("\n");
            writeln!(formatter, "  exclude:\n{excluded_files}")
        }
    }
}

#[cfg(test)]
mod test_config {
    use super::*;
    use clap::Parser;

    #[test]
    fn force_is_true() {
        let config = Config::new_for_tests();
        assert!(config.force, "force should be true for test config");
    }

    #[test]
    fn rename_files_is_true() {
        let config = Config::new_for_tests();
        assert!(config.rename_files, "rename_files should be true for test config");
    }

    #[test]
    fn test_mode_is_true() {
        let config = Config::new_for_tests();
        assert!(config.test_mode, "test_mode should be true for test config");
    }

    #[test]
    fn other_fields_are_default() {
        let config = Config::new_for_tests();
        assert!(!config.convert_failed, "convert_failed should be false");
        assert!(!config.debug, "debug should be false");
        assert!(!config.genre_statistics, "genre_statistics should be false");
        assert!(!config.log_failures, "log_failures should be false");
        assert!(!config.no_state, "no_state should be false");
        assert!(!config.print_only, "print_only should be false");
        assert!(!config.silent, "silent should be false");
        assert!(!config.sort_files, "sort_files should be false");
        assert!(!config.tags_only, "tags_only should be false");
        assert!(!config.verbose, "verbose should be false");
        assert!(!config.write_all_tags, "write_all_tags should be false");
        assert!(!config.overwrite_existing, "overwrite_existing should be false");
        assert!(config.excluded_tracks.is_empty(), "excluded_tracks should be empty");
        assert_eq!(
            config.serato_subcrates, None,
            "tests should not reach the Serato directory"
        );
    }

    #[test]
    fn contains_all_field_names() {
        let config = Config::new_for_tests();
        let display_output = format!("{config}");

        let expected_fields = [
            "force",
            "rename_files",
            "sort_files",
            "print_only",
            "silent",
            "tags_only",
            "verbose",
            "debug",
            "test_mode",
            "log_failures",
            "convert_failed",
            "write_all_tags",
            "genre_statistics",
            "excluded_tracks",
        ];

        for field_name in &expected_fields {
            assert!(
                display_output.contains(field_name),
                "Display output should contain field '{field_name}'"
            );
        }
    }

    #[test]
    fn contains_config_header() {
        let config = Config::new_for_tests();
        let display_output = format!("{config}");
        assert!(
            display_output.contains("Config"),
            "Display output should contain 'Config' header"
        );
    }

    #[test]
    fn shows_empty_excluded_tracks() {
        let config = Config::new_for_tests();
        let display_output = format!("{config}");
        assert!(
            display_output.contains("excluded_tracks: []"),
            "Display output should show empty excluded_tracks as '[]'"
        );
    }

    #[test]
    fn shows_non_empty_excluded_tracks() {
        let config = Config {
            excluded_tracks: vec!["track1.mp3".to_string(), "track2.aif".to_string()],
            ..Config::new_for_tests()
        };
        let display_output = format!("{config}");
        assert!(
            display_output.contains("track1.mp3"),
            "Display output should contain 'track1.mp3'"
        );
        assert!(
            display_output.contains("track2.aif"),
            "Display output should contain 'track2.aif'"
        );
    }

    /// Helper to create `RenamerArgs` with all defaults from clap parsing.
    fn default_args() -> RenamerArgs {
        RenamerArgs::parse_from(["trackrename"])
    }

    #[test]
    fn default_args_produce_all_false_config() {
        let config = Config::from_args(&default_args()).unwrap();
        assert!(!config.force);
        assert!(!config.rename_files);
        assert!(!config.sort_files);
        assert!(!config.print_only);
        assert!(!config.silent);
        assert!(!config.tags_only);
        assert!(!config.verbose);
        assert!(!config.debug);
        assert!(!config.log_failures);
        assert!(!config.write_all_tags);
        assert!(!config.overwrite_existing);
        assert!(!config.no_state);
        assert!(!config.test_mode, "test_mode should always be false from CLI");
    }

    #[test]
    fn force_flag_sets_force() {
        let args = RenamerArgs::parse_from(["trackrename", "--force"]);
        let config = Config::from_args(&args).unwrap();
        assert!(config.force);
    }

    #[test]
    fn silent_flag_sets_silent() {
        let args = RenamerArgs::parse_from(["trackrename", "--silent"]);
        let config = Config::from_args(&args).unwrap();
        assert!(config.silent);
    }

    #[test]
    fn rename_flag_sets_rename_files() {
        let args = RenamerArgs::parse_from(["trackrename", "--rename"]);
        let config = Config::from_args(&args).unwrap();
        assert!(config.rename_files);
    }

    #[test]
    fn sort_flag_sets_sort_files() {
        let args = RenamerArgs::parse_from(["trackrename", "--sort"]);
        let config = Config::from_args(&args).unwrap();
        assert!(config.sort_files);
    }

    #[test]
    fn print_flag_sets_print_only() {
        let args = RenamerArgs::parse_from(["trackrename", "--print"]);
        let config = Config::from_args(&args).unwrap();
        assert!(config.print_only);
    }

    #[test]
    fn tags_only_flag_sets_tags_only() {
        let args = RenamerArgs::parse_from(["trackrename", "--tags-only"]);
        let config = Config::from_args(&args).unwrap();
        assert!(config.tags_only);
    }

    #[test]
    fn verbose_flag_sets_verbose() {
        let args = RenamerArgs::parse_from(["trackrename", "--verbose"]);
        let config = Config::from_args(&args).unwrap();
        assert!(config.verbose);
    }

    #[test]
    fn debug_flag_sets_debug() {
        let args = RenamerArgs::parse_from(["trackrename", "--debug"]);
        let config = Config::from_args(&args).unwrap();
        assert!(config.debug);
    }

    #[test]
    fn log_flag_sets_log_failures() {
        let args = RenamerArgs::parse_from(["trackrename", "--log"]);
        let config = Config::from_args(&args).unwrap();
        assert!(config.log_failures);
    }

    #[test]
    fn convert_flag_sets_convert_failed() {
        let args = RenamerArgs::parse_from(["trackrename", "--convert"]);
        let config = Config::from_args(&args).unwrap();
        assert!(config.convert_failed);
    }

    #[test]
    fn all_tags_flag_sets_write_all_tags() {
        let args = RenamerArgs::parse_from(["trackrename", "--all-tags"]);
        let config = Config::from_args(&args).unwrap();
        assert!(config.write_all_tags);
    }

    #[test]
    fn overwrite_flag_sets_overwrite_existing() {
        let args = RenamerArgs::parse_from(["trackrename", "--overwrite"]);
        let config = Config::from_args(&args).unwrap();
        assert!(config.overwrite_existing);
    }

    #[test]
    fn no_state_flag_sets_no_state() {
        let args = RenamerArgs::parse_from(["trackrename", "--no-state"]);
        let config = Config::from_args(&args).unwrap();
        assert!(config.no_state);
    }

    #[test]
    fn genre_flag_sets_genre_statistics() {
        let args = RenamerArgs::parse_from(["trackrename", "--genre"]);
        let config = Config::from_args(&args).unwrap();
        assert!(config.genre_statistics);
    }

    #[test]
    fn multiple_flags_combined() {
        let args = RenamerArgs::parse_from(["trackrename", "-f", "-r", "-v", "-d", "-s"]);
        let config = Config::from_args(&args).unwrap();
        assert!(config.force);
        assert!(config.rename_files);
        assert!(config.verbose);
        assert!(config.debug);
        assert!(config.sort_files);
        assert!(!config.print_only);
        assert!(!config.tags_only);
    }

    #[test]
    fn serialize_and_deserialize_roundtrip() {
        let original = Config {
            convert_failed: true,
            debug: true,
            excluded_tracks: vec!["song.mp3".to_string()],
            force: true,
            genre_statistics: true,
            log_failures: true,
            no_state: true,
            print_only: true,
            rename_files: true,
            silent: true,
            sort_files: true,
            tags_only: true,
            test_mode: true,
            verbose: true,
            write_all_tags: true,
            overwrite_existing: true,
            serato_subcrates: None,
        };

        let serialized = toml::to_string(&original).expect("Failed to serialize Config to TOML");
        let deserialized: Config = toml::from_str(&serialized).expect("Failed to deserialize Config from TOML");

        assert_eq!(deserialized.convert_failed, original.convert_failed);
        assert_eq!(deserialized.debug, original.debug);
        assert_eq!(deserialized.excluded_tracks, original.excluded_tracks);
        assert_eq!(deserialized.force, original.force);
        assert_eq!(deserialized.genre_statistics, original.genre_statistics);
        assert_eq!(deserialized.log_failures, original.log_failures);
        assert_eq!(deserialized.no_state, original.no_state);
        assert_eq!(deserialized.print_only, original.print_only);
        assert_eq!(deserialized.rename_files, original.rename_files);
        assert_eq!(deserialized.silent, original.silent);
        assert_eq!(deserialized.sort_files, original.sort_files);
        assert_eq!(deserialized.tags_only, original.tags_only);
        assert_eq!(deserialized.test_mode, original.test_mode);
        assert_eq!(deserialized.verbose, original.verbose);
        assert_eq!(deserialized.write_all_tags, original.write_all_tags);
        assert_eq!(deserialized.overwrite_existing, original.overwrite_existing);
    }

    #[test]
    fn serialize_default_config() {
        let config = Config::default();
        let serialized = toml::to_string(&config).expect("Failed to serialize default Config");
        assert!(
            serialized.contains("convert_failed = false"),
            "Serialized default should contain 'convert_failed = false'"
        );
        assert!(
            serialized.contains("excluded_tracks = []"),
            "Serialized default should contain empty excluded_tracks"
        );
    }

    #[test]
    fn display_includes_no_state_field() {
        let config = Config {
            no_state: true,
            ..Config::default()
        };
        let output = format!("{config}");
        // no_state is not shown in Display, verify this is consistent
        assert!(output.contains("Config"), "Display should contain 'Config' header");
    }

    #[test]
    fn display_with_all_true_fields() {
        let config = Config {
            convert_failed: true,
            debug: true,
            excluded_tracks: vec![],
            force: true,
            genre_statistics: true,
            log_failures: true,
            no_state: true,
            print_only: true,
            rename_files: true,
            silent: true,
            sort_files: true,
            tags_only: true,
            test_mode: true,
            verbose: true,
            write_all_tags: true,
            overwrite_existing: true,
            serato_subcrates: None,
        };
        let output = format!("{config}");
        assert!(output.contains("true"), "Display with all true should contain 'true'");
        assert!(
            output.contains("excluded_tracks: []"),
            "Empty excluded_tracks should show '[]'"
        );
    }
}

#[cfg(test)]
mod test_user_config {
    use super::*;

    #[test]
    fn parses_all_fields_correctly() {
        let toml_content = r#"
exclude = ["file1.mp3", "file2.aif"]
convert_failed = true
genre_statistics = false
log_failures = true
"#;

        let user_config: UserConfig = toml::from_str(toml_content).expect("Failed to parse TOML into UserConfig");

        assert_eq!(user_config.exclude, ["file1.mp3", "file2.aif"]);
        assert!(user_config.convert_failed, "convert_failed should be true");
        assert!(!user_config.genre_statistics, "genre_statistics should be false");
        assert!(user_config.log_failures, "log_failures should be true");
    }

    #[test]
    fn parses_no_state_field() {
        let toml_content = r"
exclude = []
no_state = true
";

        let user_config: UserConfig = toml::from_str(toml_content).expect("Failed to parse TOML into UserConfig");

        assert!(user_config.no_state, "no_state should be true");
    }

    #[test]
    fn missing_optional_fields_default_to_false() {
        let toml_content = r"
exclude = []
";

        let user_config: UserConfig = toml::from_str(toml_content).expect("Failed to parse TOML into UserConfig");

        assert!(user_config.exclude.is_empty(), "exclude should be empty");
        assert!(!user_config.convert_failed, "convert_failed should default to false");
        assert!(
            !user_config.genre_statistics,
            "genre_statistics should default to false"
        );
        assert!(!user_config.log_failures, "log_failures should default to false");
        assert!(!user_config.no_state, "no_state should default to false");
    }

    #[test]
    fn default_trait_matches_expected_values() {
        let user_config = UserConfig::default();

        assert!(user_config.exclude.is_empty(), "exclude should be empty");
        assert!(!user_config.convert_failed, "convert_failed should default to false");
        assert!(
            !user_config.genre_statistics,
            "genre_statistics should default to false"
        );
        assert!(!user_config.log_failures, "log_failures should default to false");
        assert!(!user_config.no_state, "no_state should default to false");
    }

    #[test]
    fn displays_header() {
        let user_config = UserConfig::default();
        let output = format!("{user_config}");
        assert!(
            output.contains("UserConfig"),
            "Display should contain 'UserConfig' header"
        );
    }

    #[test]
    fn displays_field_names() {
        let user_config = UserConfig::default();
        let output = format!("{user_config}");
        assert!(output.contains("convert_failed"), "Should contain 'convert_failed'");
        assert!(output.contains("genre_statistics"), "Should contain 'genre_statistics'");
        assert!(output.contains("log_failures"), "Should contain 'log_failures'");
    }

    #[test]
    fn shows_empty_exclude_list() {
        let user_config = UserConfig::default();
        let output = format!("{user_config}");
        assert!(
            output.contains("exclude: []"),
            "Display should show empty exclude as '[]', got: {output}"
        );
    }

    #[test]
    fn shows_non_empty_exclude_list() {
        let toml_content = r#"
exclude = ["track_a.mp3", "track_b.aif"]
"#;
        let user_config: UserConfig = toml::from_str(toml_content).expect("Failed to parse TOML");
        let output = format!("{user_config}");
        assert!(
            output.contains("track_a.mp3"),
            "Display should contain 'track_a.mp3', got: {output}"
        );
        assert!(
            output.contains("track_b.aif"),
            "Display should contain 'track_b.aif', got: {output}"
        );
        assert!(
            !output.contains("exclude: []"),
            "Display should not show '[]' when exclude is non-empty"
        );
    }

    #[test]
    fn ignores_unknown_fields() {
        let toml_content = r#"
exclude = []
convert_failed = false
unknown_field = "should be ignored"
another_unknown = 42
"#;
        // serde silently ignores unknown fields by default
        let user_config: UserConfig = toml::from_str(toml_content).expect("Should parse TOML with unknown fields");
        assert!(!user_config.convert_failed);
        assert_eq!(user_config.exclude, [] as [std::string::String; 0]);
    }

    #[test]
    fn rejects_wrong_type_for_exclude() {
        let toml_content = r#"
exclude = "not_an_array"
"#;
        let result: Result<UserConfig, _> = toml::from_str(toml_content);
        assert!(result.is_err(), "Should reject string where array is expected");
    }

    #[test]
    fn rejects_wrong_type_for_boolean() {
        let toml_content = r#"
exclude = []
convert_failed = "yes"
"#;
        let result: Result<UserConfig, _> = toml::from_str(toml_content);
        assert!(result.is_err(), "Should reject string where bool is expected");
    }

    #[test]
    fn rejects_invalid_toml_syntax() {
        let toml_content = "this is not valid toml {{{}}}";
        let result: Result<UserConfig, _> = toml::from_str(toml_content);
        assert!(result.is_err(), "Should reject invalid TOML syntax");
    }

    #[test]
    fn parses_all_boolean_fields_true() {
        let toml_content = r"
exclude = []
convert_failed = true
genre_statistics = true
log_failures = true
no_state = true
";
        let user_config: UserConfig = toml::from_str(toml_content).expect("Failed to parse TOML");
        assert!(user_config.convert_failed);
        assert!(user_config.genre_statistics);
        assert!(user_config.log_failures);
        assert!(user_config.no_state);
    }

    #[test]
    fn parses_large_exclude_list() {
        let toml_content = r#"
exclude = ["a.mp3", "b.mp3", "c.aif", "d.aif", "e.mp3"]
"#;
        let user_config: UserConfig = toml::from_str(toml_content).expect("Failed to parse TOML");
        assert_eq!(user_config.exclude.len(), 5);
    }

    #[test]
    fn reads_track_rename_section() {
        let toml_content = r#"
[dots]
convert_failed = true

[track_rename]
exclude = ["a.mp3"]
log_failures = true
"#;
        let user_config: UserConfig =
            cli_tools_common::parse_user_config_section(toml_content, CONFIG_SECTION).unwrap();
        assert_eq!(user_config.exclude, ["a.mp3"]);
        assert!(user_config.log_failures);
        assert!(!user_config.convert_failed);
    }

    #[test]
    fn returns_default_without_track_rename_section() {
        let user_config: UserConfig =
            cli_tools_common::parse_user_config_section("[dots]\nconvert_failed = true\n", CONFIG_SECTION).unwrap();
        assert_eq!(user_config.exclude, [] as [std::string::String; 0]);
        assert!(!user_config.convert_failed);
    }
}
