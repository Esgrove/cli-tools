//! Tests of the shared database and the lock store with a second process holding the database open.
//!
//! Windows locks the header region of an open `redb` file for other handles,
//! and decides whether a lock owner is alive by asking the system about its process ID.
//! Both only show with a real second process, which the tests start from this test binary:
//! `child_holds_the_database` is that process when [`HOLDER_DIRECTORY_ENV`] is set, and does nothing otherwise.

#![cfg(windows)]

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use cli_tools_db::store::{self, DatabaseFileFormat};
use cli_tools_db::{AcquireOutcome, ActiveLockStore};
use redb::{ReadableDatabase, ReadableTable, TableDefinition};
use tempfile::TempDir;

/// Environment variable naming the directory the holder process works in.
const HOLDER_DIRECTORY_ENV: &str = "CLI_TOOLS_DB_TEST_HOLDER_DIRECTORY";

/// Name of the test that acts as the holder process.
const HOLDER_TEST_NAME: &str = "child_holds_the_database";

/// File name of the database inside the holder directory.
const DATABASE_NAME: &str = "cli-tools.redb";

/// File name of the file the holder process locks.
const LOCKED_FILE_NAME: &str = "video.mp4";

/// File the holder process creates once it holds the database and the lock.
const READY_MARKER_NAME: &str = "holder-ready";

/// Longest time a test waits for the holder process to become ready or to exit.
const HOLDER_TIMEOUT: Duration = Duration::from_secs(30);

/// Delay between the checks on the holder process.
const HOLDER_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Table both processes write a row to.
const SAMPLE_TABLE: TableDefinition<&str, u64> = TableDefinition::new("sample_items");

/// A second process that holds the database open and a lock on one file until it is told to exit.
struct Holder {
    /// The holder process, whose standard input stays open while it should keep running.
    child: Child,
}

impl Holder {
    /// Start the holder process in `directory` and wait until it holds the database and the lock.
    fn start(directory: &Path) -> Self {
        let child = Command::new(env::current_exe().expect("the test binary has a path"))
            .args(["--exact", HOLDER_TEST_NAME])
            .env(HOLDER_DIRECTORY_ENV, directory)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("the holder process should start");
        let mut holder = Self { child };
        let ready_marker = directory.join(READY_MARKER_NAME);
        let deadline = Instant::now() + HOLDER_TIMEOUT;
        while !ready_marker.exists() {
            let exited = holder.child.try_wait().expect("the holder process state is readable");
            assert!(exited.is_none(), "the holder process exited early: {exited:?}");
            assert!(Instant::now() < deadline, "the holder process did not become ready");
            std::thread::sleep(HOLDER_POLL_INTERVAL);
        }
        holder
    }

    /// Process ID of the holder process.
    fn process_id(&self) -> u32 {
        self.child.id()
    }

    /// Let the holder process release everything and exit on its own.
    fn finish(mut self) {
        drop(self.child.stdin.take());
        let deadline = Instant::now() + HOLDER_TIMEOUT;
        while self
            .child
            .try_wait()
            .expect("the holder process state is readable")
            .is_none()
        {
            assert!(Instant::now() < deadline, "the holder process did not exit");
            std::thread::sleep(HOLDER_POLL_INTERVAL);
        }
    }

    /// End the holder process at once, so it releases nothing itself.
    fn kill(mut self) {
        self.child.kill().expect("the holder process should be killed");
        self.child.wait().expect("the holder process should be reaped");
    }
}

