//! Build artifact and cache size checking and cleanup.
//!
//! Combines platform-specific global cache defaults, user configuration from `[xtask.clean]`,
//! repository configuration from `[clean]` in `xtask.toml`,
//! and command line overrides to report cache sizes, warn
//! when thresholds are exceeded, and remove stale artifacts safely.

pub mod config;
pub mod defaults;
pub mod detectors;
mod dir_scan;
pub mod executor;
pub mod progress;
pub mod report;
pub mod scanner;

pub use config::{
    CleanGranularity, CleanOptions, CleanScope, CleanTarget, CleanTargetCategory, CleanTargetScope, CliCleanOverrides,
    CustomCleanPath, KeepExecutables, RepoCleanConfig, UserCleanConfig, expand_path, validate_safe_target_path,
};
pub use defaults::{PlatformEnv, default_global_targets, default_global_targets_for};
pub use detectors::{DiscoveryResult, SkipReason, SkippedTarget, discover_targets, discover_targets_with_env};
pub use executor::{CleanError, CleanSummary, execute_clean, execute_clean_with, execute_clean_with_progress};
pub use progress::{CleanProgress, CleanProgressBar, NoopProgress};
pub use report::{format_builtin_check_summary, format_skip_reason, write_execution_summary, write_scan_report};
pub use scanner::{
    CacheWarning, ReclaimableEntry, ScanReport, ScannedTarget, scan_targets, scan_targets_with_progress,
};
