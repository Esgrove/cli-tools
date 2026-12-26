//! User configuration handling for filefind.
//!
//! Configuration is read from `~/.config/filefind.toml`,
//! or from the file named by the `FILEFIND_CONFIG` environment variable.
//! The `FILEFIND_DB` environment variable overrides the index database path.

use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use anyhow::{Context, Result};
#[cfg(feature = "clap")]
use clap::ValueEnum;
use serde::Deserialize;
use tracing::warn;
#[cfg(feature = "logging")]
use tracing_subscriber::filter::LevelFilter;

const PROJECT_NAME: &str = "filefind";

/// Environment variable naming a config file to use instead of `~/.config/filefind.toml`.
///
/// Tests and other tools use it to point filefind at a separate config and database.
pub const CONFIG_PATH_ENV: &str = "FILEFIND_CONFIG";

/// Environment variable naming the index database to use instead of the configured or default one.
///
/// Tests of tools that update the index use it to keep away from the user's real index.
pub const DATABASE_PATH_ENV: &str = "FILEFIND_DB";

/// Path to the user configuration file.
pub static CONFIG_PATH: LazyLock<Option<PathBuf>> =
    LazyLock::new(|| resolve_config_path(std::env::var_os(CONFIG_PATH_ENV), dirs::home_dir()));

/// Path to the default database file.
pub static DATABASE_PATH: LazyLock<PathBuf> = LazyLock::new(|| {
    dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(PROJECT_NAME)
        .join(format!("{PROJECT_NAME}.redb"))
});

/// Root configuration structure that wraps all sections.
#[derive(Debug, Default, Clone, Deserialize)]
pub struct UserConfig {
    /// Daemon process configuration.
    #[serde(default)]
    pub daemon: DaemonConfig,
    /// CLI search tool configuration.
    #[serde(default)]
    pub cli: CliConfig,
    /// Web UI server configuration.
    #[serde(default)]
    pub web: WebConfig,
}

/// Configuration for the daemon process.
#[derive(Debug, Clone, Deserialize)]
pub struct DaemonConfig {
    /// Paths to index.
    ///
    /// Can include:
    /// - Drive letters (e.g., "C:", "D:") - will use fast MFT scanning for NTFS
    /// - Specific directories (e.g., "C:\\Users", "D:\\Projects")
    /// - Network paths (e.g., "\\\\server\\share", "Z:")
    ///
    /// If empty, all available NTFS drives will be auto-detected and indexed.
    /// Network paths are automatically detected and handled appropriately.
    #[serde(default)]
    pub paths: Vec<String>,

    /// Directories to exclude from indexing.
    ///
    /// A config without this key gets the default list, and an empty list excludes nothing.
    #[serde(default = "default_exclude")]
    pub exclude: Vec<String>,

    /// File patterns to exclude (glob syntax).
    #[serde(default)]
    pub exclude_patterns: Vec<String>,

    /// Rescan interval for non-NTFS/network drives in seconds.
    #[serde(default = "default_scan_interval_seconds", alias = "scan_interval")]
    pub scan_interval_seconds: u64,

    /// Log level.
    #[serde(default)]
    pub log_level: LogLevel,

    /// Verbose output
    #[serde(default)]
    pub verbose: bool,

    /// Database file path.
    #[serde(default)]
    pub database_path: Option<PathBuf>,

    /// Manual path mappings from UNC prefix to mapped drive letter.
    ///
    /// Each entry is a `[unc_prefix, drive_letter]` pair.
    /// Used by the CLI to display search results with mapped drive letter paths
    /// instead of UNC paths. The database always stores the real UNC paths
    /// so the daemon can access them from an elevated process.
    ///
    /// Auto-detection via Win32 API is attempted first for drive letters in the configured paths.
    /// Manual mappings here take priority over auto-detected ones.
    ///
    /// Example: `[["\\\\192.168.1.106\\Home", "X"], ["\\\\server\\share", "Z"]]`
    /// This will display `X:\Data\file.txt` instead of `\\192.168.1.106\Home\Data\file.txt`.
    #[serde(default)]
    pub path_mappings: Vec<PathMapping>,

    /// Force clean scan (delete existing entries before inserting new ones).
    /// When false (default), uses incremental UPSERT which is faster
    /// but may leave stale entries for moved/deleted files.
    /// Clean scan is always performed automatically if the database is empty.
    #[serde(default)]
    pub force_clean_scan: bool,
}

/// Configuration for the CLI tool.
#[derive(Debug, Clone, Deserialize)]
pub struct CliConfig {
    /// Default output format.
    #[serde(default = "default_format")]
    pub format: OutputFormat,

    /// Maximum number of results to show (0 = unlimited).
    #[serde(default = "default_max_results")]
    pub max_results: usize,

    /// Enable colored output.
    #[serde(default = "default_true")]
    pub color: bool,

    /// Case-sensitive search by default.
    #[serde(default)]
    pub case_sensitive: bool,

    /// Emit OSC 8 terminal hyperlinks so result paths can be opened with a modifier click.
    #[serde(default)]
    pub hyperlinks: HyperlinkMode,

    /// URI scheme used for terminal hyperlinks.
    ///
    /// `file` (the default) lets the operating system open each path with its registered default application.
    /// Any other value is emitted verbatim as `<scheme>://<path>`,
    /// which allows routing clicks to a custom protocol handler.
    #[serde(default = "default_hyperlink_scheme")]
    pub hyperlink_scheme: String,
}

