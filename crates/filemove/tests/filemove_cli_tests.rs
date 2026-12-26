//! End to end tests of the `filemove` binary on temporary trees, without the user's config, databases, or index.

use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::time::Duration;

use cli_tools_common::test_support::TempTree;
use cli_tools_db::locks::{AcquireOutcome, ActiveLockStore};
use cli_tools_filemove::config::FilemoveConfig;
use cli_tools_filemove::{
    IndexSync, JobCommand, JobId, JobLocks, JobQueue, JobState, QueueHost, QueueServer, QueueSetup, SystemBackend,
};
use filefind_common::test_support::IndexFixture;

/// A tree with files to transfer, and a home for the state of the tool.
struct Sandbox {
    tree: TempTree,
}

impl Sandbox {
    /// Create the sandbox with files in nested directories.
    fn new() -> Self {
        let tree = TempTree::new();
        for name in [
            "show/season/one.mkv",
            "show/season/two.mkv",
            "show/info.txt",
            "clip.mkv",
        ] {
            tree.file_with(&format!("files/from/{name}"), name);
        }
        tree.dir("files/from/show/empty");
        tree.dir("home");
        Self { tree }
    }

    /// Path below the directory with the files.
    fn path(&self, relative: &str) -> PathBuf {
        self.tree.join("files").join(relative)
    }

    /// Path of the lock database.
    fn database(&self) -> PathBuf {
        self.tree.join("home/cli-tools.redb")
    }

    /// Pipe or socket of a queue that only this sandbox knows.
    fn queue_path(&self) -> PathBuf {
        let name = self
            .tree
            .path()
            .file_name()
            .expect("a temporary directory has a name")
            .to_string_lossy()
            .into_owned();
        if cfg!(windows) {
            PathBuf::from(format!(r"\\.\pipe\filemove-cli-test-{name}"))
        } else {
            self.tree.join("home/queue.sock")
        }
    }

    /// Run a queue for the tool in this process.
    fn start_queue(&self) -> (JobQueue, QueueServer) {
        let host = QueueHost::bind(&self.queue_path()).expect("the pipe should be free");
        let queue = JobQueue::new(QueueSetup {
            config: FilemoveConfig::default(),
            backend: Arc::new(SystemBackend::default()),
            locks: JobLocks::new(None),
            journal: None,
            index: IndexSync::new(Duration::ZERO, |_| {}),
        })
        .expect("a queue without a journal should start");
        let server = host.serve(queue.clone(), |_| {});
        (queue, server)
    }

    /// The files below the directory with the files.
    fn files(&self) -> Vec<String> {
        self.tree
            .files()
            .into_iter()
            .filter_map(|file| file.strip_prefix("files/").map(str::to_string))
            .collect()
    }

    /// Build a command that knows nothing of the user.
    fn command(&self, arguments: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_filemove"));
        command
            .args(arguments)
            .current_dir(self.path(""))
            .env("CLI_TOOLS_CONFIG", "")
            .env("CLI_TOOLS_DB", self.database())
            .env("FILEFIND_DB", self.tree.join("home/filefind.redb"))
            .env("FILEFIND_CONFIG", self.tree.join("home/filefind.toml"))
            .env("FILEMOVE_IPC_PATH", self.queue_path())
            .env("FILEMOVE_GUI", "")
            .env("NO_COLOR", "1");
        command
    }

    /// Run the tool, and check whether it succeeds.
    fn run(&self, arguments: &[&str], expect_success: bool) -> String {
        output_text(
            &self
                .command(arguments)
                .stdin(Stdio::null())
                .output()
                .expect("filemove should run"),
            expect_success,
        )
    }
}

/// Check the exit code, and return everything the tool printed.
fn output_text(output: &Output, expect_success: bool) -> String {
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.status.success(), expect_success, "{text}");
    text
}

#[test]
fn copies_a_nested_tree() {
    let sandbox = Sandbox::new();
    let output = sandbox.run(&["copy", "from/show", "from/clip.mkv", "to"], true);
    assert!(output.contains("Copied 4 of 4 files"), "{output}");
    assert!(output.contains("4 verified"), "{output}");
    let files = sandbox.files();
    assert_eq!(files.len(), 8);
    for name in ["show/season/one.mkv", "show/info.txt", "clip.mkv"] {
        assert_eq!(fs::read_to_string(sandbox.path("to").join(name)).unwrap(), name);
    }
    assert!(sandbox.path("to/show/empty").is_dir());
}

#[test]
fn moves_a_nested_tree_and_leaves_nothing_behind() {
    let sandbox = Sandbox::new();
    let output = sandbox.run(&["move", "from/show", "from/clip.mkv", "to", "--verbose"], true);
    assert!(output.contains("Moved 2 of 2 files"), "{output}");
    assert_eq!(
        sandbox.files(),
        [
            "to/clip.mkv",
            "to/show/info.txt",
            "to/show/season/one.mkv",
            "to/show/season/two.mkv"
        ]
    );
}

