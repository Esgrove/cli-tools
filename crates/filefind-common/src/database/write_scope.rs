//! Write scopes that nest, so a batch of index updates can share one transaction.
//!
//! [`WriteScope`] begins a transaction when the connection has none open,
//! and a savepoint inside the open transaction otherwise.
//! The database methods write through it, so the same method commits on its own when called alone,
//! and only releases its savepoint when a caller has wrapped many calls in one batch.
//! Dropping a scope without committing rolls back only that scope.

use std::ops::Deref;

use rusqlite::Connection;

/// Savepoint name of a nested scope. Nested savepoints may share a name, and each release ends the innermost one.
const SAVEPOINT_NAME: &str = "filefind_write";

/// An open transaction or savepoint on a borrowed connection.
pub struct WriteScope<'connection> {
    /// The connection the scope writes through.
    connection: &'connection Connection,
    /// Whether the scope is a savepoint inside a transaction that was already open.
    nested: bool,
    /// Whether the scope was committed, so dropping it must not roll back.
    finished: bool,
}

impl<'connection> WriteScope<'connection> {
    /// Begin a deferred transaction, or a savepoint when a transaction is already open.
    ///
    /// # Errors
    /// Returns an error if the transaction or savepoint cannot begin.
    pub(crate) fn begin(connection: &'connection Connection) -> rusqlite::Result<Self> {
        Self::begin_with(connection, "BEGIN DEFERRED")
    }

    /// Begin an immediate transaction that takes the write lock up front, or a savepoint inside an open one.
    ///
    /// # Errors
    /// Returns an error if the transaction or savepoint cannot begin.
    pub(crate) fn begin_immediate(connection: &'connection Connection) -> rusqlite::Result<Self> {
        Self::begin_with(connection, "BEGIN IMMEDIATE")
    }

    /// Begin a scope, using `begin_statement` for a top level transaction.
    fn begin_with(connection: &'connection Connection, begin_statement: &str) -> rusqlite::Result<Self> {
        let nested = !connection.is_autocommit();
        if nested {
            connection.execute_batch(&format!("SAVEPOINT {SAVEPOINT_NAME}"))?;
        } else {
            connection.execute_batch(begin_statement)?;
        }
        Ok(Self {
            connection,
            nested,
            finished: false,
        })
    }

    /// Commit the transaction, or release the savepoint into the enclosing transaction.
    ///
    /// # Errors
    /// Returns an error if the commit or release fails, in which case the scope is rolled back.
    pub(crate) fn commit(mut self) -> rusqlite::Result<()> {
        let statement = if self.nested {
            format!("RELEASE {SAVEPOINT_NAME}")
        } else {
            "COMMIT".to_string()
        };
        self.connection.execute_batch(&statement)?;
        self.finished = true;
        Ok(())
    }
}

impl Deref for WriteScope<'_> {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        self.connection
    }
}

impl Drop for WriteScope<'_> {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        let statement = if self.nested {
            format!("ROLLBACK TO {SAVEPOINT_NAME}; RELEASE {SAVEPOINT_NAME}")
        } else {
            "ROLLBACK".to_string()
        };
        // A failed rollback leaves nothing to recover here, and the connection reports it on its next use.
        let _ = self.connection.execute_batch(&statement);
    }
}

#[cfg(test)]
mod test_write_scope {
    use super::*;

    fn connection_with_table() -> Connection {
        let connection = Connection::open_in_memory().unwrap();
        connection.execute_batch("CREATE TABLE items (name TEXT)").unwrap();
        connection
    }

    fn names(connection: &Connection) -> Vec<String> {
        let mut statement = connection.prepare("SELECT name FROM items ORDER BY name").unwrap();
        statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    fn insert(connection: &Connection, name: &str) {
        connection
            .execute("INSERT INTO items (name) VALUES (?1)", [name])
            .unwrap();
    }

    #[test]
    fn a_top_level_scope_commits_and_rolls_back_like_a_transaction() {
        let connection = connection_with_table();

        let scope = WriteScope::begin(&connection).unwrap();
        insert(&scope, "kept");
        scope.commit().unwrap();

        let scope = WriteScope::begin(&connection).unwrap();
        insert(&scope, "dropped");
        drop(scope);

        assert_eq!(names(&connection), vec!["kept"]);
        assert!(connection.is_autocommit());
    }

    #[test]
    fn a_dropped_nested_scope_only_rolls_back_its_own_writes() {
        let connection = connection_with_table();

        let batch = WriteScope::begin_immediate(&connection).unwrap();
        let first = WriteScope::begin(&connection).unwrap();
        insert(&first, "first");
        first.commit().unwrap();
        let failed = WriteScope::begin(&connection).unwrap();
        insert(&failed, "failed");
        drop(failed);
        let last = WriteScope::begin(&connection).unwrap();
        insert(&last, "last");
        last.commit().unwrap();
        assert!(!connection.is_autocommit(), "the batch stays open after nested commits");
        batch.commit().unwrap();

        assert_eq!(names(&connection), vec!["first", "last"]);
    }

    #[test]
    fn dropping_the_batch_rolls_back_committed_nested_scopes() {
        let connection = connection_with_table();

        let batch = WriteScope::begin_immediate(&connection).unwrap();
        let nested = WriteScope::begin(&connection).unwrap();
        insert(&nested, "inside");
        nested.commit().unwrap();
        drop(batch);

        assert_eq!(names(&connection), Vec::<String>::new());
    }
}
