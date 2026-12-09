//! Configuration module for the visaparse CLI binary.
//!
//! Combines CLI arguments with the `[visaparse]` section of `cli-tools.toml`.

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::Result;
use cli_tools_visaparse::{
    CategoryRules, DEFAULT_FILTER_PREFIXES, DateFilter, NormalizationRules, ProcessingRules, StatementMonth,
};
use serde::Deserialize;

use crate::VisaParseArgs;

/// Default number of merchant totals to display in terminal output.
pub const DEFAULT_NUM_TOTALS: usize = 20;

/// User configuration from the `[visaparse]` section of `cli-tools.toml`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VisaParseConfig {
    /// How many merchant total sums to print in terminal output.
    #[serde(default)]
    pub number: Option<usize>,
    /// Only print information without writing to file.
    #[serde(default)]
    pub print: bool,
    /// Print verbose output.
    #[serde(default)]
    pub verbose: bool,
    /// Also generate an interactive offline HTML report in default mode.
    #[serde(default)]
    pub html: bool,
    /// Skip syncing parsed statements into `cli-tools.redb`.
    #[serde(default)]
    pub no_db: bool,
    /// Disable Unicode bar charts and sparklines in terminal output.
    #[serde(default)]
    pub no_charts: bool,
    /// Name prefixes left out of the DJ sheet, replacing the built-in list when set.
    #[serde(default)]
    pub filter_prefixes: Option<Vec<String>>,
    /// Extra `[pattern, replacement]` substring pairs applied during normalization.
    #[serde(default)]
    pub replace_pairs: Vec<[String; 2]>,
    /// Extra `[pattern, replacement]` contains rules applied during normalization.
    #[serde(default)]
    pub replace_contains: Vec<[String; 2]>,
    /// Extra merchant name prefixes that collapse the name to the matching prefix.
    #[serde(default)]
    pub replace_start: Vec<String>,
    /// Custom category rules mapping category names to lists of merchant patterns.
    #[serde(default)]
    pub categories: BTreeMap<String, Vec<String>>,
}

/// Final resolved configuration for the default `visaparse [PATH]` run.
#[derive(Debug)]
pub struct Config {
    /// Input path (file or directory).
    pub input_path: PathBuf,
    /// Output path for generated files.
    pub output_path: PathBuf,
    /// Only print information without writing to file.
    pub print: bool,
    /// How many merchant total sums to print in terminal output.
    pub number: usize,
    /// Print verbose output.
    pub verbose: bool,
    /// Also generate an interactive offline HTML report.
    pub html: bool,
    /// Skip syncing parsed statements into `cli-tools.redb`.
    pub no_db: bool,
    /// Disable Unicode bar charts and sparklines in terminal output.
    pub no_charts: bool,
    /// Normalization, categorization, and DJ filtering rules.
    pub rules: ProcessingRules,
}

impl VisaParseConfig {
    /// Read user config from `cli-tools.toml` if present, or fall back to defaults.
    ///
    /// # Errors
    /// Returns an error if the config file exists but cannot be read or parsed.
    pub fn get_user_config() -> Result<Self> {
        cli_tools_common::load_user_config_section("visaparse")
    }

    /// Parse configuration from a TOML string in tests.
    ///
    /// # Errors
    /// Returns an error if the TOML string is invalid.
    #[cfg(test)]
    pub fn from_toml_str(toml_str: &str) -> Result<Self> {
        cli_tools_common::parse_user_config_section(toml_str, "visaparse")
    }

    /// Build `ProcessingRules` from this user configuration section.
    #[must_use]
    pub fn processing_rules(&self) -> ProcessingRules {
        let replace_pairs: Vec<(String, String)> = self
            .replace_pairs
            .iter()
            .map(|pair| (pair[0].clone(), pair[1].clone()))
            .collect();
        let replace_contains: Vec<(String, String)> = self
            .replace_contains
            .iter()
            .map(|pair| (pair[0].clone(), pair[1].clone()))
            .collect();
        let filter_prefixes = self.filter_prefixes.as_ref().map_or_else(
            || DEFAULT_FILTER_PREFIXES.iter().map(ToString::to_string).collect(),
            |prefixes| prefixes.iter().map(|prefix| prefix.to_uppercase()).collect(),
        );
        ProcessingRules {
            normalization: NormalizationRules::with_extensions(&replace_pairs, &replace_contains, &self.replace_start),
            categories: CategoryRules::with_overrides(&self.categories),
            filter_prefixes,
        }
    }

    /// Resolve effective merchant display count from an optional CLI flag and this config.
    #[must_use]
    pub fn resolve_number(&self, cli_number: Option<usize>) -> usize {
        cli_number.or(self.number).unwrap_or(DEFAULT_NUM_TOTALS)
    }
}

