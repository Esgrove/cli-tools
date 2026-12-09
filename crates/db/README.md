# cli-tools-db

Shared `redb` database layer for `cli-tools`.

Manages the unified `cli-tools.redb` database
(`ConcurrencyMode::MultiWriter`, typed `PostcardValue` tables, per-component schema versions,
and optional one-time read-only legacy `SQLite` database import behind the default `legacy-sqlite-import` feature)
and the cross-tool `active_locks` lease store with background heartbeats and same-host PID liveness checks.