/// Configuration for the embedded and standalone web dashboard server.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct WebConfig {
    /// Whether `filefindd` starts the embedded web dashboard automatically.
    #[serde(default)]
    pub enabled: bool,

    /// Host address to bind the HTTP server to (loopback by default).
    #[serde(default = "default_web_host")]
    pub host: String,

    /// TCP port to listen on for the web dashboard.
    #[serde(default = "default_web_port")]
    pub port: u16,

    /// Whether `filefind web` opens the browser automatically unless `--no-open` is passed.
    #[serde(default = "default_true")]
    pub open_browser: bool,

    /// Default number of results per page in the web search view (clamped to 1..=500).
    #[serde(default = "default_web_page_size")]
    pub page_size: usize,

    /// Whether destructive file actions (trash and move) are allowed from the web UI.
    #[serde(default = "default_true")]
    pub allow_mutations: bool,
}

/// A manual mapping from a UNC path prefix to a mapped drive letter.
#[derive(Debug, Clone)]
pub struct PathMapping {
    /// UNC path prefix (e.g., `\\192.168.1.106\Home`).
    pub unc: String,

    /// Mapped drive letter (e.g., `X`).
    pub drive: String,
}

/// Output format for search results.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OutputFormat {
    /// Simple list of paths without type or size information.
    #[serde(alias = "simple")]
    List,
    /// File names only, without full path.
    Name,
    /// Files grouped by directory (default).
    #[default]
    Grouped,
    /// Detailed info with size.
    Info,
}

/// When to emit OSC 8 terminal hyperlinks for result paths.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize)]
#[cfg_attr(feature = "clap", derive(ValueEnum))]
#[serde(rename_all = "lowercase")]
pub enum HyperlinkMode {
    /// Emit hyperlinks only when the output goes to a terminal known to support OSC 8 (default).
    #[default]
    Auto,
    /// Always emit hyperlinks, even when the output is redirected.
    Always,
    /// Never emit hyperlinks.
    Never,
}

/// Log level for the daemon.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[cfg_attr(feature = "clap", derive(ValueEnum))]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    /// Error messages only.
    Error,
    /// Warnings and errors.
    Warn,
    /// Informational messages.
    #[default]
    Info,
    /// Debug messages.
    Debug,
    /// Trace messages.
    Trace,
}

impl UserConfig {
    /// Load configuration from the default config file path.
    ///
    /// Returns default configuration if the file doesn't exist or can't be parsed.
    #[must_use]
    pub fn load() -> Self {
        Self::load_from_path(CONFIG_PATH.as_deref())
    }

    /// Load configuration strictly from `FILEFIND_CONFIG` or `~/.config/filefind.toml`.
    ///
    /// Returns default configuration when the config file does not exist,
    /// and returns an error when an existing config file cannot be read or contains malformed TOML.
    ///
    /// # Errors
    /// Returns an error if an existing configuration file cannot be read or parsed.
    pub fn load_strict() -> Result<Self> {
        let resolved = resolve_config_path(std::env::var_os(CONFIG_PATH_ENV), dirs::home_dir());
        Self::load_from_path_strict(resolved.as_deref())
    }

    /// Load configuration from a specific path.
    ///
    /// Returns default configuration if the file doesn't exist or can't be parsed.
    #[must_use]
    pub fn load_from_path(path: Option<&std::path::Path>) -> Self {
        match Self::load_from_path_strict(path) {
            Ok(config) => config,
            Err(error) => {
                warn!("{error:#}");
                Self::default()
            }
        }
    }

    /// Load configuration strictly from a specific path.
    ///
    /// Returns default configuration when `path` is `None` or does not exist.
    ///
    /// # Errors
    /// Returns an error if the file exists but cannot be read or parsed as valid TOML.
    pub fn load_from_path_strict(path: Option<&std::path::Path>) -> Result<Self> {
        let Some(path) = path else {
            return Ok(Self::default());
        };
        if !path.exists() {
            return Ok(Self::default());
        }

        let config_string =
            fs::read_to_string(path).with_context(|| format!("Failed to read config file {}", path.display()))?;
        toml::from_str(&config_string).with_context(|| format!("Failed to parse config file {}", path.display()))
    }

    /// Get the database path from `FILEFIND_DB`, the configured path, or the default, in that order.
    #[must_use]
    pub fn database_path(&self) -> PathBuf {
        resolve_database_path(
            std::env::var_os(DATABASE_PATH_ENV),
            self.daemon.database_path.as_deref(),
        )
    }

    /// Return the configuration file path that filefind expects to read, even if it does not exist yet.
    #[must_use]
    pub fn expected_config_path() -> PathBuf {
        if let Some(override_path) = std::env::var_os(CONFIG_PATH_ENV).filter(|value| !value.is_empty()) {
            return PathBuf::from(override_path);
        }
        dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("~"))
            .join(".config")
            .join(format!("{PROJECT_NAME}.toml"))
    }
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            paths: Vec::new(),
            exclude: default_exclude(),
            exclude_patterns: Vec::new(),
            scan_interval_seconds: default_scan_interval_seconds(),
            log_level: LogLevel::default(),
            verbose: false,
            database_path: None,
            path_mappings: Vec::new(),
            force_clean_scan: false,
        }
    }
}

impl Default for CliConfig {
    fn default() -> Self {
        Self {
            format: OutputFormat::default(),
            max_results: default_max_results(),
            color: true,
            case_sensitive: false,
            hyperlinks: HyperlinkMode::default(),
            hyperlink_scheme: default_hyperlink_scheme(),
        }
    }
}