#[test]
fn print_mode_changes_nothing() {
    let sandbox = Sandbox::new();
    let before = sandbox.tree.snapshot();
    for command in ["copy", "move"] {
        let output = sandbox.run(&[command, "from/show", "from/clip.mkv", "to", "--print"], true);
        assert!(output.contains("nothing was changed"), "{output}");
        assert!(output.contains("clip.mkv"), "{output}");
        assert_eq!(sandbox.tree.snapshot(), before);
    }
}

#[test]
fn existing_targets_are_kept_without_an_answer_and_follow_the_policy() {
    let sandbox = Sandbox::new();
    sandbox.tree.file_with("files/to/clip.mkv", "old");
    let target = sandbox.path("to/clip.mkv");
    for arguments in [&["-u"][..], &["--conflict", "skip"], &[]] {
        let output = sandbox.run(&[&["copy", "from/clip.mkv", "to"], arguments].concat(), true);
        assert!(output.contains("1 skipped"), "{output}");
        assert_eq!(fs::read_to_string(&target).unwrap(), "old");
    }
    sandbox.run(&["copy", "from/clip.mkv", "to", "-c", "rename"], true);
    assert_eq!(fs::read_to_string(sandbox.path("to/clip (2).mkv")).unwrap(), "clip.mkv");
    sandbox.run(&["copy", "from/clip.mkv", "to", "-c", "overwrite"], true);
    assert_eq!(fs::read_to_string(&target).unwrap(), "clip.mkv");
}

