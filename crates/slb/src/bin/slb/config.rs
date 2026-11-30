//! Configuration for the `slb` binary.
//!
//! Reads the `[slb]` section of the user config file,
//! discovers or loads a repository `slb.toml` or `.slb.toml` override file,
//! merges both with command line arguments,
//! and builds the formatting options used by the library.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::ValueEnum;
use serde::Deserialize;

use cli_tools_slb::options::{
    DEFAULT_ABBREVIATIONS, DEFAULT_DIRECTIVE_PREFIXES, DEFAULT_PRESERVE_LOWERCASE, DEFAULT_TAB_WIDTH,
};
use cli_tools_slb::{FileKind, FormatOptions, RuleSet, ViolationKind};

use crate::Args;
use crate::line_selection::LineSelection;

/// Directory names skipped by default when walking directories.
pub const DEFAULT_EXCLUDES: &[&str] = &[
    "target",
    "node_modules",
    "build",
    "dist",
    "cdk.out",
    "coverage",
    ".venv",
    "venv",
    "vendor",
    "third_party",
];

/// File names checked in each directory when searching for a repository config file.
pub const REPO_CONFIG_NAMES: &[&str] = &["slb.toml", ".slb.toml"];

/// Settings read from `[slb]` in the user config file or from a repository `slb.toml`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SlbConfig {
    /// Abbreviations that do not end a sentence.
    #[serde(default)]
    pub abbreviations: Vec<String>,
    /// Allow breaking at a plain word boundary when no clause boundary fits.
    #[serde(default)]
    pub allow_word_break: Option<bool>,
    /// Words that start a clause and can begin a new line.
    #[serde(default)]
    pub clause_starters: Vec<String>,
    /// Trailing comment prefixes left untouched.
    #[serde(default)]
    pub directive_prefixes: Vec<String>,
    /// Directory names or path segments skipped when walking directories.
    #[serde(default)]
    pub exclude: Vec<String>,
    /// File extensions to include (empty means all supported file types).
    #[serde(default)]
    pub extensions: Option<Vec<String>>,
    /// Also pack consecutive short sentences up to the line limit.
    #[serde(default)]
    pub join_sentences: Option<bool>,
    /// Words never capitalized after a semicolon split.
    #[serde(default)]
    pub preserve_lowercase: Vec<String>,
    /// Rules to enable.
    #[serde(default)]
    pub rules: Option<Vec<String>>,
    /// Treat the width as a hard cap instead of allowing a small overflow past it.
    #[serde(default)]
    pub strict: Option<bool>,
    /// Skip paths ignored by git.
    #[serde(default)]
    pub use_gitignore: Option<bool>,
    /// Read the line length from project config files such as `.editorconfig` and `rustfmt.toml`.
    #[serde(default)]
    pub use_project_config: Option<bool>,
    /// Print processed files and the resolved line width.
    #[serde(default)]
    pub verbose: Option<bool>,
    /// Maximum line length including indentation and comment marker.
    #[serde(default)]
    pub width: Option<usize>,
}

/// A loaded repository config file and its location on disk.
#[derive(Debug, Default)]
pub struct RepoConfig {
    /// Path to the loaded repository config file.
    pub path: PathBuf,
    /// Directory containing the repository config file, used for repo-relative excludes.
    pub root: PathBuf,
    /// Settings parsed from the repository config file.
    pub settings: SlbConfig,
}

/// Final configuration created from command line arguments, the repository config file, and the user config file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub abbreviations: Vec<String>,
    pub allow_word_break: bool,
    pub clause_starters: Vec<String>,
    pub directive_prefixes: Vec<String>,
    pub exclude: Vec<String>,
    pub extensions: Vec<String>,
    pub fix: bool,
    pub join_sentences: bool,
    pub jobs: usize,
    pub kind: Option<FileKind>,
    pub line_selection: LineSelection,
    pub preserve_lowercase: Vec<String>,
    pub print: bool,
    pub quiet: bool,
    pub repo_config_path: Option<PathBuf>,
    pub repo_root: Option<PathBuf>,
    pub rules: RuleSet,
    pub stdin: bool,
    pub stdin_filepath: Option<PathBuf>,
    pub strict: bool,
    pub project_width: bool,
    pub use_gitignore: bool,
    pub verbose: bool,
    pub width: Option<usize>,
    pub width_from_repo: bool,
}

impl SlbConfig {
    /// Try to read user config from the file if it exists.
    /// Otherwise, fall back to default config.
    ///
    /// # Errors
    /// Returns an error if the config file exists but cannot be read or parsed.
    pub fn get_user_config() -> Result<Self> {
        cli_tools_common::load_user_config_section("slb")
    }

