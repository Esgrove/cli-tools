//! The queue that this process owns, and the messages from its threads to the UI thread.
//!
//! The engine runs on threads of its own.
//! A thread per kind of message waits for it and sends to a channel that the foreground executor drains,
//! so the UI thread never waits.

#[cfg(test)]
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use async_channel::{Receiver, Sender};
#[cfg(test)]
use cli_tools_common::PhysicalDrive;
use cli_tools_common::config_path;
use cli_tools_filemove::config::FilemoveConfig;
use cli_tools_filemove::drives::connected_drives;
#[cfg(windows)]
use cli_tools_filemove::explorer::ExplorerIntegration;
use cli_tools_filemove::index_sync::DEFAULT_INTERVAL;
#[cfg(test)]
use cli_tools_filemove::{DriveConfig, DriveInfo};
use cli_tools_filemove::{
    IndexSync, JobLocks, JobQueue, JobState, JobStatus, Journal, QueueHost, QueueServer, QueueSetup, StopMode,
    WindowRequest,
};

use crate::launch::LaunchRequest;
use crate::settings_store::SettingsStore;

/// Shortest time between two updates, which limits how often the window is drawn for the progress of the jobs.
const UPDATE_INTERVAL: Duration = Duration::from_millis(100);

/// Longest wait for a change while no job runs. Only the end of the window depends on it.
const IDLE_INTERVAL: Duration = Duration::from_hours(1);

/// Longest wait for the files in flight when the process ends.
const STOP_LIMIT: Duration = Duration::from_secs(5);

/// The queue of this process.
pub struct Session {
    /// The queue.
    pub queue: JobQueue,
    /// The settings of the queue.
    pub settings: SettingsStore,
    /// Receives what this launch and other processes ask of the window.
    pub window_requests: Receiver<WindowRequest>,
    /// Takes the requests of other processes.
    _server: Option<QueueServer>,
}

/// The jobs at one moment.
#[derive(Debug)]
pub struct QueueUpdate {
    /// Every job in the order of the queue.
    pub jobs: Vec<JobStatus>,
    /// When reading them began.
    pub time: Instant,
}

impl Session {
    /// Start the queue, and answer the other processes that already wait for it at the bound pipe.
    pub fn start(host: QueueHost, launch: LaunchRequest) -> Result<Self> {
        let config = FilemoveConfig::load().context("Failed to read the settings")?;
        let queue = JobQueue::new(QueueSetup {
            backend: Arc::new(config.backend()),
            config,
            locks: JobLocks::open_default().context("Failed to open the lock database")?,
            journal: Journal::open_default().context("Failed to open the stored queue")?,
            index: IndexSync::new(DEFAULT_INTERVAL, |changes| {
                for warning in filefind_common::enqueue_default(changes) {
                    tracing::warn!("{warning}");
                }
            }),
        })
        .context("Failed to read the stored queue")?;
        let (sender, window_requests) = async_channel::unbounded();
        if let Some(request) = launch.run(&queue)? {
            sender.try_send(request)?;
        }
        let server = host.serve(queue.clone(), move |request| {
            // The channel closes only when the app ends.
            let _ = sender.try_send(request);
        });
        #[cfg_attr(not(windows), expect(unused_mut, reason = "only Windows has Explorer"))]
        let mut settings = SettingsStore::new(queue.clone(), config_path(), connected_drives);
        #[cfg(windows)]
        {
            settings.explorer = ExplorerIntegration::new().ok();
        }
        Ok(Self {
            settings,
            queue,
            window_requests,
            _server: Some(server),
        })
    }

    /// A session for a test, which no other process can reach.
    #[cfg(test)]
    pub fn for_test(queue: JobQueue, config_path: PathBuf, window_requests: Receiver<WindowRequest>) -> Self {
        Self {
            settings: SettingsStore::new(queue.clone(), Some(config_path), one_drive),
            queue,
            window_requests,
            _server: None,
        }
    }
}

/// Follow the queue on a thread of its own, until the receiver is dropped.
///
/// The channel holds only the latest update, so a slow window never works through old ones.
pub fn watch(queue: JobQueue) -> Receiver<QueueUpdate> {
    let (sender, receiver) = async_channel::bounded(1);
    thread::spawn(move || send_updates(&queue, &sender));
    receiver
}

/// End the transfers of a process that quits. Their files in flight leave nothing behind and keep their sources.
pub fn stop(queue: &JobQueue) {
    queue.stop(StopMode::Cancel);
    if !queue.wait_until_idle(STOP_LIMIT) {
        tracing::error!("The transfers did not stop in {} s", STOP_LIMIT.as_secs());
    }
    queue.close();
}

/// The drives of a test, which does not depend on the machine.
#[cfg(test)]
fn one_drive(config: &DriveConfig) -> Vec<DriveInfo> {
    vec![config.classify(PhysicalDrive {
        names: vec!["T:".to_string()],
        ids: Vec::new(),
        is_nvme: None,
        has_seek_penalty: Some(false),
    })]
}

/// Send the jobs after every change, and at a steady pace while one runs.
fn send_updates(queue: &JobQueue, sender: &Sender<QueueUpdate>) {
    let mut revision = 0;
    loop {
        let time = Instant::now();
        let jobs = queue.jobs();
        let is_running = jobs.iter().any(|job| job.state == JobState::Running);
        if sender.force_send(QueueUpdate { jobs, time }).is_err() {
            return;
        }
        thread::sleep(UPDATE_INTERVAL);
        if !is_running {
            revision = queue.wait_for_change(revision, IDLE_INTERVAL);
        }
    }
}
