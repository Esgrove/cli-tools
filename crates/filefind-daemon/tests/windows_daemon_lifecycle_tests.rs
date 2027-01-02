//! End-to-end subprocess lifecycle tests for `filefindd` on Windows.
//!
//! Spawns the compiled `filefindd` binary with a private `FILEFIND_CONFIG`, `FILEFIND_DB`,
//! and a uniquely named `FILEFIND_IPC_PATH` pipe, indexing two temporary roots.
//! The daemon has no terminal, so it logs to a file, which `FILEFIND_LOG_DIR` keeps in the private directory.
//! The host index and a running daemon are never touched.
//! Without administrator rights the roots are walked and watched,
//! and with them the daemon reads the MFT and follows the USN journal of their drive,
//! so the tests assert only what holds for both.
//! No test starts the daemon without configured paths,
//! since an empty path list makes it index every local NTFS drive on Windows.

#![cfg(windows)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use cli_tools_common::test_support::TempTree;
use filefind_common::{DaemonStateInfo, Database, IpcClient};
use tempfile::TempDir;

/// Longest time a test waits for the daemon to reach a state or to index a change.
const DAEMON_TIMEOUT: Duration = Duration::from_secs(20);

/// Counter that gives every sandbox of this process its own pipe name.
static NEXT_PIPE_NUMBER: AtomicU32 = AtomicU32::new(0);

/// Guard that ends a spawned `filefindd` process and reaps it when dropped.
struct ChildGuard {
    /// The daemon process, or `None` once it has exited.
    child: Option<Child>,
}

/// Isolated test environment with a private config, database, pipe, and two separate roots.
struct DaemonSandbox {
    /// Directory holding the config and the database, outside both roots.
    runtime_dir: TempDir,
    /// First indexed root.
    root_a: TempTree,
    /// Second indexed root, kept separate from the first.
    root_b: TempTree,
    /// Private `filefind.toml` passed to the daemon.
    config_path: PathBuf,
    /// Private index database passed to the daemon.
    database_path: PathBuf,
    /// Private named pipe the daemon listens on.
    pipe_path: PathBuf,
}

impl ChildGuard {
    /// Wrap a spawned child process for automatic cleanup.
    const fn new(child: Child) -> Self {
        Self { child: Some(child) }
    }

