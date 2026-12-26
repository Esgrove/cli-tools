//! Test of several processes that create the shared database at the same moment.
//!
//! Each process is this test binary again:
//! `child_opens_the_database` opens the database when [`DATABASE_ENV`] is set, and does nothing otherwise.

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

use cli_tools_db::store;
use tempfile::TempDir;

/// Environment variable naming the database that a child process opens.
const DATABASE_ENV: &str = "CLI_TOOLS_DB_TEST_CREATED_DATABASE";

/// Name of the test that acts as the child process.
const CHILD_TEST_NAME: &str = "child_opens_the_database";

/// Extension of the file that lets the waiting child processes start.
const START_EXTENSION: &str = "start";

/// Number of processes that open one database.
const PROCESS_COUNT: usize = 6;

/// Number of databases that are created.
const ROUND_COUNT: usize = 5;

/// The child process of the other test, which does nothing in a normal test run.
#[test]
fn child_opens_the_database() {
    let Some(path) = env::var_os(DATABASE_ENV).map(PathBuf::from) else {
        return;
    };
    let start = path.with_extension(START_EXTENSION);
    while !start.exists() {
        std::thread::sleep(Duration::from_millis(1));
    }
    store::open_at(&path).unwrap();
}

#[test]
fn processes_can_create_one_database_at_the_same_time() {
    for _ in 0..ROUND_COUNT {
        let directory = TempDir::new().unwrap();
        let path = directory.path().join("cli-tools.redb");
        let children: Vec<_> = (0..PROCESS_COUNT)
            .map(|_| {
                Command::new(env::current_exe().unwrap())
                    .args(["--exact", CHILD_TEST_NAME, "--nocapture"])
                    .env(DATABASE_ENV, &path)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::piped())
                    .spawn()
                    .unwrap()
            })
            .collect();
        fs::write(path.with_extension(START_EXTENSION), b"").unwrap();
        for child in children {
            let output = child.wait_with_output().unwrap();
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        }
    }
}
