//! The drives that jobs compete for: their type, and how many jobs and threads each type allows.
//!
//! The type of a drive comes from the config first and from what the hardware tells second.
//! [`DriveMap`] resolves paths to a [`DriveInfo`], and remembers them,
//! since asking a sleeping disk or an offline share takes time.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::io;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use cli_tools_common::{DriveId, PhysicalDrive, normalize_drive_name, physical_drive};
use serde::{Deserialize, Serialize};

use crate::job::{Operation, TransferJob};
use crate::options::TransferOptions;
use crate::pipeline::{DEFAULT_THREADS, RunSettings};
use crate::planner::is_rename_only;

/// Number of jobs that run at once by default.
const DEFAULT_MAX_JOBS: NonZeroUsize = NonZeroUsize::new(4).expect("not zero");

/// Number of jobs that read from a fast drive at once, and that write to it at once.
const FAST_DRIVE_JOBS: NonZeroUsize = NonZeroUsize::new(4).expect("not zero");

/// Longest wait for the connected drives. A share answers well within it.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(3);

/// Drive settings of the user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DriveConfig {
    /// Type of the drives that are neither listed nor detected, such as network shares.
    pub default_drive_type: DriveType,
    /// Number of jobs that run at once across all drives.
    pub max_jobs: NonZeroUsize,
    /// Type of each listed drive, by its letter or share.
    pub drives: BTreeMap<String, DriveType>,
    /// Limits that differ from the defaults of a type.
    pub drive_types: BTreeMap<DriveType, LimitOverrides>,
}

/// Changed limits of one drive type. A missing value keeps its default.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LimitOverrides {
    /// Number of jobs that read from the drive at once.
    pub read_jobs: Option<NonZeroUsize>,
    /// Number of jobs that write to the drive at once.
    pub write_jobs: Option<NonZeroUsize>,
    /// Number of threads that one job uses for small files.
    pub threads: Option<NonZeroUsize>,
}

/// What a drive allows at the same time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriveLimits {
    /// Number of jobs that read from the drive at once.
    pub read_jobs: NonZeroUsize,
    /// Number of jobs that write to the drive at once.
    pub write_jobs: NonZeroUsize,
    /// Number of threads that one job uses for small files.
    pub threads: NonZeroUsize,
    /// Whether reading and writing jobs share the slots, of which the larger number applies.
    pub is_shared: bool,
}

/// A drive with its type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveInfo {
    /// The hardware and its names.
    pub drive: PhysicalDrive,
    /// The type.
    pub drive_type: DriveType,
    /// Where the type comes from.
    pub origin: TypeOrigin,
}

/// Resolves paths to their drives.
#[derive(Debug, Default)]
pub struct DriveMap {
    /// The settings of the user.
    config: DriveConfig,
    /// Drives that were already resolved, by the directory or file that was asked for.
    known: Mutex<HashMap<PathBuf, DriveInfo>>,
}

/// The drives that one job uses.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JobDrives {
    /// Hardware the job reads from, with its limits.
    pub reads: Vec<DriveSlot>,
    /// Hardware the job writes to, with its limits.
    pub writes: Vec<DriveSlot>,
}

/// One piece of hardware and how many jobs may use it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveSlot {
    /// The hardware.
    pub id: DriveId,
    /// What it allows.
    pub limits: DriveLimits,
}

/// How a drive behaves when several files are transferred at once, from the slowest to the fastest.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DriveType {
    /// A disk that seeks, or a share that behaves like one. One job at a time.
    #[default]
    Hdd,
    /// A solid state disk behind a slow bus. One job in and one job out.
    Ssd,
    /// A fast solid state disk. Several jobs in both directions.
    Nvme,
}

/// Where the type of a drive comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TypeOrigin {
    /// The config names the drive.
    Configured,
    /// The hardware was asked.
    Detected,
    /// Neither, so it is the configured default.
    Default,
}

impl Default for DriveConfig {
    fn default() -> Self {
        Self {
            default_drive_type: DriveType::default(),
            max_jobs: DEFAULT_MAX_JOBS,
            drives: BTreeMap::new(),
            drive_types: BTreeMap::new(),
        }
    }
}

impl DriveConfig {
    /// The limits of a drive type.
    #[must_use]
    pub fn limits(&self, drive_type: DriveType) -> DriveLimits {
        let defaults = drive_type.default_limits();
        let overrides = self.drive_types.get(&drive_type).copied().unwrap_or_default();
        DriveLimits {
            read_jobs: overrides.read_jobs.unwrap_or(defaults.read_jobs),
            write_jobs: overrides.write_jobs.unwrap_or(defaults.write_jobs),
            threads: overrides.threads.unwrap_or(defaults.threads),
            is_shared: defaults.is_shared,
        }
    }