impl WebConfig {
    /// Return `page_size` clamped into the supported range `1..=500`.
    #[must_use]
    pub fn normalized_page_size(&self) -> usize {
        self.page_size.clamp(1, 500)
    }

    /// Format the configured host and port as a bind address string.
    ///
    /// Wraps bare IPv6 hosts containing `:` in brackets so `SocketAddr` parsing succeeds.
    #[must_use]
    pub fn bind_address(&self) -> String {
        let host = self.host.trim();
        if host.contains(':') && !host.starts_with('[') && !host.ends_with(']') {
            format!("[{host}]:{}", self.port)
        } else {
            format!("{host}:{}", self.port)
        }
    }

    /// Format the local HTTP URL for opening the dashboard in a browser.
    #[must_use]
    pub fn url(&self) -> String {
        format!("http://{}", self.bind_address())
    }
}

impl Default for WebConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            host: default_web_host(),
            port: default_web_port(),
            open_browser: true,
            page_size: default_web_page_size(),
            allow_mutations: true,
        }
    }
}

impl fmt::Display for PathMapping {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} -> {}", self.unc, self.drive)
    }
}

impl<'de> Deserialize<'de> for PathMapping {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let [unc, drive] = <[String; 2]>::deserialize(deserializer)?;
        Ok(Self { unc, drive })
    }
}

impl std::fmt::Display for OutputFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::List => write!(f, "list"),
            Self::Name => write!(f, "name"),
            Self::Grouped => write!(f, "grouped"),
            Self::Info => write!(f, "info"),
        }
    }
}

impl std::str::FromStr for OutputFormat {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "list" | "simple" => Ok(Self::List),
            "name" => Ok(Self::Name),
            "grouped" => Ok(Self::Grouped),
            "info" => Ok(Self::Info),
            _ => Err(format!("Unknown output format: {s}")),
        }
    }
}

impl std::fmt::Display for HyperlinkMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Auto => write!(f, "auto"),
            Self::Always => write!(f, "always"),
            Self::Never => write!(f, "never"),
        }
    }
}

impl std::str::FromStr for HyperlinkMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "always" => Ok(Self::Always),
            "never" => Ok(Self::Never),
            _ => Err(format!("Unknown hyperlink mode: {s}")),
        }
    }
}

impl LogLevel {
    /// Convert to a tracing filter string.
    #[must_use]
    pub const fn as_filter_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warn => "warn",
            Self::Info => "info",
            Self::Debug => "debug",
            Self::Trace => "trace",
        }
    }

    /// Convert to a tracing `LevelFilter`.
    #[cfg(feature = "logging")]
    #[must_use]
    pub const fn to_level_filter(self) -> LevelFilter {
        match self {
            Self::Error => LevelFilter::ERROR,
            Self::Warn => LevelFilter::WARN,
            Self::Info => LevelFilter::INFO,
            Self::Debug => LevelFilter::DEBUG,
            Self::Trace => LevelFilter::TRACE,
        }
    }
}

impl std::fmt::Display for LogLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.as_filter_str())
    }
}

impl std::str::FromStr for LogLevel {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "error" => Ok(Self::Error),
            "warn" | "warning" => Ok(Self::Warn),
            "info" => Ok(Self::Info),
            "debug" => Ok(Self::Debug),
            "trace" => Ok(Self::Trace),
            _ => Err(format!("Unknown log level: {s}")),
        }
    }
}

#[cfg(feature = "logging")]
impl From<LogLevel> for LevelFilter {
    fn from(level: LogLevel) -> Self {
        level.to_level_filter()
    }
}

/// Default rescan interval in seconds for non-NTFS volumes.
const fn default_scan_interval_seconds() -> u64 {
    3600
}

/// Default directories to exclude from indexing.
fn default_exclude() -> Vec<String> {
    ["C:\\Windows", "C:\\$Recycle.Bin", "C:\\System Volume Information"]
        .map(String::from)
        .to_vec()
}

/// Default output format for search results.
const fn default_format() -> OutputFormat {
    OutputFormat::Grouped
}

/// Default maximum number of results to display (0 means unlimited).
const fn default_max_results() -> usize {
    0
}

/// Default boolean value for config flags that default to enabled.
const fn default_true() -> bool {
    true
}

/// Default URI scheme for terminal hyperlinks.
fn default_hyperlink_scheme() -> String {
    String::from("file")
}

/// Default loopback host address for the web dashboard server.
fn default_web_host() -> String {
    String::from("127.0.0.1")
}

/// Default TCP port for the web dashboard server.
const fn default_web_port() -> u16 {
    7878
}

/// Default results per page in the web search interface.
const fn default_web_page_size() -> usize {
    100
}

/// Resolve the index database path from the `FILEFIND_DB` value and the configured path.
///
/// A non-empty override wins, then the configured path, then the default path in the local data directory.
fn resolve_database_path(override_path: Option<OsString>, configured_path: Option<&Path>) -> PathBuf {
    override_path
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| configured_path.map(Path::to_path_buf))
        .unwrap_or_else(|| DATABASE_PATH.clone())
}