    /// Read a standalone repository config file from disk.
    ///
    /// # Errors
    /// Returns an error if the file cannot be read or contains invalid TOML or unknown keys.
    pub fn from_file(path: &Path) -> Result<Self> {
        let content =
            fs::read_to_string(path).with_context(|| format!("Failed to read config file {}", path.display()))?;
        Self::from_repo_toml_str(&content).with_context(|| format!("Failed to parse config file {}", path.display()))
    }

    /// Parse a standalone repository config from a TOML string.
    ///
    /// # Errors
    /// Returns an error if the TOML string is invalid or contains unknown keys.
    pub fn from_repo_toml_str(toml_str: &str) -> Result<Self> {
        toml::from_str(toml_str).context("Invalid TOML syntax")
    }

    /// Parse the `[slb]` section of a user config from a TOML string.
    ///
    /// # Errors
    /// Returns an error if the TOML string is invalid.
    #[cfg(test)]
    pub fn from_toml_str(toml_str: &str) -> Result<Self> {
        cli_tools_common::parse_user_config_section(toml_str, "slb")
    }
}

impl Config {
    /// Create the final config from command line arguments, the repository config file, and the user config file.
    ///
    /// Command line values win over the repository config, which wins over the user config,
    /// which wins over the built-in defaults.
    /// Extension lists (abbreviations, clause starters, directive prefixes, lowercase words) are combined.
    /// An exclude list in the user config replaces the built-in defaults,
    /// while repository config excludes and command line excludes add to whichever list was resolved.
    ///
    /// # Errors
    /// Returns an error if any config file cannot be read or parsed, or names an unknown rule.
    pub fn from_args(args: &Args) -> Result<Self> {
        let line_selection = parse_line_selection(args)?;
        let user_config = SlbConfig::get_user_config()?;
        let repo_config = load_repo_config(args, &line_selection)?;
        Self::from_args_and_configs(args, user_config, repo_config, line_selection)
    }

    /// Create the final config from command line arguments and the given user and repository configs.
    ///
    /// # Errors
    /// Returns an error if any config names an unknown rule or sets a zero width.
    pub fn from_args_and_configs(
        args: &Args,
        user_config: SlbConfig,
        repo_config: Option<RepoConfig>,
        line_selection: LineSelection,
    ) -> Result<Self> {
        let (repo_config_path, repo_root, repo_settings) = match repo_config {
            Some(repo) => (Some(repo.path), Some(repo.root), repo.settings),
            None => (None, None, SlbConfig::default()),
        };

        let mut rules = resolve_rules(
            &args.rules,
            repo_settings.rules.as_deref(),
            user_config.rules.as_deref(),
        )?;
        if args.trailing {
            rules.trailing_comment = true;
        }

        // User config excludes replace the built-in list,
        // while repository config and command line excludes add to it.
        let mut exclude = if user_config.exclude.is_empty() {
            cli_tools_common::strings_from(DEFAULT_EXCLUDES)
        } else {
            user_config.exclude
        };
        for pattern in repo_settings.exclude.iter().chain(&args.exclude) {
            if !exclude.contains(pattern) {
                exclude.push(pattern.clone());
            }
        }

        let extensions = if args.extensions.is_empty() {
            repo_settings.extensions.or(user_config.extensions).unwrap_or_default()
        } else {
            args.extensions.clone()
        };

        let width_from_repo = args.width.is_none() && repo_settings.width.is_some();
        let width = args.width.or(repo_settings.width).or(user_config.width);
        if width == Some(0) {
            anyhow::bail!("Line width must be at least 1");
        }

        let abbreviations = extend_defaults(
            DEFAULT_ABBREVIATIONS,
            merge_lists(user_config.abbreviations, repo_settings.abbreviations),
        );
        let clause_starters = merge_lists(user_config.clause_starters, repo_settings.clause_starters);
        let directive_prefixes = extend_defaults(
            DEFAULT_DIRECTIVE_PREFIXES,
            merge_lists(user_config.directive_prefixes, repo_settings.directive_prefixes),
        );
        let preserve_lowercase = extend_defaults(
            DEFAULT_PRESERVE_LOWERCASE,
            merge_lists(user_config.preserve_lowercase, repo_settings.preserve_lowercase),
        );

        Ok(Self {
            abbreviations,
            allow_word_break: args.word_break
                || repo_settings
                    .allow_word_break
                    .or(user_config.allow_word_break)
                    .unwrap_or(false),
            clause_starters,
            directive_prefixes,
            exclude,
            extensions: extensions
                .into_iter()
                .map(|extension| extension.trim_start_matches('.').to_ascii_lowercase())
                .collect(),
            fix: args.fix,
            join_sentences: args.join_sentences
                || repo_settings
                    .join_sentences
                    .or(user_config.join_sentences)
                    .unwrap_or(false),
            jobs: args.jobs,
            kind: args.kind,
            line_selection,
            preserve_lowercase,
            print: args.print,
            quiet: args.quiet,
            repo_config_path,
            repo_root,
            rules,
            stdin: args.stdin,
            stdin_filepath: args.stdin_filepath.clone(),
            strict: args.strict || repo_settings.strict.or(user_config.strict).unwrap_or(false),
            project_width: !args.ignore_project_config
                && repo_settings
                    .use_project_config
                    .or(user_config.use_project_config)
                    .unwrap_or(true),
            use_gitignore: !args.no_ignore
                && repo_settings
                    .use_gitignore
                    .or(user_config.use_gitignore)
                    .unwrap_or(true),
            verbose: args.verbose || repo_settings.verbose.or(user_config.verbose).unwrap_or(false),
            width,
            width_from_repo,
        })
    }

