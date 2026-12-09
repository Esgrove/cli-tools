# cli-tools-db

Shared `redb` database layer for `cli-tools`.

Manages the unified `cli-tools.redb` database
(`ConcurrencyMode::MultiWriter`, typed `PostcardValue` tables,
per-component schema versions, format-aware legacy `SQLite` vs `redb` path resolution,
component-authoritative one-time read-only legacy import behind the default `legacy-sqlite-import` feature,
and quiescent legacy-worker cutover guards)
and the cross-tool `active_locks` lease store with post-writer-lock lease timing,
background heartbeats, and same-host PID liveness checks.