    /// Wait for the child to exit before `timeout`, returning whether it exited with status 0.
    fn wait_until_exit(&mut self, timeout: Duration) -> bool {
        let Some(ref mut child) = self.child else {
            return true;
        };
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Ok(Some(status)) = child.try_wait() {
                self.child = None;
                return status.success();
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl DaemonSandbox {
    /// Build a sandbox with two empty roots and a `filefind.toml` that indexes both.
    fn new() -> Self {
        let runtime_dir = TempDir::new().expect("create runtime directory");
        let root_a = TempTree::new();
        let root_b = TempTree::new();
        let config_path = runtime_dir.path().join("filefind.toml");
        let database_path = runtime_dir.path().join("filefind.redb");
        let pipe_path = unique_pipe_path();

        let config_toml = format!(
            "[daemon]\n\
             paths = [{:?}, {:?}]\n\
             exclude = [\"ignored_dir\"]\n\
             exclude_patterns = [\"*.tmp\"]\n\
             scan_interval_seconds = 3600\n\
             database_path = {:?}\n",
            canonical(root_a.path()).to_string_lossy(),
            canonical(root_b.path()).to_string_lossy(),
            database_path.to_string_lossy(),
        );
        fs::write(&config_path, config_toml).expect("write config");

        Self {
            runtime_dir,
            root_a,
            root_b,
            config_path,
            database_path,
            pipe_path,
        }
    }

    /// Return the canonical path of the first temporary root.
    fn root_a_path(&self) -> PathBuf {
        canonical(self.root_a.path())
    }

    /// Return the canonical path of the second temporary root.
    fn root_b_path(&self) -> PathBuf {
        canonical(self.root_b.path())
    }

    /// Build a `filefindd` command isolated from the config, index, and daemon of the host.
    fn command(&self, args: &[&str]) -> Command {
        isolated_command(args, &self.config_path, &self.database_path, &self.pipe_path)
    }

    /// Run a short-lived `filefindd` subcommand to completion.
    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().expect("run filefindd")
    }

    /// Spawn `filefindd start -f` as a foreground child guarded by [`ChildGuard`].
    ///
    /// The daemon output goes to [`Self::daemon_log_path`], so a failing test can show it.
    fn spawn_foreground(&self) -> ChildGuard {
        let log = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.daemon_log_path())
            .expect("open daemon log");
        let child = self
            .command(&["start", "-f"])
            .stdout(log.try_clone().expect("clone daemon log handle"))
            .stderr(log)
            .spawn()
            .expect("spawn foreground filefindd");
        ChildGuard::new(child)
    }

    /// Return the file that collects the output of every daemon this sandbox spawns.
    fn daemon_log_path(&self) -> PathBuf {
        self.runtime_dir.path().join("daemon.log")
    }

    /// Return the text of the log files the daemons of this sandbox wrote.
    fn daemon_log(&self) -> String {
        let Ok(entries) = fs::read_dir(log_directory(&self.config_path)) else {
            return String::new();
        };
        entries
            .flatten()
            .filter_map(|entry| fs::read_to_string(entry.path()).ok())
            .collect()
    }

    /// Wait until the daemon reports that it is running,
    /// failing with the last status and the daemon output otherwise.
    fn assert_running(&self, client: &IpcClient, label: &str) {
        let running = wait_until_running(client);
        assert!(
            running,
            "{label} did not reach Running\nlast status: {:?}\ndaemon output:\n{}\ndaemon log:\n{}",
            client.get_status(),
            fs::read_to_string(self.daemon_log_path()).unwrap_or_default(),
            self.daemon_log()
        );
    }

    /// Build an [`IpcClient`] connected to the private pipe of this sandbox.
    fn ipc_client(&self) -> IpcClient {
        IpcClient::with_timeout(Duration::from_secs(2)).with_pipe_path(self.pipe_path.clone())
    }

    /// Open the isolated index database of this sandbox.
    fn open_database(&self) -> Database {
        Database::open(&self.database_path).expect("open daemon database")
    }

    /// Return whether the index holds an entry for `path`.
    fn is_indexed(&self, path: &Path) -> bool {
        self.open_database()
            .get_file_by_path(&path.to_string_lossy())
            .ok()
            .flatten()
            .is_some()
    }
}

/// Return the canonical plain form of an existing path, the spelling the daemon stores.
fn canonical(path: &Path) -> PathBuf {
    dunce::canonicalize(path).expect("canonicalize path")
}

/// Return a pipe name no other sandbox or process uses.
fn unique_pipe_path() -> PathBuf {
    PathBuf::from(format!(
        r"\\.\pipe\filefind-test-lifecycle-{}-{}",
        std::process::id(),
        NEXT_PIPE_NUMBER.fetch_add(1, Ordering::Relaxed)
    ))
}

/// Directory of the log files of a daemon that reads `config_path`.
fn log_directory(config_path: &Path) -> PathBuf {
    config_path.with_file_name("logs")
}

/// Build a `filefindd` command that reads only the given config, database, and pipe.
fn isolated_command(args: &[&str], config_path: &Path, database_path: &Path, pipe_path: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_filefindd"));
    command
        .args(args)
        .env("FILEFIND_CONFIG", config_path)
        .env("FILEFIND_DB", database_path)
        .env("FILEFIND_IPC_PATH", pipe_path)
        .env("FILEFIND_LOG_DIR", log_directory(config_path))
        .env("NO_COLOR", "1")
        .stdin(Stdio::null());
    command
}

/// Poll `predicate` until it returns `true` or `timeout` elapses.
fn wait_until(timeout: Duration, mut predicate: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if predicate() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    predicate()
}

/// Assert that a `filefindd` invocation succeeded, showing its output otherwise.
fn assert_ok(output: &Output, label: &str) {
    assert!(
        output.status.success(),
        "{label} failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Wait until the daemon behind `client` reports that it is running and monitors at least one volume.
fn wait_until_running(client: &IpcClient) -> bool {
    wait_until(DAEMON_TIMEOUT, || {
        client
            .get_status()
            .is_ok_and(|status| status.state == DaemonStateInfo::Running && status.monitored_volumes >= 1)
    })
}

/// Run the one-time scan and return the volume IDs of the two roots after checking the exclusions.
fn verify_initial_scan_of_two_roots(sandbox: &DaemonSandbox, first_root: &Path, second_root: &Path) -> (i64, i64) {
    assert_ok(&sandbox.run(&["scan"]), "filefindd scan");

    let database = sandbox.open_database();
    let alpha_entry = database
        .get_file_by_path(&first_root.join("alpha.txt").to_string_lossy())
        .expect("query alpha.txt")
        .expect("alpha.txt indexed");
    let beta_entry = database
        .get_file_by_path(&second_root.join("beta.txt").to_string_lossy())
        .expect("query beta.txt")
        .expect("beta.txt indexed");
    assert!(sandbox.is_indexed(&first_root.join(r"old_pack\nested\clip.mkv")));
    for excluded in [
        first_root.join(r"ignored_dir\skip.txt"),
        second_root.join("scratch.tmp"),
    ] {
        assert!(
            !sandbox.is_indexed(&excluded),
            "{} must be excluded",
            excluded.display()
        );
    }
    (alpha_entry.volume_id, beta_entry.volume_id)
}

/// Check that a restart without a rescan request picks up the edits made while the daemon was stopped.
fn verify_offline_edits_reconcile_on_restart(sandbox: &DaemonSandbox, first_root: &Path, second_root: &Path) {
    fs::remove_file(first_root.join("alpha.txt")).expect("remove alpha.txt while stopped");
    fs::write(second_root.join("offline_added.txt"), "offline").expect("write a file while stopped");

    let client = sandbox.ipc_client();
    let mut restarted = sandbox.spawn_foreground();
    sandbox.assert_running(&client, "the restarted daemon");

    assert!(
        wait_until(DAEMON_TIMEOUT, || {
            !sandbox.is_indexed(&first_root.join("alpha.txt"))
                && sandbox.is_indexed(&second_root.join("offline_added.txt"))
        }),
        "the restart did not reconcile the edits made while the daemon was stopped"
    );

    assert_ok(&sandbox.run(&["stop"]), "second filefindd stop");
    assert!(
        restarted.wait_until_exit(DAEMON_TIMEOUT),
        "the restarted daemon did not exit cleanly"
    );
}

#[test]
fn a_malformed_config_fails_fast_and_names_the_file() {
    let runtime = TempDir::new().unwrap();
    let broken_config = runtime.path().join("broken.toml");
    fs::write(&broken_config, "[daemon\npaths = [").unwrap();
    let database_path = runtime.path().join("filefind.redb");
    let pipe_path = unique_pipe_path();

    let output = isolated_command(&["scan"], &broken_config, &database_path, &pipe_path)
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("broken.toml"), "{stderr}");
    assert!(!database_path.exists(), "a failed scan must not create the index");
}

#[test]
fn daemon_lifecycle_follows_two_roots_and_reconciles_across_a_restart() {
    let sandbox = DaemonSandbox::new();
    sandbox.root_a.file_with("alpha.txt", "initial-a");
    sandbox.root_a.file_with("old_pack/nested/clip.mkv", "video");
    sandbox.root_a.file_with("ignored_dir/skip.txt", "skip");
    sandbox.root_b.file_with("beta.txt", "hi");
    sandbox.root_b.file_with("scratch.tmp", "temp");
    let first_root = sandbox.root_a_path();
    let second_root = sandbox.root_b_path();

    let (first_volume_id, second_volume_id) = verify_initial_scan_of_two_roots(&sandbox, &first_root, &second_root);

    let mut daemon = sandbox.spawn_foreground();
    let client = sandbox.ipc_client();
    sandbox.assert_running(&client, "the daemon");

    // The pipe has one owner, so a second daemon fails to start and the first keeps answering.
    let duplicate = sandbox.run(&["start", "-f"]);
    assert!(!duplicate.status.success(), "a second daemon must fail to start");
    assert!(client.is_daemon_running(), "the first daemon must remain reachable");

    // A create, a size change, a directory rename, and an excluded create, spread over both roots.
    std::thread::sleep(Duration::from_millis(400));
    fs::write(first_root.join("live_added.txt"), "live").unwrap();
    fs::write(second_root.join("beta.txt"), "updated-longer-beta-contents").unwrap();
    fs::rename(first_root.join("old_pack"), first_root.join("new_pack")).unwrap();
    fs::write(second_root.join("live_ignored.tmp"), "ignore").unwrap();

    let live_added = first_root.join("live_added.txt").to_string_lossy().into_owned();
    let beta = second_root.join("beta.txt").to_string_lossy().into_owned();
    assert!(
        wait_until(DAEMON_TIMEOUT, || {
            let database = sandbox.open_database();
            let live_indexed = database
                .get_file_by_path(&live_added)
                .ok()
                .flatten()
                .is_some_and(|entry| entry.volume_id == first_volume_id);
            let beta_updated = database
                .get_file_by_path(&beta)
                .ok()
                .flatten()
                .is_some_and(|entry| entry.size == 28 && entry.volume_id == second_volume_id);
            live_indexed
                && beta_updated
                && sandbox.is_indexed(&first_root.join(r"new_pack\nested\clip.mkv"))
                && !sandbox.is_indexed(&first_root.join("old_pack"))
                && !sandbox.is_indexed(&first_root.join(r"old_pack\nested\clip.mkv"))
        }),
        "the daemon did not apply the live create, size change, and directory rename to the index"
    );
    assert!(!sandbox.is_indexed(&second_root.join("live_ignored.tmp")));

    let status_output = sandbox.run(&["status"]);
    assert_ok(&status_output, "filefindd status");
    assert!(String::from_utf8_lossy(&status_output.stdout).contains("running"));

    assert_ok(&sandbox.run(&["stop"]), "filefindd stop");
    assert!(
        daemon.wait_until_exit(DAEMON_TIMEOUT),
        "the daemon did not exit after stop"
    );
    assert!(
        wait_until(Duration::from_secs(5), || !client.is_daemon_running()),
        "the pipe must be gone once the daemon has stopped"
    );

    verify_offline_edits_reconcile_on_restart(&sandbox, &first_root, &second_root);
    assert!(sandbox.runtime_dir.path().join("filefind.redb").is_file());
    let pipe_name = sandbox.pipe_path.to_string_lossy();
    assert!(
        sandbox.daemon_log().contains(pipe_name.as_ref()),
        "the log of the daemon belongs in the directory of the test"
    );
}

#[test]
fn detect_lists_the_drives_without_starting_a_scan() {
    let sandbox = DaemonSandbox::new();

    let output = sandbox.run(&["detect"]);

    assert_ok(&output, "filefindd detect");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Detected Drives"), "{stdout}");
    assert!(stdout.contains("NTFS volumes"), "{stdout}");
    assert!(!sandbox.database_path.exists(), "detect must not create the index");
}