    /// Build the formatting options for the given resolved width.
    #[must_use]
    pub fn format_options(&self, max_width: usize) -> FormatOptions {
        FormatOptions {
            max_width,
            tab_width: DEFAULT_TAB_WIDTH,
            join_sentences: self.join_sentences,
            allow_word_break: self.allow_word_break,
            strict: self.strict,
            rules: self.rules,
            // The ranges given without a path apply to the one file of the run and to stdin.
            // A file named by a spec of its own gets its own ranges, which the run context puts in place.
            line_ranges: self.line_selection.bare().clone(),
            abbreviations: self.abbreviations.clone(),
            clause_starters: self.clause_starters.clone(),
            directive_prefixes: self.directive_prefixes.clone(),
            preserve_lowercase: self.preserve_lowercase.clone(),
        }
    }
}

/// Find `slb.toml` or `.slb.toml` in `start` or its ancestors, stopping at the git repository root.
///
/// A `.git` directory or file (as in worktrees and submodules) marks the repository root.
#[must_use]
pub fn find_repo_config(start: &Path) -> Option<PathBuf> {
    for directory in start.ancestors() {
        for name in REPO_CONFIG_NAMES {
            let candidate = directory.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        if directory.join(".git").exists() {
            break;
        }
    }
    None
}

/// Parse the `--lines` selection for either stdin or file paths.
fn parse_line_selection(args: &Args) -> Result<LineSelection> {
    // Stdin has no path, so a location cannot name anything there and is refused before it is resolved.
    if args.stdin {
        LineSelection::for_stdin(&args.lines)
    } else {
        LineSelection::parse(&args.lines)
    }
}

/// Load the explicit `--config` file, or discover `slb.toml` or `.slb.toml` for the target path.
fn load_repo_config(args: &Args, line_selection: &LineSelection) -> Result<Option<RepoConfig>> {
    let path = args
        .config
        .clone()
        .or_else(|| discovery_start_directory(args, line_selection).and_then(|start| find_repo_config(&start)));
    let Some(path) = path else {
        return Ok(None);
    };
    let settings = SlbConfig::from_file(&path)?;
    let canonical = cli_tools_common::resolve_input_path(Some(&path)).unwrap_or(path);
    let root = canonical.parent().map_or_else(|| PathBuf::from("."), Path::to_path_buf);
    Ok(Some(RepoConfig {
        path: canonical,
        root,
        settings,
    }))
}

/// Choose the directory where repository config discovery starts for the current invocation.
fn discovery_start_directory(args: &Args, line_selection: &LineSelection) -> Option<PathBuf> {
    if args.stdin {
        if let Some(filepath) = &args.stdin_filepath {
            let resolved = resolve_path_for_discovery(filepath)?;
            return if resolved.is_dir() {
                Some(resolved)
            } else {
                resolved.parent().map(Path::to_path_buf)
            };
        }
        return env::current_dir().ok();
    }

    let first_path = args
        .paths
        .first()
        .cloned()
        .or_else(|| line_selection.paths().into_iter().next());
    if let Some(target) = first_path {
        let resolved = resolve_path_for_discovery(&target)?;
        return if resolved.is_dir() {
            Some(resolved)
        } else {
            resolved.parent().map(Path::to_path_buf)
        };
    }

    cli_tools_common::resolve_input_path(None)
        .ok()
        .or_else(|| env::current_dir().ok())
}

/// Resolve a path to an absolute path for config discovery without failing on nonexistent targets.
fn resolve_path_for_discovery(path: &Path) -> Option<PathBuf> {
    if let Ok(canonical) = cli_tools_common::resolve_input_path(Some(path)) {
        return Some(canonical);
    }
    if path.is_absolute() {
        Some(path.to_path_buf())
    } else {
        env::current_dir().ok().map(|cwd| cwd.join(path))
    }
}

/// Resolve the active rule set from CLI arguments, repository config, and user config.
fn resolve_rules(
    cli_rules: &[ViolationKind],
    repo_rules: Option<&[String]>,
    user_rules: Option<&[String]>,
) -> Result<RuleSet> {
    if !cli_rules.is_empty() {
        return Ok(RuleSet::from_kinds(cli_rules));
    }
    if let Some(names) = repo_rules {
        return parse_rules(names);
    }
    if let Some(names) = user_rules {
        return parse_rules(names);
    }
    Ok(RuleSet::DEFAULT)
}

/// Parse a list of rule names from a config file into a [`RuleSet`].
fn parse_rules(names: &[String]) -> Result<RuleSet> {
    let kinds = names
        .iter()
        .map(|name| {
            ViolationKind::from_str(name, true).map_err(|_| anyhow::anyhow!("Unknown rule in config file: '{name}'"))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(RuleSet::from_kinds(&kinds))
}

/// Combine two string lists, preserving order and dropping exact duplicates.
fn merge_lists(mut base: Vec<String>, extra: Vec<String>) -> Vec<String> {
    for value in extra {
        if !base.contains(&value) {
            base.push(value);
        }
    }
    base
}

/// Built-in defaults followed by the user's additions, lowercased and without duplicates.
fn extend_defaults(defaults: &[&str], extra: Vec<String>) -> Vec<String> {
    let mut values = cli_tools_common::strings_from(defaults);
    for value in extra {
        let value = value.trim().to_lowercase();
        if !value.is_empty() && !values.contains(&value) {
            values.push(value);
        }
    }
    values
}

#[cfg(test)]
mod test_slb_config {
    use super::*;

    #[test]
    fn from_toml_str_parses_empty_config() {
        let config = SlbConfig::from_toml_str("").expect("empty config should parse");
        assert!(config.width.is_none());
        assert!(config.rules.is_none());
        assert!(config.join_sentences.is_none());
        assert!(config.use_project_config.is_none());
    }

    #[test]
    fn from_toml_str_parses_slb_section() {
        let toml = r#"
[slb]
width = 100
use_project_config = false
rules = ["semicolon", "trailing"]
join_sentences = true
allow_word_break = true
extensions = ["rs", "md"]
exclude = ["target"]
abbreviations = ["approx."]
clause_starters = ["meanwhile"]
directive_prefixes = ["todo"]
preserve_lowercase = ["ffmpeg"]
"#;
        let config = SlbConfig::from_toml_str(toml).expect("config should parse");
        assert_eq!(config.width, Some(100));
        assert_eq!(config.use_project_config, Some(false));
        assert_eq!(
            config.rules,
            Some(vec!["semicolon".to_string(), "trailing".to_string()])
        );
        assert_eq!(config.join_sentences, Some(true));
        assert_eq!(config.allow_word_break, Some(true));
        assert_eq!(config.extensions, Some(vec!["rs".to_string(), "md".to_string()]));
        assert_eq!(config.exclude, vec!["target"]);
        assert_eq!(config.clause_starters, vec!["meanwhile"]);
    }

    #[test]
    fn from_repo_toml_str_parses_top_level_fields() {
        let toml = r#"
width = 90
exclude = ["tests/fixtures"]
join_sentences = false
strict = true
"#;
        let config = SlbConfig::from_repo_toml_str(toml).expect("repo config should parse");
        assert_eq!(config.width, Some(90));
        assert_eq!(config.exclude, vec!["tests/fixtures"]);
        assert_eq!(config.join_sentences, Some(false));
        assert_eq!(config.strict, Some(true));
    }

    #[test]
    fn from_repo_toml_str_rejects_unknown_fields() {
        assert!(SlbConfig::from_repo_toml_str("unknown_key = true\n").is_err());
    }

    #[test]
    fn from_toml_str_ignores_other_sections() {
        let config = SlbConfig::from_toml_str("[dots]\ndebug = true\n").expect("config should parse");
        assert!(config.width.is_none());
    }

    #[test]
    fn from_toml_str_invalid_toml_returns_error() {
        assert!(SlbConfig::from_toml_str("[slb\nwidth = ").is_err());
    }

    #[test]
    fn extend_defaults_adds_lowercased_unique_values() {
        let values = extend_defaults(&["a", "b"], vec!["B".to_string(), " c ".to_string(), String::new()]);
        assert_eq!(values, vec!["a", "b", "c"]);
    }
}

#[cfg(test)]
mod test_config_from_args {
    use clap::Parser;

    use super::*;

    #[test]
    fn cli_rules_and_width_override_defaults() {
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let args = Args::try_parse_from([
            "slb",
            "--rules",
            "semicolon,em-dash",
            "--width",
            "80",
            "--exclude",
            "docs",
            temp.path().to_str().expect("temp path should be unicode"),
        ])
        .expect("arguments should parse");
        let config = Config::from_args(&args).expect("config should build");
        assert!(config.rules.semicolon);
        assert!(config.rules.em_dash);
        assert!(!config.rules.trailing_comment);
        assert_eq!(config.width, Some(80));
        // The fixture config sets exclude = ["target"], and the command line value adds to it.
        assert_eq!(config.exclude, vec!["target", "docs"]);
        assert!(config.project_width);
    }

    /// During tests the user config resolves to `crates/common/tests/fixtures/sample_config.toml`,
    /// whose `[slb]` section sets `exclude = ["target"]`, `clause_starters = ["meanwhile"]`,
    /// and `abbreviations = ["approx."]`.
    #[test]
    fn fixture_config_values_are_merged_with_defaults() {
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let args = Args::try_parse_from([
            "slb",
            "--extensions",
            ".RS",
            temp.path().to_str().expect("temp path should be unicode"),
        ])
        .expect("arguments should parse");
        let config = Config::from_args(&args).expect("config should build");
        // The fixture config lists every rule except the opt-in trailing comment rule.
        assert_eq!(config.rules, RuleSet::DEFAULT);
        assert_eq!(config.exclude, vec!["target"]);
        assert_eq!(config.extensions, vec!["rs"]);
        assert_eq!(config.clause_starters, vec!["meanwhile"]);
        assert!(config.abbreviations.contains(&"e.g.".to_string()));
        assert!(config.abbreviations.contains(&"approx.".to_string()));
        assert_eq!(
            config.abbreviations.iter().filter(|value| *value == "approx.").count(),
            1
        );
        assert_eq!(config.width, Some(110));
    }

    #[test]
    fn ignore_project_config_flag_disables_discovery() {
        let temp = tempfile::tempdir().expect("temp dir should be created");
        let args = Args::try_parse_from(["slb", "-i", temp.path().to_str().expect("temp path should be unicode")])
            .expect("arguments should parse");
        let config = Config::from_args(&args).expect("config should build");
        assert!(!config.project_width);
        let options = config.format_options(90);
        assert_eq!(options.max_width, 90);
    }
}

#[cfg(test)]
mod test_config_merge {
    use clap::Parser;

    use super::*;

    /// Build a config from arguments and an explicit user config, without reading any config file.
    fn config(arguments: &[&str], toml: &str) -> Result<Config> {
        let args = Args::try_parse_from(arguments).expect("arguments should parse");
        let user_config = SlbConfig::from_toml_str(toml).expect("user config should parse");
        let line_selection = parse_line_selection(&args)?;
        Config::from_args_and_configs(&args, user_config, None, line_selection)
    }

    /// Build a config from arguments, a user config, and a repository config.
    fn config_with_repo(arguments: &[&str], user_toml: &str, repo_toml: &str) -> Result<Config> {
        let args = Args::try_parse_from(arguments).expect("arguments should parse");
        let user_config = SlbConfig::from_toml_str(user_toml).expect("user config should parse");
        let repo_settings = SlbConfig::from_repo_toml_str(repo_toml).expect("repo config should parse");
        let repo_config = RepoConfig {
            path: PathBuf::from("/repo/slb.toml"),
            root: PathBuf::from("/repo"),
            settings: repo_settings,
        };
        let line_selection = parse_line_selection(&args)?;
        Config::from_args_and_configs(&args, user_config, Some(repo_config), line_selection)
    }

    #[test]
    fn an_empty_user_config_gives_the_built_in_defaults() {
        let config = config(&["slb"], "").expect("config should build");
        assert_eq!(config.rules, RuleSet::DEFAULT);
        assert!(!config.rules.trailing_comment);
        assert_eq!(config.exclude, cli_tools_common::strings_from(DEFAULT_EXCLUDES));
        assert_eq!(config.extensions, [] as [String; 0]);
        assert!(config.width.is_none());
        assert!(config.project_width);
        assert!(!config.join_sentences);
        assert!(!config.allow_word_break);
        assert_eq!(config.clause_starters, [] as [String; 0]);
        assert_eq!(
            config.abbreviations,
            cli_tools_common::strings_from(DEFAULT_ABBREVIATIONS)
        );
    }

    #[test]
    fn the_user_config_rules_are_used_when_no_rules_option_is_given() {
        let config = config(&["slb"], "[slb]\nrules = [\"semicolon\", \"em-dash\"]\n").expect("config should build");
        assert!(config.rules.semicolon);
        assert!(config.rules.em_dash);
        assert!(!config.rules.line_too_long);
        assert!(!config.rules.trailing_comment);
    }

    #[test]
    fn the_rules_option_wins_over_the_user_config() {
        let config =
            config(&["slb", "--rules", "trailing"], "[slb]\nrules = [\"semicolon\"]\n").expect("config should build");
        assert!(config.rules.trailing_comment);
        assert!(!config.rules.semicolon);
    }

    #[test]
    fn an_unknown_rule_in_the_user_config_is_an_error() {
        let error = config(&["slb"], "[slb]\nrules = [\"bogus\"]\n").expect_err("an unknown rule should fail");
        assert!(format!("{error:#}").contains("Unknown rule in config file: 'bogus'"));
    }

    #[test]
    fn the_user_config_excludes_replace_the_defaults() {
        let config = config(&["slb"], "[slb]\nexclude = [\"generated\"]\n").expect("config should build");
        assert_eq!(config.exclude, vec!["generated"]);

        let overridden = config_with_exclude_option();
        assert_eq!(overridden.exclude, vec!["generated", "docs"]);
    }

    #[test]
    fn a_command_line_exclude_adds_to_the_built_in_defaults() {
        let config = config(&["slb", "--exclude", "docs"], "").expect("config should build");
        assert!(config.exclude.contains(&"target".to_string()));
        assert!(config.exclude.contains(&"node_modules".to_string()));
        assert_eq!(config.exclude.last(), Some(&"docs".to_string()));
    }

    #[test]
    fn a_command_line_exclude_already_in_the_list_is_not_repeated() {
        let config = config(&["slb", "--exclude", "target"], "").expect("config should build");
        assert_eq!(config.exclude, cli_tools_common::strings_from(DEFAULT_EXCLUDES));
    }

    #[test]
    fn the_trailing_flag_adds_the_trailing_comment_rule() {
        let default_rules = config(&["slb", "--trailing"], "").expect("config should build");
        assert_eq!(default_rules.rules, RuleSet::ALL);

        let with_rules = config(&["slb", "--rules", "semicolon", "--trailing"], "").expect("config should build");
        assert!(with_rules.rules.semicolon);
        assert!(with_rules.rules.trailing_comment);
        assert!(!with_rules.rules.line_too_long);
    }

    #[test]
    fn gitignore_is_used_unless_turned_off() {
        assert!(config(&["slb"], "").expect("config should build").use_gitignore);
        assert!(
            !config(&["slb", "--no-ignore"], "")
                .expect("config should build")
                .use_gitignore
        );
        assert!(
            !config(&["slb"], "[slb]\nuse_gitignore = false\n")
                .expect("config should build")
                .use_gitignore
        );
    }

    #[test]
    fn strict_is_enabled_by_the_flag_or_the_config() {
        assert!(!config(&["slb"], "").expect("config should build").strict);
        assert!(config(&["slb", "--strict"], "").expect("config should build").strict);
        assert!(
            config(&["slb"], "[slb]\nstrict = true\n")
                .expect("config should build")
                .strict
        );
    }

    /// Config with an exclude given on the command line and another one in the user config.
    fn config_with_exclude_option() -> Config {
        config(&["slb", "--exclude", "docs"], "[slb]\nexclude = [\"generated\"]\n").expect("config should build")
    }

    #[test]
    fn the_user_config_width_and_flags_are_merged() {
        let config = config(
            &["slb"],
            "[slb]\nwidth = 100\njoin_sentences = true\nallow_word_break = true\nuse_project_config = false\nverbose = true\n",
        )
        .expect("config should build");
        assert_eq!(config.width, Some(100));
        assert!(config.join_sentences);
        assert!(config.allow_word_break);
        assert!(!config.project_width);
        assert!(config.verbose);
    }

    #[test]
    fn the_width_option_wins_over_the_user_config() {
        let config = config(&["slb", "--width", "80"], "[slb]\nwidth = 100\n").expect("config should build");
        assert_eq!(config.width, Some(80));
    }

    #[test]
    fn extensions_from_the_user_config_are_normalized() {
        let config = config(&["slb"], "[slb]\nextensions = [\".RS\", \"MD\"]\n").expect("config should build");
        assert_eq!(config.extensions, vec!["rs", "md"]);
    }

    #[test]
    fn the_format_options_carry_the_merged_values() {
        let config = config(
            &["slb"],
            "[slb]\nclause_starters = [\"meanwhile\"]\nabbreviations = [\"approx.\"]\npreserve_lowercase = [\"ffmpeg\"]\n",
        )
        .expect("config should build");
        let options = config.format_options(95);
        assert_eq!(options.max_width, 95);
        assert_eq!(options.tab_width, DEFAULT_TAB_WIDTH);
        assert_eq!(options.clause_starters, vec!["meanwhile"]);
        assert!(options.abbreviations.contains(&"approx.".to_string()));
        assert!(options.preserve_lowercase.contains(&"ffmpeg".to_string()));
        assert_eq!(options.rules, RuleSet::DEFAULT);
    }

    #[test]
    fn repo_config_overrides_user_config_and_cli_wins_over_both() {
        let user = "[slb]\nwidth = 110\njoin_sentences = true\nallow_word_break = true\nstrict = false\nrules = [\"semicolon\"]\nextensions = [\"rs\"]\n";
        let repo = "width = 90\njoin_sentences = false\nstrict = true\nrules = [\"too-long\", \"em-dash\"]\nextensions = [\"md\"]\n";

        let merged = config_with_repo(&["slb"], user, repo).expect("config should build");
        assert_eq!(merged.width, Some(90));
        assert!(merged.width_from_repo);
        assert!(!merged.join_sentences);
        assert!(merged.allow_word_break);
        assert!(merged.strict);
        assert!(merged.rules.line_too_long);
        assert!(merged.rules.em_dash);
        assert!(!merged.rules.semicolon);
        assert_eq!(merged.extensions, vec!["md"]);

        let cli_wins = config_with_repo(
            &[
                "slb",
                "--width",
                "75",
                "--join-sentences",
                "--rules",
                "trailing",
                "--extensions",
                "py",
            ],
            user,
            repo,
        )
        .expect("config should build");
        assert_eq!(cli_wins.width, Some(75));
        assert!(!cli_wins.width_from_repo);
        assert!(cli_wins.join_sentences);
        assert!(cli_wins.rules.trailing_comment);
        assert!(!cli_wins.rules.line_too_long);
        assert_eq!(cli_wins.extensions, vec!["py"]);
    }

    #[test]
    fn repo_config_excludes_add_to_user_and_default_excludes() {
        let with_defaults =
            config_with_repo(&["slb"], "", "exclude = [\"tests/fixtures\"]\n").expect("config should build");
        assert!(with_defaults.exclude.contains(&"target".to_string()));
        assert!(with_defaults.exclude.contains(&"tests/fixtures".to_string()));

        let with_user = config_with_repo(
            &["slb", "--exclude", "docs"],
            "[slb]\nexclude = [\"generated\"]\n",
            "exclude = [\"tests/fixtures\", \"generated\"]\n",
        )
        .expect("config should build");
        assert_eq!(with_user.exclude, vec!["generated", "tests/fixtures", "docs"]);
    }

    #[test]
    fn repo_config_additive_lists_combine_with_user_config() {
        let merged = config_with_repo(
            &["slb"],
            "[slb]\nabbreviations = [\"approx.\"]\nclause_starters = [\"meanwhile\"]\npreserve_lowercase = [\"ffmpeg\"]\n",
            "abbreviations = [\"cf.\"]\nclause_starters = [\"nonetheless\"]\npreserve_lowercase = [\"ffprobe\"]\n",
        )
        .expect("config should build");
        assert!(merged.abbreviations.contains(&"approx.".to_string()));
        assert!(merged.abbreviations.contains(&"cf.".to_string()));
        assert_eq!(merged.clause_starters, vec!["meanwhile", "nonetheless"]);
        assert!(merged.preserve_lowercase.contains(&"ffmpeg".to_string()));
        assert!(merged.preserve_lowercase.contains(&"ffprobe".to_string()));
    }
}

#[cfg(test)]
mod test_config_line_selection {
    use clap::Parser;

    use super::*;

    /// Build the config, reporting a rejected argument the same way a failure to build it is reported.
    fn config_from(arguments: &[&str]) -> Result<Config> {
        let args = Args::try_parse_from(arguments).map_err(|error| anyhow::anyhow!("{error}"))?;
        Config::from_args(&args)
    }

    #[test]
    fn no_line_selection_leaves_the_options_unrestricted() {
        let config = config_from(&["slb"]).expect("config should build");
        assert!(config.line_selection.is_empty());
        assert!(config.format_options(120).line_ranges.is_empty());
    }

    #[test]
    fn plain_ranges_reach_the_format_options() {
        let config = config_from(&["slb", "--lines", "10-25,40"]).expect("config should build");
        let options = config.format_options(120);
        assert!(options.line_ranges.contains_line(10));
        assert!(options.line_ranges.contains_line(40));
        assert!(!options.line_ranges.contains_line(30));
    }

    #[test]
    fn a_comma_separates_several_values() {
        let config = config_from(&["slb", "--lines", "5", "--lines", "9"]).expect("config should build");
        let options = config.format_options(120);
        assert!(options.line_ranges.contains_line(5));
        assert!(options.line_ranges.contains_line(9));
        assert!(!options.line_ranges.contains_line(7));
    }

    #[test]
    fn a_location_keeps_the_plain_ranges_empty() {
        let config = config_from(&["slb", "--lines", "README.md:3"]).expect("config should build");
        assert!(config.format_options(120).line_ranges.is_empty());
        assert!(!config.line_selection.is_empty());
        assert_eq!(config.line_selection.paths().len(), 1);
    }

    #[test]
    fn a_line_range_that_cannot_be_parsed_is_refused_by_the_argument_parser() {
        assert!(config_from(&["slb", "--lines", "abc"]).is_err());
        assert!(config_from(&["slb", "--lines", "0"]).is_err());
    }

    #[test]
    fn a_location_is_refused_with_stdin() {
        assert!(config_from(&["slb", "--stdin", "--type", "rust", "--lines", "README.md:3"]).is_err());
        assert!(config_from(&["slb", "--stdin", "--type", "rust", "--lines", "3"]).is_ok());
    }
}

#[cfg(test)]
mod test_repo_config_discovery {
    use clap::Parser;
    use tempfile::TempDir;

    use super::*;

    /// Write a file inside the temporary directory, creating parent directories as needed.
    fn write_file(directory: &TempDir, relative: &str, content: &str) -> PathBuf {
        let path = directory.path().join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("parent directories should be created");
        }
        fs::write(&path, content).expect("file should be written");
        path
    }

    #[test]
    fn finds_slb_toml_in_directory_and_prefers_it_over_dotfile() {
        let directory = TempDir::new().expect("temp dir should be created");
        write_file(&directory, "slb.toml", "width = 90\n");
        write_file(&directory, ".slb.toml", "width = 80\n");

        let found = find_repo_config(directory.path()).expect("slb.toml should be found");
        assert_eq!(found, directory.path().join("slb.toml"));
    }

    #[test]
    fn finds_dot_slb_toml_when_slb_toml_is_absent() {
        let directory = TempDir::new().expect("temp dir should be created");
        write_file(&directory, ".slb.toml", "width = 85\n");

        let found = find_repo_config(directory.path()).expect(".slb.toml should be found");
        assert_eq!(found, directory.path().join(".slb.toml"));
    }

    #[test]
    fn walks_up_to_git_root_and_stops_there() {
        let directory = TempDir::new().expect("temp dir should be created");
        write_file(&directory, "slb.toml", "width = 70\n");
        fs::create_dir_all(directory.path().join("repo/.git")).expect("git dir should be created");
        fs::create_dir_all(directory.path().join("repo/crates/sub")).expect("sub dir should be created");

        assert!(
            find_repo_config(&directory.path().join("repo/crates/sub")).is_none(),
            "discovery must stop at the .git boundary"
        );

        let repo_config = write_file(&directory, "repo/slb.toml", "width = 95\n");
        let found = find_repo_config(&directory.path().join("repo/crates/sub")).expect("repo slb.toml should be found");
        assert_eq!(found, repo_config);
    }

    #[test]
    fn stops_at_git_file_for_worktrees_and_submodules() {
        let directory = TempDir::new().expect("temp dir should be created");
        write_file(&directory, "slb.toml", "width = 70\n");
        write_file(&directory, "worktree/.git", "gitdir: ../main/.git/worktrees/wt\n");
        fs::create_dir_all(directory.path().join("worktree/src")).expect("src dir should be created");

        assert!(find_repo_config(&directory.path().join("worktree/src")).is_none());
    }

    #[test]
    fn explicit_config_option_loads_file_and_errors_when_missing() {
        let directory = TempDir::new().expect("temp dir should be created");
        let config_path = write_file(&directory, "custom.toml", "width = 88\nexclude = [\"generated\"]\n");
        let args = Args::try_parse_from(["slb", "--config", config_path.to_str().expect("path should be unicode")])
            .expect("arguments should parse");
        let config = Config::from_args(&args).expect("explicit config should load");
        assert_eq!(config.width, Some(88));
        assert!(config.width_from_repo);
        assert!(config.exclude.contains(&"generated".to_string()));
        assert!(config.repo_config_path.is_some());

        let missing = directory.path().join("missing.toml");
        let bad_args = Args::try_parse_from(["slb", "--config", missing.to_str().expect("path should be unicode")])
            .expect("arguments should parse");
        assert!(Config::from_args(&bad_args).is_err());
    }
}