impl Drop for Holder {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Read the value stored for `key` in the sample table of the database at `database_path`.
fn stored_value(database_path: &Path, key: &str) -> Option<u64> {
    let database = store::open_read_only_at(database_path).expect("the database should open")?;
    let read_txn = database.begin_read().expect("a read transaction should start");
    let table = store::open_table_if_exists(&read_txn, SAMPLE_TABLE).expect("the table should open")?;
    table
        .get(key)
        .expect("the key should be readable")
        .map(|value| value.value())
}

/// The holder process of the other tests, which does nothing in a normal test run.
#[test]
fn child_holds_the_database() {
    let Some(directory) = env::var_os(HOLDER_DIRECTORY_ENV).map(PathBuf::from) else {
        return;
    };
    let database_path = directory.join(DATABASE_NAME);
    let database = store::open_at(&database_path).unwrap();
    let write_txn = database.begin_write().unwrap();
    {
        let mut table = write_txn.open_table(SAMPLE_TABLE).unwrap();
        table.insert("from-holder", 1).unwrap();
    }
    write_txn.commit().unwrap();

    let lock_store = ActiveLockStore::open_at(database_path, "holder").unwrap();
    let locked_file = directory.join(LOCKED_FILE_NAME);
    let AcquireOutcome::Acquired(guard) = lock_store.try_acquire(&[locked_file], "hold").unwrap() else {
        panic!("the holder process should get the lock");
    };
    fs::write(directory.join(READY_MARKER_NAME), b"").unwrap();

    // The read returns when the test that started this process closes the pipe.
    let mut line = String::new();
    let _ = std::io::stdin().read_line(&mut line);
    drop(guard);
    drop(database);
}

#[test]
fn a_database_another_process_holds_open_is_recognized_and_shared() {
    let directory = TempDir::new().unwrap();
    let database_path = directory.path().join(DATABASE_NAME);
    let holder = Holder::start(directory.path());

    assert_eq!(
        store::inspect_database_file(&database_path).unwrap(),
        DatabaseFileFormat::Redb
    );
    assert_eq!(stored_value(&database_path, "from-holder"), Some(1));

    let database = store::open_at(&database_path).unwrap();
    let write_txn = database.begin_write().unwrap();
    {
        let mut table = write_txn.open_table(SAMPLE_TABLE).unwrap();
        table.insert("from-test", 2).unwrap();
    }
    write_txn.commit().unwrap();
    drop(database);

    holder.finish();
    assert_eq!(stored_value(&database_path, "from-holder"), Some(1));
    assert_eq!(stored_value(&database_path, "from-test"), Some(2));
}

#[test]
fn a_lock_holds_while_its_process_lives_and_is_released_when_the_process_exits() {
    let directory = TempDir::new().unwrap();
    let database_path = directory.path().join(DATABASE_NAME);
    let locked_file = directory.path().join(LOCKED_FILE_NAME);
    let holder = Holder::start(directory.path());
    let lock_store = ActiveLockStore::open_at(database_path, "test").unwrap();

    let holder_lock = lock_store.is_locked_by_other(&locked_file).unwrap().unwrap();
    assert_eq!(holder_lock.pid, holder.process_id());
    assert_eq!(holder_lock.tool, "holder");
    assert!(matches!(
        lock_store
            .try_acquire(std::slice::from_ref(&locked_file), "take")
            .unwrap(),
        AcquireOutcome::AlreadyLocked(_)
    ));

    holder.finish();

    assert_eq!(lock_store.is_locked_by_other(&locked_file).unwrap(), None);
    assert!(matches!(
        lock_store
            .try_acquire(std::slice::from_ref(&locked_file), "take")
            .unwrap(),
        AcquireOutcome::Acquired(_)
    ));
}

#[test]
fn the_lock_of_a_killed_process_is_stale_and_can_be_taken() {
    let directory = TempDir::new().unwrap();
    let database_path = directory.path().join(DATABASE_NAME);
    let locked_file = directory.path().join(LOCKED_FILE_NAME);
    let holder = Holder::start(directory.path());
    let lock_store = ActiveLockStore::open_at(database_path, "test").unwrap();
    assert!(lock_store.is_locked_by_other(&locked_file).unwrap().is_some());

    holder.kill();

    assert_eq!(lock_store.is_locked_by_other(&locked_file).unwrap(), None);
    assert!(matches!(
        lock_store
            .try_acquire(std::slice::from_ref(&locked_file), "take")
            .unwrap(),
        AcquireOutcome::Acquired(_)
    ));
}
