//! Build artifact and cache size checking and cleanup.
//!
//! Combines platform-specific global cache defaults, user configuration from `[xtask.clean]`,
//! repository configuration from `[clean]` in `xtask.toml`, and command line overrides
//! to report cache sizes, warn when thresholds are exceeded, and remove stale artifacts safely.

pub mod config;
pub mod defaults;

pub use config::{
    CleanGranularity, CleanOptions, CleanScope, CleanTarget, CleanTargetCategory, CleanTargetScope, CliCleanOverrides,
    CustomCleanPath, KeepExecutables, RepoCleanConfig, UserCleanConfig, expand_path, validate_safe_target_path,
};
pub use defaults::{PlatformEnv, default_global_targets, default_global_targets_for};
