//! Configuration for `rsorder`.
//!
//! Combines the command line arguments with the `[rsorder]` section of the user config file.

use std::path::PathBuf;

use anyhow::Result;
use serde::Deserialize;

use cli_tools_rsorder::{DEFAULT_MAX_LINES, WarningOptions};

use crate::Args;

/// Path skipped in every run, since it only holds build output.
const DEFAULT_EXCLUDE: &str = "target";

/// Final config combined from command line arguments and the user config file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// Files and directories to process, or empty for the current directory.
    pub paths: Vec<PathBuf>,
    /// Move misplaced items into place instead of only reporting them.
    pub fix: bool,
    /// Paths to skip, each matched against consecutive components of the walked paths.
    pub exclude: Vec<String>,
    /// Skip the paths that git ignores.
    pub use_gitignore: bool,
    /// Warning checks to run in check mode, or `None` when warnings are disabled.
    pub warnings: Option<WarningOptions>,
    /// Exit with failure when warnings are found.
    pub deny_warnings: bool,
    /// Only print violations, errors, and denied warnings.
    pub quiet: bool,
    /// Print every processed file.
    pub verbose: bool,
}

/// Config from the `[rsorder]` section of the user config file.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RsorderConfig {
    /// Paths to skip in addition to the command line excludes.
    #[serde(default)]
    exclude: Vec<String>,
    /// Do not skip paths ignored by git.
    #[serde(default)]
    no_ignore: bool,
    /// Maximum allowed non-test lines per file before warning, or 0 to disable.
    #[serde(default)]
    max_lines: Option<usize>,
    /// Skip docstring, `# Errors`, and member-doc consistency warnings.
    #[serde(default)]
    no_docs: bool,
    /// Disable all non-order warnings.
    #[serde(default)]
    no_warnings: bool,
    /// Treat warnings as errors and exit with 1 when any are found.
    #[serde(default)]
    deny_warnings: bool,
    /// Print every processed file.
    #[serde(default)]
    verbose: bool,
}

impl Config {
    /// Create config from the command line arguments and the user config file.
    ///
    /// # Errors
    /// Returns an error if the config file cannot be read or parsed.
    pub fn from_args(args: &Args) -> Result<Self> {
        let user_config: RsorderConfig = cli_tools_common::load_user_config_section("rsorder")?;
        Ok(Self::from_parts(args, user_config))
    }

    /// Combine the arguments with an already loaded user config.
    fn from_parts(args: &Args, user_config: RsorderConfig) -> Self {
        let mut exclude = vec![DEFAULT_EXCLUDE.to_string()];
        for pattern in user_config.exclude.into_iter().chain(args.exclude.iter().cloned()) {
            if !pattern.trim().is_empty() && !exclude.contains(&pattern) {
                exclude.push(pattern);
            }
        }
        let warnings_enabled = if args.no_warnings {
            false
        } else if args.deny_warnings {
            true
        } else {
            !user_config.no_warnings
        };
        let deny_warnings = warnings_enabled && (args.deny_warnings || user_config.deny_warnings);
        let max_lines_limit = args.max_lines.or(user_config.max_lines).unwrap_or(DEFAULT_MAX_LINES);
        let max_lines = (max_lines_limit > 0).then_some(max_lines_limit);
        let check_docs = !(args.no_docs || user_config.no_docs);
        let warnings = warnings_enabled.then(|| {
            WarningOptions::new()
                .with_max_lines(max_lines)
                .with_check_docs(check_docs)
        });
        Self {
            paths: args.paths.clone(),
            fix: args.fix,
            exclude,
            use_gitignore: !(args.no_ignore || user_config.no_ignore),
            warnings,
            deny_warnings,
            quiet: args.quiet,
            verbose: !args.quiet && (args.verbose || user_config.verbose),
        }
    }
}

#[cfg(test)]
mod test_config {
    use clap::Parser;

    use super::*;

    #[test]
    fn merges_excludes_and_keeps_the_default() {
        let args = Args::try_parse_from(["rsorder", "-x", "fixtures", "-x", "target"]).unwrap();
        let user_config: RsorderConfig = toml::from_str("exclude = [\"vendor\", \"fixtures\"]").unwrap();
        let config = Config::from_parts(&args, user_config);
        assert_eq!(config.exclude, ["target", "vendor", "fixtures"]);
        assert!(config.use_gitignore);
        assert_eq!(config.warnings, Some(WarningOptions::default()));
        assert!(!config.deny_warnings);
    }

    #[test]
    fn the_user_config_can_turn_off_gitignore_and_turn_on_verbose() {
        let args = Args::try_parse_from(["rsorder"]).unwrap();
        let user_config: RsorderConfig = toml::from_str("no_ignore = true\nverbose = true").unwrap();
        let config = Config::from_parts(&args, user_config);
        assert!(!config.use_gitignore);
        assert!(config.verbose);
    }

    #[test]
    fn quiet_overrides_a_verbose_user_config() {
        let args = Args::try_parse_from(["rsorder", "-q"]).unwrap();
        let user_config: RsorderConfig = toml::from_str("verbose = true").unwrap();
        assert!(!Config::from_parts(&args, user_config).verbose);
    }

    #[test]
    fn applies_warning_config_and_cli_overrides() {
        let args = Args::try_parse_from(["rsorder", "--max-lines", "400"]).unwrap();
        let user_config: RsorderConfig =
            toml::from_str("max_lines = 800\nno_docs = true\ndeny_warnings = true").unwrap();
        let config = Config::from_parts(&args, user_config);
        assert_eq!(
            config.warnings,
            Some(WarningOptions::new().with_max_lines(Some(400)).with_check_docs(false))
        );
        assert!(config.deny_warnings);

        let zero_args = Args::try_parse_from(["rsorder", "-l", "0"]).unwrap();
        let zero_config = Config::from_parts(&zero_args, RsorderConfig::default());
        assert_eq!(zero_config.warnings.unwrap().max_lines, None);

        let disabled_args = Args::try_parse_from(["rsorder", "-W"]).unwrap();
        let deny_user: RsorderConfig = toml::from_str("deny_warnings = true").unwrap();
        let disabled_config = Config::from_parts(&disabled_args, deny_user);
        assert_eq!(disabled_config.warnings, None);
        assert!(!disabled_config.deny_warnings);

        let deny_args = Args::try_parse_from(["rsorder", "-D"]).unwrap();
        let muted_user: RsorderConfig = toml::from_str("no_warnings = true").unwrap();
        let deny_config = Config::from_parts(&deny_args, muted_user);
        assert!(deny_config.warnings.is_some());
        assert!(deny_config.deny_warnings);
    }

    #[test]
    fn unknown_keys_are_rejected() {
        assert!(toml::from_str::<RsorderConfig>("width = 3").is_err());
    }
}
