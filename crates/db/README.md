# cli-tools-db

Shared `redb` database layer for `cli-tools`.

Manages the unified `cli-tools.redb` database
(`ConcurrencyMode::MultiWriter`, typed `PostcardValue` tables,
and per-component schema versions)
and the cross-tool `active_locks` lease store with post-writer-lock lease timing,
background heartbeats, and same-host PID liveness checks.
