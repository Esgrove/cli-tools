//! Shared `redb` database connection, typed serialization, per-component migrations, and cross-tool active file locks.
//!
//! All database-backed tools in `cli-tools` share the unified `cli-tools.redb` file managed by [`store`]
//! and coordinate concurrent file operations through the [`locks`] lease store.

#![cfg_attr(test, allow(clippy::panic_in_result_fn))]

pub mod codec;
mod handle;
pub mod locks;
#[cfg(windows)]
mod polling_backend;
pub mod store;

pub use codec::{PostcardValue, StoredValue};
pub use handle::DatabaseHandle;
pub use locks::{
    AcquireOutcome, ActiveLockStore, DEFAULT_LOCK_TTL_SECS, FileLockGuard, LockInfo, LockRefusal, lock_or_skip,
};