    /// Find the type of a drive.
    #[must_use]
    pub fn classify(&self, drive: PhysicalDrive) -> DriveInfo {
        let configured = self
            .drives
            .iter()
            .find(|(name, _)| drive.names.contains(&normalize_drive_name(name)))
            .map(|(_, drive_type)| *drive_type);
        let (drive_type, origin) = match (configured, drive.is_nvme, drive.has_seek_penalty) {
            (Some(drive_type), ..) => (drive_type, TypeOrigin::Configured),
            (None, Some(true), _) => (DriveType::Nvme, TypeOrigin::Detected),
            (None, _, Some(false)) => (DriveType::Ssd, TypeOrigin::Detected),
            (None, _, Some(true)) => (DriveType::Hdd, TypeOrigin::Detected),
            (None, _, None) => (self.default_drive_type, TypeOrigin::Default),
        };
        DriveInfo {
            drive,
            drive_type,
            origin,
        }
    }
}

impl DriveLimits {
    /// The limits that hold when both apply to one drive.
    #[must_use]
    pub fn stricter(self, other: Self) -> Self {
        Self {
            read_jobs: self.read_jobs.min(other.read_jobs),
            write_jobs: self.write_jobs.min(other.write_jobs),
            threads: self.threads.min(other.threads),
            is_shared: self.is_shared || other.is_shared,
        }
    }
}

impl DriveMap {
    /// Create a map that follows the settings of the user.
    #[must_use]
    pub fn new(config: DriveConfig) -> Self {
        Self {
            config,
            known: Mutex::default(),
        }
    }

    /// The settings of the user.
    #[must_use]
    pub const fn config(&self) -> &DriveConfig {
        &self.config
    }

    /// Find the drive that holds a path.
    ///
    /// # Errors
    /// Returns an error if no drive holds the path.
    pub fn find(&self, path: &Path) -> io::Result<DriveInfo> {
        if let Some(info) = self.known.lock().unwrap_or_else(PoisonError::into_inner).get(path) {
            return Ok(info.clone());
        }
        // The lock is not held here, so an offline share does not block the other drives.
        let info = self.config.classify(physical_drive(path)?);
        self.known
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(path.to_path_buf(), info.clone());
        Ok(info)
    }

    /// Find the drives that a job reads and writes. A job that only renames uses none.
    ///
    /// # Errors
    /// Returns an error if a drive cannot be found.
    pub fn drives_of_job(&self, job: &TransferJob) -> io::Result<JobDrives> {
        if job.operation == Operation::Move && is_rename_only(job) {
            return Ok(JobDrives::default());
        }
        let target = self.find(&job.target)?;
        let mut sources: Vec<DriveInfo> = Vec::new();
        for source in &job.sources {
            // Sources of one job usually are siblings, so asking for their directory hits the cache.
            let info = self.find(source.path.parent().unwrap_or(&source.path))?;
            if !sources.contains(&info) {
                sources.push(info);
            }
        }
        let slots = |drives: &[DriveInfo]| {
            let mut slots: Vec<DriveSlot> = Vec::new();
            for info in drives {
                for id in &info.drive.ids {
                    let limits = self.config.limits(info.drive_type);
                    match slots.iter_mut().find(|slot| slot.id == *id) {
                        // Two volumes of one disk can have different types, and the slower one applies.
                        Some(slot) => slot.limits = slot.limits.stricter(limits),
                        None => slots.push(DriveSlot { id: id.clone(), limits }),
                    }
                }
            }
            slots
        };
        Ok(JobDrives {
            reads: slots(&sources),
            writes: slots(std::slice::from_ref(&target)),
        })
    }
}

impl JobDrives {
    /// How the threads of the job use its drives.
    #[must_use]
    pub fn run_settings(&self, options: &TransferOptions) -> RunSettings {
        let defaults = RunSettings::default();
        let slots = || self.reads.iter().chain(&self.writes);
        RunSettings {
            threads: options
                .threads
                .or_else(|| slots().map(|slot| slot.limits.threads).min())
                .unwrap_or(defaults.threads),
            overlap_verification: !self.writes.iter().any(|slot| slot.limits.is_shared),
            separate_large_files: slots().any(|slot| slot.limits.is_shared),
            ..defaults
        }
    }
}

impl DriveType {
    /// What the type allows unless the config says otherwise.
    ///
    /// Four threads copy many small files faster than one on every type that was measured,
    /// also on a disk that seeks and on a network share.
    #[must_use]
    pub const fn default_limits(self) -> DriveLimits {
        let jobs = match self {
            Self::Nvme => FAST_DRIVE_JOBS,
            Self::Ssd | Self::Hdd => NonZeroUsize::MIN,
        };
        DriveLimits {
            read_jobs: jobs,
            write_jobs: jobs,
            threads: DEFAULT_THREADS,
            is_shared: matches!(self, Self::Hdd),
        }
    }
}

