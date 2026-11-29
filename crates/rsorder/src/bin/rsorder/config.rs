//! Configuration for `rsorder`.
//!
//! Combines the command line arguments with the `[rsorder]` section of the user config file.

use std::path::PathBuf;

use anyhow::Result;
use serde::Deserialize;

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
    /// Only print violations and errors.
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
        Self {
            paths: args.paths.clone(),
            fix: args.fix,
            exclude,
            use_gitignore: !(args.no_ignore || user_config.no_ignore),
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
    fn unknown_keys_are_rejected() {
        assert!(toml::from_str::<RsorderConfig>("width = 3").is_err());
    }
}
