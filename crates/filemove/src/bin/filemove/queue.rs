//! Handing jobs to the queue of the window, and showing and controlling the jobs in it.

#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use cli_tools_common::{format_size, print_error};
use colored::Colorize;

use cli_tools_filemove::{JobCommand, JobId, JobState, JobStatus, QueueClient, TransferJob, WaitReason};

/// Environment variable that names another window program. An empty value means that there is none.
const GUI_PATH_ENV: &str = "FILEMOVE_GUI";

/// Name of the window program, which is installed next to this one.
const GUI_NAME: &str = "filemove-gui";

/// Longest wait for a window that was just started.
const START_TIMEOUT: Duration = Duration::from_secs(15);

/// Time between two attempts to reach a window that was just started.
const START_INTERVAL: Duration = Duration::from_millis(20);

/// Give a job to the running queue, or to a window that is started for it.
///
/// Returns `None` when there is neither, so the job has to run here.
pub fn hand_off(job: &TransferJob) -> Result<Option<JobId>> {
    let client = QueueClient::default();
    let submit = || {
        client
            .submit(job.clone())
            .context("The queue did not take the transfer, use --no-gui to run it here")
    };
    if let Some(id) = submit()? {
        return Ok(Some(id));
    }
    let Some(gui) = gui_path() else {
        return Ok(None);
    };
    start_detached(&gui)?;
    let start = Instant::now();
    while start.elapsed() < START_TIMEOUT {
        if let Some(id) = submit()? {
            return Ok(Some(id));
        }
        std::thread::sleep(START_INTERVAL);
    }
    anyhow::bail!(
        "{} did not start its queue, use --no-gui to run the transfer here",
        gui.display()
    )
}

/// Print the jobs of the running queue.
pub fn print_jobs() -> Result<()> {
    match QueueClient::default().jobs()? {
        None => println!("No queue is running"),
        Some(jobs) if jobs.is_empty() => println!("The queue is empty"),
        Some(jobs) => {
            for job in &jobs {
                println!("{}", describe_job(job));
                if let Some(message) = &job.message {
                    print_error!("{message}");
                }
            }
        }
    }
    Ok(())
}

/// Change a job of the running queue.
pub fn control(id: u64, command: JobCommand) -> Result<()> {
    QueueClient::default()
        .command(JobId(id), command)?
        .context("No queue is running")
}

/// Path of the window program, if it is installed.
fn gui_path() -> Option<PathBuf> {
    let path = match std::env::var_os(GUI_PATH_ENV) {
        Some(path) => PathBuf::from(path),
        None => std::env::current_exe()
            .ok()?
            .with_file_name(format!("{GUI_NAME}{}", std::env::consts::EXE_SUFFIX)),
    };
    path.is_file().then_some(path)
}

/// Start a program that outlives this one and its terminal.
fn start_detached(program: &Path) -> Result<()> {
    let mut command = Command::new(program);
    command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
    command
        .spawn()
        .with_context(|| format!("Failed to start {}", program.display()))?;
    Ok(())
}

/// One line about a job.
fn describe_job(job: &JobStatus) -> String {
    let progress = &job.progress;
    let state = match (job.state, job.wait) {
        _ if job.conflict.is_some() => "waiting for an answer".yellow(),
        (JobState::Waiting, Some(WaitReason::Job(id))) => format!("awaiting job {id}").normal(),
        (JobState::Waiting, Some(WaitReason::Drives)) => "finding its drives".normal(),
        (JobState::Waiting, _) => "in queue".normal(),
        (JobState::Running, _) if progress.is_verifying => "verifying".green(),
        (JobState::Running, _) => "running".green(),
        (JobState::Paused, _) => "paused".yellow(),
        (JobState::Finished, _) => "finished".green(),
        (JobState::Cancelled, _) => "cancelled".yellow(),
        (JobState::Failed, _) => "failed".red(),
    };
    let others = match job.source_count.saturating_sub(1) {
        0 => String::new(),
        count => format!(" and {count} more"),
    };
    let counts = if progress.files_total > 0 {
        format!(
            "  {} of {} files, {} of {}",
            progress.files_done,
            progress.files_total,
            format_size(progress.bytes_done),
            format_size(progress.bytes_total)
        )
    } else {
        String::new()
    };
    let failed = match progress.files_failed {
        0 => String::new(),
        count => format!(", {count} failed").red().to_string(),
    };
    format!(
        "{:>3}  {state}  {} {}{others} -> {}{counts}{failed}",
        job.id.0,
        job.operation,
        job.source.display(),
        job.target.display()
    )
}

#[cfg(test)]
mod test_describe_job {
    use cli_tools_filemove::{JobSnapshot, Operation, TransferOptions};

    use super::*;

    fn status(state: JobState, wait: Option<WaitReason>) -> JobStatus {
        JobStatus {
            id: JobId(7),
            operation: Operation::Move,
            source: PathBuf::from("from"),
            source_count: 3,
            target: PathBuf::from("to"),
            options: TransferOptions::default(),
            state,
            progress: JobSnapshot::default(),
            wait,
            conflict: None,
            message: None,
        }
    }

    #[test]
    fn a_waiting_job_names_what_it_waits_for() {
        let line = describe_job(&status(JobState::Waiting, Some(WaitReason::Job(JobId(4)))));
        assert_eq!(line, "  7  awaiting job 4  move from and 2 more -> to");
        let line = describe_job(&status(JobState::Waiting, None));
        assert_eq!(line, "  7  in queue  move from and 2 more -> to");
    }

    #[test]
    fn a_started_job_shows_its_progress() {
        let mut status = status(JobState::Running, None);
        status.source_count = 1;
        status.progress.files_total = 4;
        status.progress.files_done = 2;
        let line = describe_job(&status);
        assert!(line.contains("move from -> to  2 of 4 files, "), "{line}");
        assert!(!line.contains("failed"), "{line}");
        status.progress.files_failed = 1;
        assert!(describe_job(&status).contains("1 failed"));
    }
}