/// Resolve the config file from the `FILEFIND_CONFIG` value and the home directory.
///
/// A non-empty override is used when the file exists, otherwise `~/.config/filefind.toml` is used when it exists.
fn resolve_config_path(override_path: Option<OsString>, home_dir: Option<PathBuf>) -> Option<PathBuf> {
    if let Some(override_path) = override_path.filter(|value| !value.is_empty()) {
        let config_path = PathBuf::from(override_path);
        return config_path.exists().then_some(config_path);
    }
    let config_path = home_dir?.join(".config").join(format!("{PROJECT_NAME}.toml"));
    config_path.exists().then_some(config_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::NamedTempFile;

    #[test]
    fn test_default_config() {
        let config = UserConfig::default();
        assert_eq!(config.daemon.paths, [] as [std::string::String; 0]);
        assert_eq!(config.daemon.scan_interval_seconds, 3600);
        assert_eq!(config.cli.max_results, 0);
        assert!(config.cli.color);
        assert_eq!(config.cli.format, OutputFormat::Grouped);
    }

    #[test]
    fn test_daemon_config_default() {
        let config = DaemonConfig::default();

        assert_eq!(config.paths, [] as [std::string::String; 0]);
        assert_ne!(config.exclude, [] as [std::string::String; 0]); // Has default exclusions
        assert_eq!(config.exclude_patterns, [] as [std::string::String; 0]);
        assert_eq!(config.scan_interval_seconds, 3600);
        assert_eq!(config.log_level, LogLevel::Info);
        assert!(!config.verbose);
        assert!(config.database_path.is_none());
        assert!(!config.force_clean_scan);

        // Verify default exclusions
        assert!(config.exclude.contains(&"C:\\Windows".to_string()));
        assert!(config.exclude.contains(&"C:\\$Recycle.Bin".to_string()));
        assert!(config.exclude.contains(&"C:\\System Volume Information".to_string()));
    }

    #[test]
    fn test_cli_config_default() {
        let config = CliConfig::default();

        assert_eq!(config.format, OutputFormat::Grouped);
        assert_eq!(config.max_results, 0);
        assert!(config.color);
        assert!(!config.case_sensitive);
        assert_eq!(config.hyperlinks, HyperlinkMode::Auto);
        assert_eq!(config.hyperlink_scheme, "file");
    }

    #[test]
    fn test_hyperlink_mode_display() {
        assert_eq!(HyperlinkMode::Auto.to_string(), "auto");
        assert_eq!(HyperlinkMode::Always.to_string(), "always");
        assert_eq!(HyperlinkMode::Never.to_string(), "never");
    }

    #[test]
    fn test_hyperlink_mode_from_str() {
        assert_eq!("auto".parse::<HyperlinkMode>(), Ok(HyperlinkMode::Auto));
        assert_eq!("ALWAYS".parse::<HyperlinkMode>(), Ok(HyperlinkMode::Always));
        assert_eq!("Never".parse::<HyperlinkMode>(), Ok(HyperlinkMode::Never));
        assert!("sometimes".parse::<HyperlinkMode>().is_err());
    }

    #[test]
    fn test_load_config_with_hyperlink_settings() {
        let mut temp_file = NamedTempFile::new().expect("create temp file");

        let config_content = "[cli]\nhyperlinks = \"always\"\nhyperlink_scheme = \"vlc\"\n";
        temp_file.write_all(config_content.as_bytes()).expect("write config");

        let config = UserConfig::load_from_path(Some(temp_file.path()));

        assert_eq!(config.cli.hyperlinks, HyperlinkMode::Always);
        assert_eq!(config.cli.hyperlink_scheme, "vlc");
    }

    #[test]
    fn test_load_nonexistent_config() {
        let config = UserConfig::load_from_path(Some(std::path::Path::new("/nonexistent/path.toml")));
        assert_eq!(config.daemon.paths, [] as [std::string::String; 0]);
    }

    #[test]
    fn test_load_from_none_path() {
        let config = UserConfig::load_from_path(None);

        // Should return default config
        assert_eq!(config.daemon.paths, [] as [std::string::String; 0]);
        assert_eq!(config.daemon.scan_interval_seconds, 3600);
        assert_eq!(config.cli.max_results, 0);
    }

    #[test]
    fn test_output_format_display() {
        assert_eq!(OutputFormat::List.to_string(), "list");
        assert_eq!(OutputFormat::Grouped.to_string(), "grouped");
    }

    #[test]
    fn test_output_format_from_str() {
        assert_eq!("list".parse::<OutputFormat>().expect("parse list"), OutputFormat::List);
        assert_eq!(
            "GROUPED".parse::<OutputFormat>().expect("parse grouped"),
            OutputFormat::Grouped
        );
        assert_eq!("List".parse::<OutputFormat>().expect("parse List"), OutputFormat::List);
        assert_eq!("LIST".parse::<OutputFormat>().expect("parse LIST"), OutputFormat::List);
        // "simple" is still accepted as an alias for backwards compatibility
        assert_eq!(
            "simple".parse::<OutputFormat>().expect("parse simple"),
            OutputFormat::List
        );
        assert!("invalid".parse::<OutputFormat>().is_err());
        assert!("".parse::<OutputFormat>().is_err());
    }

    #[test]
    fn test_output_format_default() {
        let format = OutputFormat::default();
        assert_eq!(format, OutputFormat::Grouped);
    }

    #[test]
    fn test_output_format_equality() {
        assert_eq!(OutputFormat::List, OutputFormat::List);
        assert_eq!(OutputFormat::Grouped, OutputFormat::Grouped);
        assert_ne!(OutputFormat::List, OutputFormat::Grouped);
    }

    #[test]
    fn test_output_format_clone_copy() {
        let original = OutputFormat::Grouped;
        let cloned = original;
        assert_eq!(original, cloned);
    }

    #[test]
    fn test_load_valid_config_file() {
        let mut temp_file = NamedTempFile::new().expect("create temp file");

        let config_content = r#"
[daemon]
paths = ["C:\\", "D:\\"]
exclude = ["C:\\Windows", "C:\\Temp"]
scan_interval_seconds = 7200
log_level = "debug"

[cli]
format = "grouped"
max_results = 50
color = false
case_sensitive = true
"#;

        temp_file.write_all(config_content.as_bytes()).expect("write config");

        let config = UserConfig::load_from_path(Some(temp_file.path()));

        assert_eq!(config.daemon.paths, vec!["C:\\", "D:\\"]);
        assert_eq!(config.daemon.exclude, vec!["C:\\Windows", "C:\\Temp"]);
        assert_eq!(config.daemon.scan_interval_seconds, 7200);
        assert_eq!(config.daemon.log_level, LogLevel::Debug);
        assert_eq!(config.cli.format, OutputFormat::Grouped);
        assert_eq!(config.cli.max_results, 50);
        assert!(!config.cli.color);
        assert!(config.cli.case_sensitive);
    }

    #[test]
    fn test_load_partial_config_file() {
        let mut temp_file = NamedTempFile::new().expect("create temp file");

        // Only specify some fields, others should use defaults
        let config_content = r#"
[daemon]
paths = ["E:\\"]

[cli]
max_results = 200
"#;

        temp_file.write_all(config_content.as_bytes()).expect("write config");

        let config = UserConfig::load_from_path(Some(temp_file.path()));

        // Specified values
        assert_eq!(config.daemon.paths, vec!["E:\\"]);
        assert_eq!(config.cli.max_results, 200);

        // Default values
        assert_eq!(config.daemon.scan_interval_seconds, 3600);
        assert_eq!(config.daemon.exclude, DaemonConfig::default().exclude);
        assert_eq!(config.cli.format, OutputFormat::Grouped);
        assert!(config.cli.color);
    }

    #[test]
    fn empty_sections_equal_the_defaults() {
        let config: UserConfig = toml::from_str("[daemon]\n[cli]\n[web]\n").expect("parse config");
        assert_eq!(format!("{config:?}"), format!("{:?}", UserConfig::default()));
    }

    #[test]
    fn an_empty_exclude_list_turns_the_default_excludes_off() {
        let config: UserConfig = toml::from_str("[daemon]\nexclude = []\n").expect("parse config");
        assert_eq!(config.daemon.exclude, Vec::<String>::new());
    }

    #[test]
    fn test_load_invalid_toml_config() {
        let mut temp_file = NamedTempFile::new().expect("create temp file");

        let invalid_content = "this is not valid toml [[[";
        temp_file.write_all(invalid_content.as_bytes()).expect("write config");

        // Should return default config on parse error
        let config = UserConfig::load_from_path(Some(temp_file.path()));
        assert_eq!(config.daemon.paths, [] as [std::string::String; 0]);
        assert_eq!(config.cli.max_results, 0);
    }

    #[test]
    fn test_load_empty_config_file() {
        let mut temp_file = NamedTempFile::new().expect("create temp file");

        temp_file.write_all(b"").expect("write empty config");

        let config = UserConfig::load_from_path(Some(temp_file.path()));

        // Should use defaults
        assert_eq!(config.daemon.paths, [] as [std::string::String; 0]);
        assert_eq!(config.daemon.scan_interval_seconds, 3600);
    }

    #[test]
    fn test_database_path_from_config() {
        let mut temp_file = NamedTempFile::new().expect("create temp file");

        let config_content = r#"
[daemon]
database_path = "C:\\custom\\path\\filefind.db"
"#;

        temp_file.write_all(config_content.as_bytes()).expect("write config");

        let config = UserConfig::load_from_path(Some(temp_file.path()));

        assert_eq!(config.database_path(), PathBuf::from("C:\\custom\\path\\filefind.db"));
    }

    #[test]
    fn test_database_path_default() {
        let config = UserConfig::default();

        // Should use the default DATABASE_PATH
        let db_path = config.database_path();
        assert!(db_path.to_string_lossy().contains("filefind"));
    }

    #[test]
    fn test_database_path_static() {
        // DATABASE_PATH should be initialized and contain expected components
        let path = &*DATABASE_PATH;
        assert!(path.to_string_lossy().contains("filefind"));
    }

    #[test]
    fn test_config_with_exclude_patterns() {
        let mut temp_file = NamedTempFile::new().expect("create temp file");

        let config_content = r#"
[daemon]
exclude_patterns = ["*.tmp", "*.bak", "~*"]
"#;

        temp_file.write_all(config_content.as_bytes()).expect("write config");

        let config = UserConfig::load_from_path(Some(temp_file.path()));

        assert_eq!(config.daemon.exclude_patterns.len(), 3);
        assert!(config.daemon.exclude_patterns.contains(&"*.tmp".to_string()));
        assert!(config.daemon.exclude_patterns.contains(&"*.bak".to_string()));
        assert!(config.daemon.exclude_patterns.contains(&"~*".to_string()));
    }

    #[test]
    fn test_default_scan_interval_seconds_value() {
        assert_eq!(default_scan_interval_seconds(), 3600);
    }

    #[test]
    fn test_default_log_level_value() {
        assert_eq!(LogLevel::default(), LogLevel::Info);
    }

    #[test]
    fn test_default_format_value() {
        assert_eq!(default_format(), OutputFormat::Grouped);
    }

    #[test]
    fn test_default_max_results_value() {
        assert_eq!(default_max_results(), 0);
    }

    #[test]
    fn test_default_true_value() {
        assert!(default_true());
    }

    #[test]
    fn test_output_format_from_str_error_message() {
        let result = "unknown_format".parse::<OutputFormat>();
        assert!(result.is_err());

        let error = result.unwrap_err();
        assert!(error.contains("Unknown output format"));
        assert!(error.contains("unknown_format"));
    }

    #[test]
    fn test_daemon_config_clone() {
        let original = DaemonConfig::default();
        let cloned = original.clone();

        assert_eq!(original.scan_interval_seconds, cloned.scan_interval_seconds);
        assert_eq!(original.log_level, cloned.log_level);
    }

    #[test]
    fn test_cli_config_clone() {
        let original = CliConfig::default();
        let cloned = original.clone();

        assert_eq!(original.max_results, cloned.max_results);
        assert_eq!(original.format, cloned.format);
    }

    #[test]
    fn test_user_config_clone() {
        let original = UserConfig::default();
        let cloned = original.clone();

        assert_eq!(
            original.daemon.scan_interval_seconds,
            cloned.daemon.scan_interval_seconds
        );
        assert_eq!(original.cli.max_results, cloned.cli.max_results);
    }

    #[test]
    fn test_output_format_debug() {
        let format = OutputFormat::List;
        let debug_str = format!("{format:?}");
        assert!(debug_str.contains("List"));
    }

    #[test]
    fn test_config_with_network_paths() {
        let mut temp_file = NamedTempFile::new().expect("create temp file");

        let config_content = r#"
[daemon]
paths = ["\\\\server\\share", "Z:\\", "C:\\Local"]
"#;

        temp_file.write_all(config_content.as_bytes()).expect("write config");

        let config = UserConfig::load_from_path(Some(temp_file.path()));

        assert_eq!(config.daemon.paths.len(), 3);
        assert!(config.daemon.paths.contains(&"\\\\server\\share".to_string()));
        assert!(config.daemon.paths.contains(&"Z:\\".to_string()));
        assert!(config.daemon.paths.contains(&"C:\\Local".to_string()));
    }

    // ── LogLevel::as_filter_str ───────────────────────────────────

    #[test]
    fn test_log_level_as_filter_str() {
        assert_eq!(LogLevel::Error.as_filter_str(), "error");
        assert_eq!(LogLevel::Warn.as_filter_str(), "warn");
        assert_eq!(LogLevel::Info.as_filter_str(), "info");
        assert_eq!(LogLevel::Debug.as_filter_str(), "debug");
        assert_eq!(LogLevel::Trace.as_filter_str(), "trace");
    }

    // ── LogLevel::to_level_filter ─────────────────────────────────

    #[cfg(feature = "logging")]
    #[test]
    fn test_log_level_to_level_filter() {
        assert_eq!(LogLevel::Error.to_level_filter(), LevelFilter::ERROR);
        assert_eq!(LogLevel::Warn.to_level_filter(), LevelFilter::WARN);
        assert_eq!(LogLevel::Info.to_level_filter(), LevelFilter::INFO);
        assert_eq!(LogLevel::Debug.to_level_filter(), LevelFilter::DEBUG);
        assert_eq!(LogLevel::Trace.to_level_filter(), LevelFilter::TRACE);
    }

    // ── From<LogLevel> for LevelFilter ────────────────────────────

    #[cfg(feature = "logging")]
    #[test]
    fn test_log_level_into_level_filter() {
        let filter: LevelFilter = LogLevel::Error.into();
        assert_eq!(filter, LevelFilter::ERROR);

        let filter: LevelFilter = LogLevel::Warn.into();
        assert_eq!(filter, LevelFilter::WARN);

        let filter: LevelFilter = LogLevel::Info.into();
        assert_eq!(filter, LevelFilter::INFO);

        let filter: LevelFilter = LogLevel::Debug.into();
        assert_eq!(filter, LevelFilter::DEBUG);

        let filter: LevelFilter = LogLevel::Trace.into();
        assert_eq!(filter, LevelFilter::TRACE);
    }

    // ── Display for LogLevel ──────────────────────────────────────

    #[test]
    fn test_log_level_display() {
        assert_eq!(LogLevel::Error.to_string(), "error");
        assert_eq!(LogLevel::Warn.to_string(), "warn");
        assert_eq!(LogLevel::Info.to_string(), "info");
        assert_eq!(LogLevel::Debug.to_string(), "debug");
        assert_eq!(LogLevel::Trace.to_string(), "trace");
    }

    // ── FromStr for LogLevel ──────────────────────────────────────

    #[test]
    fn test_log_level_from_str_valid() {
        assert_eq!("error".parse::<LogLevel>().expect("parse error"), LogLevel::Error);
        assert_eq!("warn".parse::<LogLevel>().expect("parse warn"), LogLevel::Warn);
        assert_eq!("warning".parse::<LogLevel>().expect("parse warning"), LogLevel::Warn);
        assert_eq!("info".parse::<LogLevel>().expect("parse info"), LogLevel::Info);
        assert_eq!("debug".parse::<LogLevel>().expect("parse debug"), LogLevel::Debug);
        assert_eq!("trace".parse::<LogLevel>().expect("parse trace"), LogLevel::Trace);
    }

    #[test]
    fn test_log_level_from_str_case_insensitive() {
        assert_eq!("ERROR".parse::<LogLevel>().expect("parse ERROR"), LogLevel::Error);
        assert_eq!("Warn".parse::<LogLevel>().expect("parse Warn"), LogLevel::Warn);
        assert_eq!("WARNING".parse::<LogLevel>().expect("parse WARNING"), LogLevel::Warn);
        assert_eq!("Info".parse::<LogLevel>().expect("parse Info"), LogLevel::Info);
        assert_eq!("DEBUG".parse::<LogLevel>().expect("parse DEBUG"), LogLevel::Debug);
        assert_eq!("TRACE".parse::<LogLevel>().expect("parse TRACE"), LogLevel::Trace);
    }

    #[test]
    fn test_log_level_from_str_invalid() {
        let result = "verbose".parse::<LogLevel>();
        assert!(result.is_err());
        let error = result.unwrap_err();
        assert!(
            error.contains("Unknown log level"),
            "Error should mention 'Unknown log level', got: {error}"
        );
        assert!(error.contains("verbose"), "Error should contain the invalid input");
    }

    #[test]
    fn test_log_level_from_str_empty() {
        assert!("".parse::<LogLevel>().is_err());
    }

    // ── Display for PathMapping ───────────────────────────────────

    #[test]
    fn test_path_mapping_display() {
        let mapping = PathMapping {
            unc: "\\\\server\\share".to_string(),
            drive: "Z".to_string(),
        };
        assert_eq!(mapping.to_string(), "\\\\server\\share -> Z");
    }

    #[test]
    fn test_path_mapping_display_long_paths() {
        let mapping = PathMapping {
            unc: "\\\\192.168.1.100\\data\\projects".to_string(),
            drive: "X".to_string(),
        };
        assert_eq!(mapping.to_string(), "\\\\192.168.1.100\\data\\projects -> X");
    }

    // ── Deserialize for PathMapping ───────────────────────────────

    #[test]
    fn test_path_mapping_deserialize_from_toml() {
        let toml_content = r#"
[daemon]
path_mappings = [
    ["\\\\server\\share", "Z"],
    ["\\\\nas\\backup", "Y"],
]
"#;
        let config: UserConfig = toml::from_str(toml_content).expect("Failed to parse TOML");
        assert_eq!(config.daemon.path_mappings.len(), 2);

        assert_eq!(config.daemon.path_mappings[0].unc, "\\\\server\\share");
        assert_eq!(config.daemon.path_mappings[0].drive, "Z");

        assert_eq!(config.daemon.path_mappings[1].unc, "\\\\nas\\backup");
        assert_eq!(config.daemon.path_mappings[1].drive, "Y");
    }

    #[test]
    fn test_path_mapping_deserialize_empty_list() {
        let toml_content = r"
[daemon]
path_mappings = []
";
        let config: UserConfig = toml::from_str(toml_content).expect("Failed to parse TOML");
        assert!(config.daemon.path_mappings.is_empty());
    }

    #[test]
    fn test_path_mapping_deserialize_single_entry() {
        let toml_content = r#"
[daemon]
path_mappings = [["\\\\mynas\\home", "X"]]
"#;
        let config: UserConfig = toml::from_str(toml_content).expect("Failed to parse TOML");
        assert_eq!(config.daemon.path_mappings.len(), 1);
        assert_eq!(config.daemon.path_mappings[0].unc, "\\\\mynas\\home");
        assert_eq!(config.daemon.path_mappings[0].drive, "X");
    }

    // ── LogLevel roundtrip ────────────────────────────────────────

    #[test]
    fn test_log_level_display_from_str_roundtrip() {
        for level in [
            LogLevel::Error,
            LogLevel::Warn,
            LogLevel::Info,
            LogLevel::Debug,
            LogLevel::Trace,
        ] {
            let display = level.to_string();
            let parsed: LogLevel = display.parse().expect("roundtrip parse failed");
            assert_eq!(parsed, level, "Roundtrip failed for {level:?}");
        }
    }

    // ── LogLevel in TOML config ───────────────────────────────────

    #[test]
    fn test_log_level_all_variants_in_config() {
        for (level_str, expected) in [
            ("error", LogLevel::Error),
            ("warn", LogLevel::Warn),
            ("info", LogLevel::Info),
            ("debug", LogLevel::Debug),
            ("trace", LogLevel::Trace),
        ] {
            let toml_content = format!(
                r#"
[daemon]
log_level = "{level_str}"
"#
            );
            let config: UserConfig = toml::from_str(&toml_content).expect("Failed to parse TOML");
            assert_eq!(
                config.daemon.log_level, expected,
                "Config log_level '{level_str}' should parse to {expected:?}"
            );
        }
    }
}

#[cfg(test)]
mod test_resolve_config_path {
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn override_wins_over_the_home_config() {
        let temp = TempDir::new().unwrap();
        let override_file = temp.path().join("custom.toml");
        fs::write(&override_file, "").unwrap();
        let home = temp.path().join("home");
        fs::create_dir_all(home.join(".config")).unwrap();
        fs::write(home.join(".config").join("filefind.toml"), "").unwrap();

        let resolved = resolve_config_path(Some(override_file.clone().into_os_string()), Some(home));

        assert_eq!(resolved, Some(override_file));
    }

    #[test]
    fn missing_override_file_resolves_to_no_config() {
        let temp = TempDir::new().unwrap();
        let home = temp.path().join("home");
        fs::create_dir_all(home.join(".config")).unwrap();
        fs::write(home.join(".config").join("filefind.toml"), "").unwrap();

        let resolved = resolve_config_path(Some(temp.path().join("missing.toml").into_os_string()), Some(home));

        assert_eq!(resolved, None);
    }

    #[test]
    fn empty_override_falls_back_to_the_home_config() {
        let temp = TempDir::new().unwrap();
        let home = temp.path().join("home");
        fs::create_dir_all(home.join(".config")).unwrap();
        let home_config = home.join(".config").join("filefind.toml");
        fs::write(&home_config, "").unwrap();

        let resolved = resolve_config_path(Some(OsString::new()), Some(home));

        assert_eq!(resolved, Some(home_config));
    }

    #[test]
    fn no_override_and_no_home_config_resolves_to_no_config() {
        let temp = TempDir::new().unwrap();

        assert_eq!(resolve_config_path(None, Some(temp.path().to_path_buf())), None);
        assert_eq!(resolve_config_path(None, None), None);
    }
}

#[cfg(test)]
mod test_resolve_database_path {
    use super::*;

    #[test]
    fn override_wins_over_the_configured_path() {
        assert_eq!(
            resolve_database_path(Some(OsString::from("override.db")), Some(Path::new("configured.db"))),
            PathBuf::from("override.db")
        );
    }

    #[test]
    fn configured_path_is_used_without_an_override() {
        assert_eq!(
            resolve_database_path(None, Some(Path::new("configured.db"))),
            PathBuf::from("configured.db")
        );
        assert_eq!(
            resolve_database_path(Some(OsString::new()), Some(Path::new("configured.db"))),
            PathBuf::from("configured.db")
        );
    }

    #[test]
    fn default_path_is_used_without_an_override_or_configured_path() {
        assert_eq!(resolve_database_path(None, None), *DATABASE_PATH);
    }
}

#[cfg(test)]
mod test_strict_config_loading {
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn missing_config_returns_default_while_malformed_toml_returns_error() {
        let temp = TempDir::new().unwrap();
        let missing = temp.path().join("missing.toml");
        let default_config = UserConfig::load_from_path_strict(Some(&missing)).unwrap();
        assert_eq!(default_config.daemon.paths, Vec::<String>::new());

        let broken = temp.path().join("broken.toml");
        fs::write(&broken, "[daemon\npaths = [").unwrap();
        let error = UserConfig::load_from_path_strict(Some(&broken)).unwrap_err();
        assert!(error.to_string().contains("broken.toml"), "{error:#}");
    }
}

#[cfg(test)]
mod test_cli_config_defaults_and_compatibility {
    use super::*;

    #[test]
    fn default_max_results_is_unlimited() {
        assert_eq!(default_max_results(), 0);
        assert_eq!(CliConfig::default().max_results, 0);
        assert_eq!(UserConfig::default().cli.max_results, 0);
    }

    #[test]
    fn unknown_legacy_show_hidden_key_is_ignored_when_parsing_toml() {
        let config: UserConfig = toml::from_str(
            r"
[cli]
show_hidden = true
color = false
",
        )
        .unwrap();

        assert_eq!(config.cli.max_results, 0);
        assert!(!config.cli.color);
    }

    #[test]
    fn output_format_from_str_parses_all_variants() {
        assert_eq!("list".parse::<OutputFormat>(), Ok(OutputFormat::List));
        assert_eq!("name".parse::<OutputFormat>(), Ok(OutputFormat::Name));
        assert_eq!("grouped".parse::<OutputFormat>(), Ok(OutputFormat::Grouped));
        assert_eq!("info".parse::<OutputFormat>(), Ok(OutputFormat::Info));
        assert!("unknown".parse::<OutputFormat>().is_err());
    }
}

#[cfg(test)]
mod test_web_config {
    use super::*;

    #[test]
    fn default_web_config_values() {
        let config = UserConfig::default();
        assert!(!config.web.enabled);
        assert_eq!(config.web.host, "127.0.0.1");
        assert_eq!(config.web.port, 7878);
        assert!(config.web.open_browser);
        assert_eq!(config.web.page_size, 100);
        assert_eq!(config.web.bind_address(), "127.0.0.1:7878");
        assert_eq!(config.web.url(), "http://127.0.0.1:7878");
    }

    #[test]
    fn parses_web_section_from_toml() {
        let config: UserConfig = toml::from_str(
            r#"
[web]
enabled = true
host = "::1"
port = 9090
open_browser = false
page_size = 250
"#,
        )
        .unwrap();

        assert!(config.web.enabled);
        assert_eq!(config.web.host, "::1");
        assert_eq!(config.web.port, 9090);
        assert!(!config.web.open_browser);
        assert_eq!(config.web.page_size, 250);
        assert_eq!(config.web.bind_address(), "[::1]:9090");
        assert_eq!(config.web.url(), "http://[::1]:9090");
    }

    #[test]
    fn clamps_page_size_into_supported_range() {
        let low = WebConfig {
            page_size: 0,
            ..WebConfig::default()
        };
        assert_eq!(low.normalized_page_size(), 1);

        let high = WebConfig {
            page_size: 9_999,
            ..WebConfig::default()
        };
        assert_eq!(high.normalized_page_size(), 500);
    }
}
