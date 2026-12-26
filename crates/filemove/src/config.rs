//! The `[filemove]` section of the user config, shared by every front end.

use std::collections::BTreeMap;
use std::num::NonZeroUsize;

use anyhow::Result;
use cli_tools_common::file_handling::PipelineOptions;
use cli_tools_common::load_user_config_section;
use serde::{Deserialize, Serialize};

use crate::drives::{DriveConfig, DriveType, LimitOverrides};
use crate::options::{ConflictPolicy, TransferOptions, VerifyMode};
use crate::pipeline::RunSettings;
use crate::transfer::SystemBackend;

/// Number of the Scroll Lock key in Windows.
const VIRTUAL_KEY_SCROLL_LOCK: u32 = 0x91;

/// Number of the Caps Lock key in Windows.
const VIRTUAL_KEY_CAPS_LOCK: u32 = 0x14;

/// Number of the Num Lock key in Windows.
const VIRTUAL_KEY_NUM_LOCK: u32 = 0x90;

/// Name of the section in the config file.
pub const CONFIG_SECTION: &str = "filemove";

/// Number of bytes in one unit of the size settings.
const BYTES_PER_MIB: u64 = 1024 * 1024;

/// Settings of the user. Every missing value keeps its default.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FilemoveConfig {
    /// How each copy is compared with its source.
    pub verify: VerifyMode,
    /// What happens when a target already exists.
    pub conflict: ConflictPolicy,
    /// Never ask.
    pub unattended: bool,
    /// Leave out the alternate data streams on Windows.
    pub skip_streams: bool,
    /// Number of threads for small files, instead of the number of the drive types.
    pub threads: Option<NonZeroUsize>,
    /// Size in MiB from which a file is copied through the pipeline.
    pub large_file_size: Option<NonZeroUsize>,
    /// Size in MiB of one buffer of the pipeline.
    pub buffer_size: Option<NonZeroUsize>,
    /// Type of the drives that are neither listed nor detected.
    pub default_drive_type: DriveType,
    /// Number of jobs that run at once across all drives.
    pub max_jobs: Option<NonZeroUsize>,
    /// What the close button of the window does.
    pub close_button: CloseButton,
    /// The key that leaves a paste or drop to Explorer while it is held.
    pub bypass_key: BypassKey,
    /// Type of each listed drive, by its letter or share.
    pub drives: BTreeMap<String, DriveType>,
    /// Limits that differ from the defaults of a type.
    pub drive_types: BTreeMap<DriveType, LimitOverrides>,
}

/// What the close button of the window does.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CloseButton {
    /// Minimize the window, so the transfers go on.
    #[default]
    Minimize,
    /// Quit the app, after asking when files are transferred.
    Quit,
}

/// The key that leaves a paste or drop to Explorer while it is held.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BypassKey {
    /// Scroll Lock.
    #[default]
    ScrollLock,
    /// Caps Lock.
    CapsLock,
    /// Num Lock.
    NumLock,
    /// No key.
    Off,
}

impl FilemoveConfig {
    /// Read the settings from the user config file.
    ///
    /// # Errors
    /// Returns an error if the file cannot be read or holds an unknown or invalid setting.
    pub fn load() -> Result<Self> {
        load_user_config_section(CONFIG_SECTION)
    }

    /// The default options of a new job.
    #[must_use]
    pub const fn transfer_options(&self) -> TransferOptions {
        TransferOptions {
            verify: self.verify,
            conflict: self.conflict,
            unattended: self.unattended,
            threads: self.threads,
            streams: !self.skip_streams,
        }
    }

    /// The settings for resolving drives and scheduling jobs.
    #[must_use]
    pub fn drive_config(&self) -> DriveConfig {
        let defaults = DriveConfig::default();
        DriveConfig {
            default_drive_type: self.default_drive_type,
            max_jobs: self.max_jobs.unwrap_or(defaults.max_jobs),
            drives: self.drives.clone(),
            drive_types: self.drive_types.clone(),
        }
    }

