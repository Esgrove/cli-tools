//! Shared `redb` database connection, typed serialization, per-component migrations, and cross-tool active file locks.
//!
//! All database-backed tools in `cli-tools` share the unified `cli-tools.redb` file managed by [`store`]
//! and coordinate concurrent file operations through the [`locks`] lease store.
//! When the default `legacy-sqlite-import` feature is enabled,
//! [`legacy_sqlite`] supports read-only one-time imports from legacy `.db` files.

#![cfg_attr(test, allow(clippy::panic_in_result_fn))]

pub mod codec;
#[cfg(feature = "legacy-sqlite-import")]
pub mod legacy_sqlite;
pub mod locks;
pub mod store;

pub use codec::{PostcardValue, StoredValue};
pub use locks::{AcquireOutcome, ActiveLockStore, DEFAULT_LOCK_TTL_SECS, FileLockGuard, LockInfo};
