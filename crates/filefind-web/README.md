# filefind-web

Local HTTP and Server-Sent Events (SSE) web dashboard server for `filefind`.

## Features

- **Dual data source**: Shares `filefindd`'s live `Arc<RwLock<MemoryIndex>>` in-process when embedded,
  queries a running daemon over 4-byte-framed postcard IPC when launched standalone via `filefind web`,
  and falls back to reading `filefind.redb` directly when the daemon is stopped.
- **Interactive views**: Overview KPIs and volumes, live filtered search with dot-pattern expansion,
  recursive directory size explorer with breadcrumbs, and filetype/size/age distribution charts.
- **Shared theme**: Uses `cli-tools-web` and `@cli-tools/web-theme` for consistent light/dark HSL tokens and SVG charts.
- **Safe local actions**: Loopback-bound by default with per-process `X-Filefind-Token` CSRF protection,
  same-origin checks, `ActiveLockStore` coordination, and `--read-only` mutation gating.