    /// The file operations with the configured sizes.
    #[must_use]
    pub fn backend(&self) -> SystemBackend {
        let defaults = SystemBackend::default();
        SystemBackend {
            large_file_size: self.large_file_size.map_or(defaults.large_file_size, mib_to_bytes),
            pipeline: PipelineOptions {
                buffer_size: self
                    .buffer_size
                    .and_then(|size| usize::try_from(mib_to_bytes(size)).ok())
                    .unwrap_or(defaults.pipeline.buffer_size),
                ..defaults.pipeline
            },
        }
    }

    /// Apply the configured sizes to the settings that the drives of a job ask for.
    #[must_use]
    pub fn run_settings(&self, settings: RunSettings) -> RunSettings {
        RunSettings {
            large_file_size: self.backend().large_file_size,
            ..settings
        }
    }
}

impl BypassKey {
    /// Number of the key in Windows, or 0 for none.
    #[must_use]
    pub const fn virtual_key(self) -> u32 {
        match self {
            Self::ScrollLock => VIRTUAL_KEY_SCROLL_LOCK,
            Self::CapsLock => VIRTUAL_KEY_CAPS_LOCK,
            Self::NumLock => VIRTUAL_KEY_NUM_LOCK,
            Self::Off => 0,
        }
    }
}

/// Convert a configured size to bytes.
const fn mib_to_bytes(size: NonZeroUsize) -> u64 {
    (size.get() as u64).saturating_mul(BYTES_PER_MIB)
}

#[cfg(test)]
mod test_filemove_config {
    use cli_tools_common::parse_user_config_section;

    use super::*;
    use crate::drives::DriveLimits;

    fn parse(content: &str) -> Result<FilemoveConfig> {
        parse_user_config_section(content, CONFIG_SECTION)
    }

    #[test]
    fn an_empty_section_keeps_every_default() {
        let config = parse("[filemove]").unwrap();
        assert_eq!(config, FilemoveConfig::default());
        assert_eq!(config.transfer_options(), TransferOptions::default());
        assert_eq!(config.drive_config(), DriveConfig::default());
        assert_eq!(config.run_settings(RunSettings::default()), RunSettings::default());
        assert_eq!(config.backend().pipeline, PipelineOptions::default());
    }

    #[test]
    fn every_setting_reaches_its_place() {
        let config = parse(
            r#"
            [filemove]
            verify = "size"
            conflict = "older"
            unattended = true
            skip_streams = true
            threads = 6
            large_file_size = 32
            buffer_size = 2
            default_drive_type = "ssd"
            max_jobs = 7

            [filemove.drives]
            "C:" = "nvme"
            '\\nas\backup' = "hdd"

            [filemove.drive_types.nvme]
            read_jobs = 9
            "#,
        )
        .unwrap();

        let options = config.transfer_options();
        assert_eq!(options.verify, VerifyMode::Size);
        assert_eq!(options.conflict, ConflictPolicy::Older);
        assert!(options.unattended);
        assert!(!options.streams);
        assert_eq!(options.threads, NonZeroUsize::new(6));

        let drives = config.drive_config();
        assert_eq!(drives.default_drive_type, DriveType::Ssd);
        assert_eq!(drives.max_jobs.get(), 7);
        assert_eq!(drives.drives.get(r"\\nas\backup"), Some(&DriveType::Hdd));
        let defaults = DriveType::Nvme.default_limits();
        assert_eq!(
            drives.limits(DriveType::Nvme),
            DriveLimits {
                read_jobs: NonZeroUsize::new(9).unwrap(),
                ..defaults
            }
        );

        assert_eq!(
            config.run_settings(RunSettings::default()).large_file_size,
            32 * BYTES_PER_MIB
        );
        assert_eq!(config.backend().pipeline.buffer_size as u64, 2 * BYTES_PER_MIB);
    }

    #[test]
    fn unknown_settings_and_values_are_refused() {
        parse("[filemove]\nverfy = \"hash\"").unwrap_err();
        let error = parse("[filemove.drive_types.ssd]\nthread = 2").unwrap_err();
        assert!(format!("{error:?}").contains("thread"), "{error:?}");
        parse("[filemove]\nverify = \"md5\"").unwrap_err();
        parse("[filemove]\nmax_jobs = 0").unwrap_err();
        parse("[filemove.drives]\n\"C:\" = \"floppy\"").unwrap_err();
    }
}
