//! Handle of an open database that either allows writes or only reads.
//!
//! A tool opens the shared database read-only when it only shows stored data,
//! so looking at it never creates the file or runs a migration.

use anyhow::{Context, Result};
use redb::{Database, ReadOnlyDatabase, ReadTransaction, ReadableDatabase};

/// Open `redb` database with read-write or read-only access.
pub enum DatabaseHandle {
    /// The database can be read and changed.
    ReadWrite(Database),
    /// The database can only be read.
    ReadOnly(ReadOnlyDatabase),
}

impl DatabaseHandle {
    /// Begin a read transaction.
    ///
    /// # Errors
    /// Returns an error if the transaction cannot be started.
    pub fn begin_read(&self) -> Result<ReadTransaction> {
        match self {
            Self::ReadWrite(database) => database.begin_read(),
            Self::ReadOnly(database) => database.begin_read(),
        }
        .context("Failed to begin a read transaction on the database")
    }

    /// Return the database for writing.
    ///
    /// # Errors
    /// Returns an error if the database was opened read-only.
    pub fn writable(&self) -> Result<&Database> {
        match self {
            Self::ReadWrite(database) => Ok(database),
            Self::ReadOnly(_) => anyhow::bail!("The database was opened read-only"),
        }
    }
}

impl From<Database> for DatabaseHandle {
    fn from(database: Database) -> Self {
        Self::ReadWrite(database)
    }
}

impl From<ReadOnlyDatabase> for DatabaseHandle {
    fn from(database: ReadOnlyDatabase) -> Self {
        Self::ReadOnly(database)
    }
}

#[cfg(test)]
mod test_database_handle {
    use redb::{ReadableTable, TableDefinition};
    use tempfile::TempDir;

    use super::*;
    use crate::store;

    const TABLE: TableDefinition<&str, u64> = TableDefinition::new("numbers");

    /// Read the value stored under "one".
    fn stored_value(handle: &DatabaseHandle) -> u64 {
        let transaction = handle.begin_read().unwrap();
        let table = transaction.open_table(TABLE).unwrap();
        table.get("one").unwrap().unwrap().value()
    }

    #[test]
    fn only_a_read_write_handle_gives_the_database_for_writing() {
        let directory = TempDir::new().unwrap();
        let path = directory.path().join("numbers.redb");
        let handle = DatabaseHandle::from(store::open_at(&path).unwrap());

        let transaction = handle.writable().unwrap().begin_write().unwrap();
        transaction.open_table(TABLE).unwrap().insert("one", 1).unwrap();
        transaction.commit().unwrap();
        assert_eq!(stored_value(&handle), 1);
        drop(handle);

        let read_only = DatabaseHandle::from(store::open_read_only_at(&path).unwrap().unwrap());
        assert_eq!(stored_value(&read_only), 1);
        let error = read_only.writable().err().unwrap();
        assert!(error.to_string().contains("read-only"), "{error}");
    }
}