impl Config {
    /// Create config from command line arguments and the user config file.
    ///
    /// # Errors
    /// Returns an error if reading the config or resolving paths fails.
    pub fn from_args(args: &VisaParseArgs) -> Result<Self> {
        Self::from_args_and_config(args, &VisaParseConfig::get_user_config()?)
    }

    /// Create config from command line arguments and an explicit user config.
    ///
    /// # Errors
    /// Returns an error if resolving input or output paths fails.
    pub fn from_args_and_config(args: &VisaParseArgs, user_config: &VisaParseConfig) -> Result<Self> {
        let input_path = cli_tools_common::resolve_input_path(args.path.as_deref())?;
        let output_path = cli_tools_common::resolve_output_path(args.output.as_deref(), &input_path)?;

        let print = args.print || user_config.print;
        let verbose = args.verbose || user_config.verbose;
        let html = args.html || user_config.html;
        let no_db = args.no_db || user_config.no_db;
        let no_charts = args.no_charts || user_config.no_charts;
        let number = user_config.resolve_number(args.number);
        let rules = user_config.processing_rules();

        Ok(Self {
            input_path,
            output_path,
            print,
            number,
            verbose,
            html,
            no_db,
            no_charts,
            rules,
        })
    }
}

/// Build a `DateFilter` from CLI year, month-range, category, and merchant arguments.
///
/// # Errors
/// Returns an error if `--from` or `--to` cannot be parsed as `YYYY-MM`.
pub fn build_date_filter(
    years: &[i32],
    all_years: bool,
    from: Option<&str>,
    to: Option<&str>,
    categories: &[String],
    merchant: Option<&str>,
) -> Result<DateFilter> {
    let parsed_from = from.map(StatementMonth::parse_year_month).transpose()?;
    let parsed_to = to.map(StatementMonth::parse_year_month).transpose()?;
    Ok(DateFilter {
        years: if all_years { Vec::new() } else { years.to_vec() },
        from: parsed_from,
        to: parsed_to,
        categories: categories.to_vec(),
        merchant_query: merchant.map(ToOwned::to_owned),
    })
}

#[cfg(test)]
mod test_visa_parse_config {
    use super::*;

    #[test]
    fn parses_visaparse_section_including_custom_rules_and_flags() {
        let toml = r#"
[visaparse]
number = 50
print = true
verbose = true
html = true
no_db = true
no_charts = true
filter_prefixes = ["wolt", "Alko"]
replace_pairs = [["HELSINKI", ""]]
replace_contains = [["LOCAL CAFE", "CAFE"]]
replace_start = ["MY CHAIN"]

[visaparse.categories]
Studio = ["BANDCAMP", "THOMANN"]
"#;
        let config = VisaParseConfig::from_toml_str(toml).expect("should parse config");
        assert_eq!(config.number, Some(50));
        assert!(config.print);
        assert!(config.verbose);
        assert!(config.html);
        assert!(config.no_db);
        assert!(config.no_charts);
        let rules = config.processing_rules();
        assert_eq!(rules.filter_prefixes, vec!["WOLT", "ALKO"]);
        assert_eq!(rules.normalization.normalize("Osto Local Cafe 1"), "CAFE");
        assert_eq!(rules.categories.classify("THOMANN"), "Studio");
    }

    #[test]
    fn merges_cli_and_user_config_with_cli_priority() {
        let user_config = VisaParseConfig {
            number: Some(50),
            print: false,
            verbose: true,
            html: true,
            ..VisaParseConfig::default()
        };
        let args = VisaParseArgs {
            command: None,
            path: Some(PathBuf::from(".")),
            output: None,
            print: true,
            number: Some(10),
            html: false,
            no_db: true,
            no_charts: false,
            verbose: false,
        };
        let config = Config::from_args_and_config(&args, &user_config).expect("should resolve config");
        assert_eq!(config.number, 10);
        assert!(config.print);
        assert!(config.verbose);
        assert!(config.html);
        assert!(config.no_db);
    }

    #[test]
    fn builds_date_filter_and_rejects_invalid_month() {
        let filter = build_date_filter(
            &[2024, 2025],
            false,
            Some("2024-03"),
            Some("2025-06"),
            &["Groceries".to_string()],
            Some("K-MARKET"),
        )
        .unwrap();
        assert_eq!(filter.years, vec![2024, 2025]);
        assert_eq!(filter.from, Some(StatementMonth { year: 2024, month: 3 }));
        assert_eq!(filter.to, Some(StatementMonth { year: 2025, month: 6 }));

        let all_years = build_date_filter(&[2024], true, None, None, &[], None).unwrap();
        assert_eq!(all_years.years, [] as [i32; 0]);

        assert!(build_date_filter(&[], false, Some("2024-99"), None, &[], None).is_err());
    }
}
