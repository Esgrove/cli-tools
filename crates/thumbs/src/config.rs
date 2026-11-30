//! Thumbnail configuration parsing and CLI option merging.

use std::path::PathBuf;

use anyhow::Result;
use serde::Deserialize;

use crate::ThumbnailArgs;

/// Default number of columns for landscape videos.
const DEFAULT_COLS_LANDSCAPE: u32 = 3;

/// Default number of rows for landscape videos.
const DEFAULT_ROWS_LANDSCAPE: u32 = 4;

/// Default number of columns for portrait videos.
const DEFAULT_COLS_PORTRAIT: u32 = 4;

/// Default number of rows for portrait videos.
const DEFAULT_ROWS_PORTRAIT: u32 = 3;

/// Default padding between tiles in pixels for landscape videos.
const DEFAULT_PADDING_LANDSCAPE: u32 = 8;

/// Default padding between tiles in pixels for portrait videos.
const DEFAULT_PADDING_PORTRAIT: u32 = 16;

/// Default thumbnail width in pixels.
const DEFAULT_SCALE_WIDTH: u32 = 480;

/// Default JPEG quality (lower is better).
const DEFAULT_QUALITY: u32 = 2;

/// User configuration from the `[thumbnail]` config file section.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ThumbnailConfig {
    #[serde(default)]
    cols_landscape: Option<u32>,
    #[serde(default)]
    cols_portrait: Option<u32>,
    #[serde(default)]
    dryrun: bool,
    #[serde(default)]
    font: Option<PathBuf>,
    #[serde(default)]
    font_size: Option<u32>,
    #[serde(default)]
    jobs: Option<usize>,
    #[serde(default)]
    overwrite: bool,
    #[serde(default)]
    padding_landscape: Option<u32>,
    #[serde(default)]
    padding_portrait: Option<u32>,
    #[serde(default)]
    quality: Option<u32>,
    #[serde(default)]
    recurse: bool,
    #[serde(default)]
    rows_landscape: Option<u32>,
    #[serde(default)]
    rows_portrait: Option<u32>,
    #[serde(default)]
    scale_width: Option<u32>,
    #[serde(default)]
    verbose: bool,
}

/// Final config combined from CLI arguments and user config file.
#[derive(Debug)]
pub struct Config {
    /// Number of grid columns for landscape videos.
    pub(crate) cols_landscape: u32,
    /// Number of grid columns for portrait videos.
    pub(crate) cols_portrait: u32,
    /// Print the commands without running them.
    pub(crate) dryrun: bool,
    /// Optional custom font file path overriding the OS default.
    pub(crate) font: Option<PathBuf>,
    /// Explicit overlay size, or `None` to choose a default for the video's aspect ratio.
    pub(crate) font_size: Option<u32>,
    /// Maximum concurrent ffmpeg thumbnail jobs.
    pub(crate) jobs: usize,
    /// Skip reading or writing the shared scan cache.
    pub(crate) no_cache: bool,
    /// Overwrite existing thumbnail files.
    pub(crate) overwrite: bool,
    /// Padding between tiles in pixels for landscape videos.
    pub(crate) padding_landscape: u32,
    /// Padding between tiles in pixels for portrait videos.
    pub(crate) padding_portrait: u32,
    /// JPEG quality from 1 to 31, where lower is better.
    pub(crate) quality: u32,
    /// Recurse into subdirectories.
    pub(crate) recurse: bool,
    /// Number of grid rows for landscape videos.
    pub(crate) rows_landscape: u32,
    /// Number of grid rows for portrait videos.
    pub(crate) rows_portrait: u32,
    /// Thumbnail tile width in pixels.
    pub(crate) scale_width: u32,
    /// Print verbose output.
    pub(crate) verbose: bool,
}

impl ThumbnailConfig {
    /// Try to read user config from the file if it exists.
    /// Otherwise, fall back to default config.
    ///
    /// # Errors
    /// Returns an error if config file exists but cannot be read or parsed.
    fn get_user_config() -> Result<Self> {
        cli_tools_common::load_user_config_section("thumbnail")
    }

    /// Parse configuration from a TOML string.
    ///
    /// # Errors
    /// Returns an error if the TOML string is invalid.
    #[cfg(test)]
    pub fn from_toml_str(toml_str: &str) -> Result<Self> {
        cli_tools_common::parse_user_config_section(toml_str, "thumbnail")
    }
}