impl fmt::Display for DriveType {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.pad(match self {
            Self::Nvme => "nvme",
            Self::Ssd => "ssd",
            Self::Hdd => "hdd",
        })
    }
}

impl fmt::Display for TypeOrigin {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.pad(match self {
            Self::Configured => "configured",
            Self::Detected => "detected",
            Self::Default => "default",
        })
    }
}

/// Find every connected drive, and the configured ones that are not connected through a letter.
///
/// The drives are resolved at the same time, and the ones that do not answer within a few seconds are left out.
#[must_use]
pub fn connected_drives(config: &DriveConfig) -> Vec<DriveInfo> {
    let map = Arc::new(DriveMap::new(config.clone()));
    let roots = roots(config);
    let deadline = Instant::now() + ANSWER_TIMEOUT;
    let (sender, answers) = channel();
    for (position, root) in roots.into_iter().enumerate() {
        let map = Arc::clone(&map);
        let sender = sender.clone();
        // Not joined, since an offline share can block the thread for much longer than the timeout.
        thread::spawn(move || {
            if let Some(info) = root.exists().then(|| map.find(&root).ok()).flatten() {
                let _ = sender.send((position, info));
            }
        });
    }
    drop(sender);
    let mut found = BTreeMap::new();
    while let Ok((position, info)) = answers.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        found.insert(position, info);
    }
    // A mapped share is found by its letter and by its path, and the letter comes first.
    let mut drives: Vec<DriveInfo> = Vec::new();
    for info in found.into_values() {
        let is_known = drives
            .iter()
            .any(|known| info.drive.names.iter().all(|name| known.drive.names.contains(name)));
        if !is_known {
            drives.push(info);
        }
    }
    drives
}

/// Describe the disks whose volumes have different types, where the slower type applies.
#[must_use]
pub fn mixed_type_warnings(drives: &[DriveInfo]) -> Vec<String> {
    let mut volumes: BTreeMap<&DriveId, Vec<&DriveInfo>> = BTreeMap::new();
    for info in drives {
        for id in &info.drive.ids {
            volumes.entry(id).or_default().push(info);
        }
    }
    volumes
        .into_values()
        .filter_map(|volumes| {
            let slowest = volumes.iter().map(|info| info.drive_type).min()?;
            if volumes.iter().all(|info| info.drive_type == slowest) {
                return None;
            }
            let names: Vec<String> = volumes
                .iter()
                .map(|info| format!("{} ({})", info.drive.names.join(", "), info.drive_type))
                .collect();
            Some(format!(
                "{} are on one disk but have different types, so {slowest} applies while jobs use both",
                names.join(" and ")
            ))
        })
        .collect()
}