#[test]
fn a_typed_answer_decides_a_conflict() {
    let sandbox = Sandbox::new();
    sandbox.tree.file_with("files/to/clip.mkv", "old");
    let mut child = sandbox
        .command(&["move", "from/clip.mkv", "to"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"o\n").unwrap();
    let output = output_text(&child.wait_with_output().unwrap(), true);
    assert!(output.contains("already exists"), "{output}");
    assert_eq!(fs::read_to_string(sandbox.path("to/clip.mkv")).unwrap(), "clip.mkv");
    assert!(!sandbox.path("from/clip.mkv").exists());
}

#[test]
fn sources_come_from_a_list() {
    let sandbox = Sandbox::new();
    let list = sandbox.path("list.txt");
    fs::write(&list, "from/clip.mkv\n\nfrom/show/info.txt\n").unwrap();
    sandbox.run(&["move", "--list", "list.txt", "to"], true);
    assert!(sandbox.path("to/clip.mkv").is_file());
    assert!(sandbox.path("to/info.txt").is_file());
}

#[test]
fn a_missing_source_fails_but_the_rest_is_transferred() {
    let sandbox = Sandbox::new();
    let output = sandbox.run(&["copy", "from/gone.mkv", "from/clip.mkv", "to"], false);
    assert!(output.contains("gone.mkv"), "{output}");
    assert!(output.contains("1 failed"), "{output}");
    assert!(sandbox.path("to/clip.mkv").is_file());
}

#[test]
fn a_file_as_the_target_is_refused() {
    let sandbox = Sandbox::new();
    let output = sandbox.run(&["move", "from/show/info.txt", "from/clip.mkv"], false);
    assert!(output.contains("not a directory"), "{output}");
    assert!(sandbox.path("from/show/info.txt").is_file());
}

#[test]
fn a_file_in_use_by_another_tool_fails_and_stays() {
    let sandbox = Sandbox::new();
    let store = ActiveLockStore::open_at(sandbox.database(), "vconvert").unwrap();
    let busy = [sandbox.path("from/show/season/one.mkv")];
    let AcquireOutcome::Acquired(_guard) = store.try_acquire(&busy, "convert").unwrap() else {
        unreachable!("nothing else holds the file");
    };
    let output = sandbox.run(&["move", "from/show", "to"], false);
    assert!(output.contains("In use by vconvert"), "{output}");
    assert!(busy[0].is_file());
    assert!(sandbox.path("to/show/season/two.mkv").is_file());
}

#[test]
fn drives_shows_the_configured_type() {
    let sandbox = Sandbox::new();
    let config = sandbox.tree.file_with(
        "home/cli-tools.toml",
        "[filemove.drives]\n'\\\\missing-server\\share' = \"ssd\"\n\"C:\" = \"hdd\"\n",
    );
    let output = output_text(
        &sandbox
            .command(&["drives"])
            .env("CLI_TOOLS_CONFIG", config)
            .output()
            .unwrap(),
        true,
    );
    let line_of = |name: &str| {
        let line = output.lines().find(|line| line.starts_with(name));
        line.unwrap_or_else(|| panic!("{name} is not in {output}"))
    };
    assert!(line_of(r"\\missing-server\share").contains("ssd"), "{output}");
    let drive = line_of("C:");
    assert!(drive.contains("hdd") && drive.contains("configured"), "{output}");
}

#[test]
fn the_index_follows_moved_files_and_directories() {
    let sandbox = Sandbox::new();
    let root = sandbox.path("");
    let entries = [
        "from",
        "from/show",
        "from/show/season",
        "from/show/season/one.mkv",
        "from/show/season/two.mkv",
        "from/show/info.txt",
        "from/clip.mkv",
    ]
    .map(|name| sandbox.path(name));
    let index = IndexFixture::create(&sandbox.tree.join("home/filefind.redb"), &root, &entries);

    let output = sandbox
        .command(&["move", "from/show", "from/clip.mkv", "to"])
        .envs(index.environment())
        .output()
        .unwrap();
    output_text(&output, true);

    assert_eq!(index.pending_change_count(), 2);
    let paths = index.indexed_paths();
    for path in ["to/show", "to/show/season/one.mkv", "to/show/info.txt", "to/clip.mkv"] {
        assert!(
            paths.iter().any(|indexed| indexed == path),
            "{path} is not in {paths:?}"
        );
    }
    assert!(!paths.iter().any(|path| path.starts_with("from/show")), "{paths:?}");
}

#[test]
fn copied_files_and_directories_are_added_to_the_index() {
    let sandbox = Sandbox::new();
    let root = sandbox.path("");
    // The sources are not in the index, so a move cannot carry their entries over.
    let index = IndexFixture::create(&sandbox.tree.join("home/filefind.redb"), &root, &[]);
    let output = sandbox
        .command(&["copy", "from/show", "from/clip.mkv", "to"])
        .envs(index.environment())
        .output()
        .unwrap();
    output_text(&output, true);

    assert_eq!(
        index.indexed_paths(),
        [
            "to/clip.mkv",
            "to/show",
            "to/show/empty",
            "to/show/info.txt",
            "to/show/season",
            "to/show/season/one.mkv",
            "to/show/season/two.mkv"
        ]
    );
}

#[test]
fn a_running_queue_takes_the_transfer() {
    let sandbox = Sandbox::new();
    let (queue, _server) = sandbox.start_queue();
    assert!(sandbox.run(&["jobs"], true).contains("The queue is empty"));

    let output = sandbox.run(&["copy", "from/show", "to"], true);

    assert_eq!(output.trim(), "Queued as job 1");
    assert!(queue.wait_until_idle(Duration::from_secs(20)));
    // The job may not have started when the queue was asked first.
    let mut revision = 0;
    while !queue.jobs()[0].state.is_final() {
        revision = queue.wait_for_change(revision, Duration::from_secs(20));
    }
    assert_eq!(fs::read_dir(sandbox.path("to/show/season")).unwrap().count(), 2);
    let output = sandbox.run(&["jobs"], true);
    assert!(
        output.contains("finished") && output.contains("3 of 3 files"),
        "{output}"
    );
}

#[test]
fn a_job_of_the_queue_is_controlled() {
    let sandbox = Sandbox::new();
    let (queue, _server) = sandbox.start_queue();
    // The question about the existing file keeps the job running.
    sandbox.tree.file_with("files/to/clip.mkv", "other contents");
    sandbox.run(&["copy", "from/clip.mkv", "to", "-c", "ask"], true);
    let mut revision = 0;
    while queue.jobs()[0].conflict.is_none() {
        revision = queue.wait_for_change(revision, Duration::from_secs(20));
    }
    assert!(sandbox.run(&["jobs"], true).contains("waiting for an answer"));

    sandbox.run(&["pause", "1"], true);
    assert_eq!(queue.jobs()[0].state, JobState::Paused);
    sandbox.run(&["resume", "1"], true);
    assert_eq!(queue.jobs()[0].state, JobState::Running);
    sandbox.run(&["cancel", "1"], true);
    assert!(queue.wait_until_idle(Duration::from_secs(20)));
    assert_eq!(queue.jobs()[0].state, JobState::Cancelled);
    let output = sandbox.run(&["cancel", "1"], false);
    assert!(output.contains("Job 1 has ended"), "{output}");
    queue.command(JobId(1), JobCommand::Remove).unwrap();
}

#[test]
fn a_transfer_runs_here_when_asked_to_or_without_a_queue() {
    let sandbox = Sandbox::new();
    assert!(sandbox.run(&["jobs"], true).contains("No queue is running"));
    let output = sandbox.run(&["pause", "1"], false);
    assert!(output.contains("No queue is running"), "{output}");

    let (queue, _server) = sandbox.start_queue();
    let output = sandbox.run(&["copy", "from/clip.mkv", "to", "--no-gui"], true);
    assert!(output.contains("Copied 1 of 1 files"), "{output}");
    assert_eq!(queue.jobs(), []);
}