impl Config {
    /// Create config from given command line args and user config file.
    ///
    /// # Errors
    /// Returns an error if the config file cannot be read or parsed.
    pub fn from_args(args: &ThumbnailArgs) -> Result<Self> {
        let user_config = ThumbnailConfig::get_user_config()?;

        let cols_landscape = args
            .cols
            .or(user_config.cols_landscape)
            .unwrap_or(DEFAULT_COLS_LANDSCAPE);

        let cols_portrait = args.cols.or(user_config.cols_portrait).unwrap_or(DEFAULT_COLS_PORTRAIT);
        let font_size = args.fontsize.or(user_config.font_size);

        let padding_landscape = args
            .padding
            .or(user_config.padding_landscape)
            .unwrap_or(DEFAULT_PADDING_LANDSCAPE);

        let padding_portrait = args
            .padding
            .or(user_config.padding_portrait)
            .unwrap_or(DEFAULT_PADDING_PORTRAIT);

        let quality = args.quality.or(user_config.quality).unwrap_or(DEFAULT_QUALITY);
        let rows_landscape = args
            .rows
            .or(user_config.rows_landscape)
            .unwrap_or(DEFAULT_ROWS_LANDSCAPE);

        let rows_portrait = args.rows.or(user_config.rows_portrait).unwrap_or(DEFAULT_ROWS_PORTRAIT);
        let scale_width = args.scale.or(user_config.scale_width).unwrap_or(DEFAULT_SCALE_WIDTH);

        let font = args.font.clone().or(user_config.font);
        let jobs = args.jobs.or(user_config.jobs).unwrap_or(1);

        let config = Self {
            cols_landscape,
            cols_portrait,
            dryrun: args.print || user_config.dryrun,
            font,
            font_size,
            jobs,
            no_cache: args.no_cache,
            overwrite: args.force || user_config.overwrite,
            padding_landscape,
            padding_portrait,
            quality,
            recurse: args.recurse || user_config.recurse,
            rows_landscape,
            rows_portrait,
            scale_width,
            verbose: args.verbose || user_config.verbose,
        };
        config.validate()?;
        Ok(config)
    }

    /// Validate that grid dimensions, scale width, font size, job count, custom font path, and JPEG quality are usable.
    fn validate(&self) -> Result<()> {
        if self.cols_landscape == 0 || self.cols_portrait == 0 {
            anyhow::bail!("Number of columns must be greater than 0");
        }
        if self.rows_landscape == 0 || self.rows_portrait == 0 {
            anyhow::bail!("Number of rows must be greater than 0");
        }
        if self.cols_landscape.checked_mul(self.rows_landscape).is_none()
            || self.cols_portrait.checked_mul(self.rows_portrait).is_none()
        {
            anyhow::bail!("Thumbnail grid size (cols * rows) overflows supported range");
        }
        if self.scale_width == 0 {
            anyhow::bail!("Thumbnail scale width must be greater than 0");
        }
        if self.font_size == Some(0) {
            anyhow::bail!("Font size must be greater than 0");
        }
        if self.jobs == 0 {
            anyhow::bail!("Number of jobs must be greater than 0");
        }
        if let Some(ref font) = self.font
            && !font.is_file()
        {
            anyhow::bail!("Font file does not exist: {}", font.display());
        }
        if !(1..=31).contains(&self.quality) {
            anyhow::bail!("JPEG quality must be between 1 and 31, got {}", self.quality);
        }
        Ok(())
    }
}

#[cfg(test)]
mod thumbnail_config_tests {
    use super::*;

    #[test]
    fn from_toml_str_parses_empty_config() {
        let toml = "";
        let config = ThumbnailConfig::from_toml_str(toml).expect("should parse empty config");
        assert!(!config.dryrun);
        assert!(!config.overwrite);
        assert!(!config.recurse);
        assert!(!config.verbose);
        assert!(config.cols_landscape.is_none());
        assert!(config.rows_landscape.is_none());
    }

    #[test]
    fn from_toml_str_parses_thumbnail_section() {
        let toml = r"
[thumbnail]
dryrun = true
overwrite = true
recurse = true
verbose = true
";
        let config = ThumbnailConfig::from_toml_str(toml).expect("should parse config");
        assert!(config.dryrun);
        assert!(config.overwrite);
        assert!(config.recurse);
        assert!(config.verbose);
    }