/// Roots of the drives that may exist: every drive letter on Windows, and the configured names.
fn roots(config: &DriveConfig) -> Vec<PathBuf> {
    let connected: Vec<PathBuf> = if cfg!(windows) {
        ('A'..='Z')
            .map(|letter| PathBuf::from(format!(r"{letter}:\")))
            .collect()
    } else {
        vec![PathBuf::from("/")]
    };
    let configured = config
        .drives
        .keys()
        .map(|name| PathBuf::from(format!("{}{}", normalize_drive_name(name), std::path::MAIN_SEPARATOR)));
    connected.into_iter().chain(configured).collect()
}

#[cfg(test)]
mod test_drives {
    use cli_tools_common::test_support::TempTree;

    use super::*;

    fn drive(disk: u32, name: &str, is_nvme: Option<bool>, has_seek_penalty: Option<bool>) -> PhysicalDrive {
        PhysicalDrive {
            ids: vec![DriveId::Disk(disk)],
            names: vec![name.to_string()],
            is_nvme,
            has_seek_penalty,
        }
    }

    fn config(drives: &[(&str, DriveType)]) -> DriveConfig {
        DriveConfig {
            drives: drives
                .iter()
                .map(|(name, drive_type)| ((*name).to_string(), *drive_type))
                .collect(),
            ..DriveConfig::default()
        }
    }

    #[test]
    fn the_hardware_decides_when_the_config_is_silent() {
        for (is_nvme, has_seek_penalty, drive_type, origin) in [
            (Some(true), Some(false), DriveType::Nvme, TypeOrigin::Detected),
            (Some(true), None, DriveType::Nvme, TypeOrigin::Detected),
            (Some(false), Some(false), DriveType::Ssd, TypeOrigin::Detected),
            (Some(false), Some(true), DriveType::Hdd, TypeOrigin::Detected),
            (Some(false), None, DriveType::Ssd, TypeOrigin::Default),
            (None, None, DriveType::Ssd, TypeOrigin::Default),
        ] {
            let config = DriveConfig {
                default_drive_type: DriveType::Ssd,
                ..DriveConfig::default()
            };
            let info = config.classify(drive(0, "C:", is_nvme, has_seek_penalty));
            assert_eq!((info.drive_type, info.origin), (drive_type, origin));
        }
    }

    #[test]
    fn a_config_entry_wins_over_detection_in_any_spelling() {
        for name in ["C:", "c", r"c:\"] {
            let info = config(&[(name, DriveType::Hdd)]).classify(drive(0, "C:", Some(true), Some(false)));
            assert_eq!((info.drive_type, info.origin), (DriveType::Hdd, TypeOrigin::Configured));
        }
        let share = PhysicalDrive {
            ids: vec![DriveId::Share(r"\\nas\media".to_string())],
            names: vec!["Z:".to_string(), r"\\nas\media".to_string()],
            is_nvme: None,
            has_seek_penalty: None,
        };
        for name in ["Z:", r"\\NAS\Media\"] {
            let info = config(&[(name, DriveType::Nvme)]).classify(share.clone());
            assert_eq!(info.drive_type, DriveType::Nvme);
        }
        assert_eq!(config(&[]).classify(share).drive_type, DriveType::Hdd);
    }

    #[test]
    fn overrides_change_only_the_named_limits() {
        let threads = NonZeroUsize::new(12).unwrap();
        let mut config = DriveConfig::default();
        config.drive_types.insert(
            DriveType::Ssd,
            LimitOverrides {
                threads: Some(threads),
                ..LimitOverrides::default()
            },
        );
        let defaults = DriveType::Ssd.default_limits();
        assert_eq!(config.limits(DriveType::Ssd), DriveLimits { threads, ..defaults });
        assert_eq!(config.limits(DriveType::Hdd), DriveType::Hdd.default_limits());
    }

    #[test]
    fn volumes_of_one_disk_with_different_types_are_warned_about() {
        let config = config(&[("C:", DriveType::Nvme), ("D:", DriveType::Hdd), ("E:", DriveType::Hdd)]);
        let info = |disk, name: &str| config.classify(drive(disk, name, None, None));
        assert_eq!(
            mixed_type_warnings(&[info(0, "C:"), info(1, "D:"), info(1, "E:")]),
            Vec::<String>::new()
        );
        let warnings = mixed_type_warnings(&[info(0, "C:"), info(0, "D:"), info(1, "E:")]);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("C: (nvme) and D: (hdd)"), "{warnings:?}");
        assert!(warnings[0].contains("so hdd applies"), "{warnings:?}");
    }

    #[test]
    fn stricter_limits_take_the_smaller_numbers() {
        let nvme = DriveType::Nvme.default_limits();
        let hdd = DriveType::Hdd.default_limits();
        assert_eq!(nvme.stricter(hdd), hdd);
        assert_eq!(hdd.stricter(nvme), hdd);
    }

    #[test]
    fn a_copy_uses_the_drives_of_its_sources_and_its_target() {
        let tree = TempTree::with_entries(&["one/a.txt", "two/b.txt"]);
        let sources = [tree.join("one/a.txt"), tree.join("two/b.txt")];
        let job = |operation| {
            TransferJob::new(operation, sources.clone(), &tree.join("to"), TransferOptions::default()).unwrap()
        };
        let map = DriveMap::default();
        let drives = map.drives_of_job(&job(Operation::Copy)).unwrap();
        assert_ne!(drives.reads, Vec::new());
        assert_eq!(drives.reads, drives.writes);
        assert_eq!(
            map.drives_of_job(&job(Operation::Move)).unwrap(),
            JobDrives::default(),
            "a rename uses no slots"
        );
    }

    #[test]
    fn the_threads_of_a_job_follow_its_slowest_drive_unless_they_are_given() {
        let slot = |drive_type: DriveType, threads| DriveSlot {
            id: DriveId::Disk(threads),
            limits: DriveLimits {
                threads: NonZeroUsize::new(threads as usize).unwrap(),
                ..drive_type.default_limits()
            },
        };
        let drives = JobDrives {
            reads: vec![slot(DriveType::Nvme, 16)],
            writes: vec![slot(DriveType::Hdd, 2)],
        };
        let mut options = TransferOptions::default();
        let settings = drives.run_settings(&options);
        assert_eq!(settings.threads.get(), 2);
        assert!(settings.separate_large_files);
        assert!(!settings.overlap_verification);
        options.threads = NonZeroUsize::new(7);
        assert_eq!(drives.run_settings(&options).threads.get(), 7);

        let reversed = JobDrives {
            reads: drives.writes,
            writes: drives.reads,
        };
        assert!(reversed.run_settings(&options).overlap_verification);
    }
}