    #[test]
    fn from_toml_str_parses_grid_settings() {
        let toml = r"
[thumbnail]
cols_landscape = 4
rows_landscape = 5
cols_portrait = 5
rows_portrait = 4
";
        let config = ThumbnailConfig::from_toml_str(toml).expect("should parse config");
        assert_eq!(config.cols_landscape, Some(4));
        assert_eq!(config.rows_landscape, Some(5));
        assert_eq!(config.cols_portrait, Some(5));
        assert_eq!(config.rows_portrait, Some(4));
    }

    #[test]
    fn from_toml_str_parses_padding_settings() {
        let toml = r"
[thumbnail]
padding_landscape = 10
padding_portrait = 20
";
        let config = ThumbnailConfig::from_toml_str(toml).expect("should parse config");
        assert_eq!(config.padding_landscape, Some(10));
        assert_eq!(config.padding_portrait, Some(20));
    }

    #[test]
    fn from_toml_str_parses_display_settings() {
        let toml = r"
[thumbnail]
font_size = 24
quality = 3
scale_width = 640
";
        let config = ThumbnailConfig::from_toml_str(toml).expect("should parse config");
        assert_eq!(config.font_size, Some(24));
        assert_eq!(config.quality, Some(3));
        assert_eq!(config.scale_width, Some(640));
    }

    #[test]
    fn from_toml_str_invalid_toml_returns_error() {
        let toml = "this is not valid toml {{{";
        let result = ThumbnailConfig::from_toml_str(toml);
        assert!(result.is_err());
    }

    #[test]
    fn from_toml_str_ignores_other_sections() {
        let toml = r"
[other_section]
some_value = true

[thumbnail]
verbose = true
";
        let config = ThumbnailConfig::from_toml_str(toml).expect("should parse config");
        assert!(config.verbose);
        assert!(!config.dryrun);
    }
}

#[cfg(test)]
mod test_config_from_args {
    use clap::Parser;

    use super::*;

    #[test]
    fn uses_fixture_defaults_when_cli_values_are_missing() {
        let args = ThumbnailArgs::try_parse_from(["thumbs"]).expect("default arguments should parse");
        let config = Config::from_args(&args).expect("config should build");

        assert_eq!(config.cols_landscape, 3);
        assert_eq!(config.rows_landscape, 4);
        assert_eq!(config.cols_portrait, 4);
        assert_eq!(config.rows_portrait, 3);
        assert_eq!(config.padding_landscape, 8);
        assert_eq!(config.padding_portrait, 16);
        assert_eq!(config.scale_width, 480);
        assert_eq!(config.font_size, Some(20));
        assert_eq!(config.quality, 2);
        assert!(!config.dryrun);
        assert!(!config.overwrite);
        assert!(!config.recurse);
        assert!(!config.verbose);
    }

    #[test]
    fn cli_values_override_both_orientation_specific_settings() {
        let args = ThumbnailArgs::try_parse_from([
            "thumbs",
            "--cols",
            "7",
            "--rows",
            "8",
            "--padding",
            "9",
            "--scale",
            "720",
            "--fontsize",
            "26",
            "--quality",
            "4",
            "--print",
            "--force",
            "--recurse",
            "--verbose",
        ])
        .expect("override arguments should parse");
        let config = Config::from_args(&args).expect("config should build");

        assert_eq!(config.cols_landscape, 7);
        assert_eq!(config.cols_portrait, 7);
        assert_eq!(config.rows_landscape, 8);
        assert_eq!(config.rows_portrait, 8);
        assert_eq!(config.padding_landscape, 9);
        assert_eq!(config.padding_portrait, 9);
        assert_eq!(config.scale_width, 720);
        assert_eq!(config.font_size, Some(26));
        assert_eq!(config.quality, 4);
        assert!(config.dryrun);
        assert!(config.overwrite);
        assert!(config.recurse);
        assert!(config.verbose);
    }

    #[test]
    fn rejects_zero_grid_scale_overflow_and_out_of_range_quality() {
        for bad_args in [
            vec!["thumbs", "--cols", "0"],
            vec!["thumbs", "--rows", "0"],
            vec!["thumbs", "--scale", "0"],
            vec!["thumbs", "--fontsize", "0"],
            vec!["thumbs", "--quality", "0"],
            vec!["thumbs", "--quality", "32"],
            vec!["thumbs", "--cols", "100000", "--rows", "100000"],
        ] {
            let args = ThumbnailArgs::try_parse_from(&bad_args).expect("args parse");
            assert!(
                Config::from_args(&args).is_err(),
                "expected invalid config error for {bad_args:?}"
            );
        }
    }
}
