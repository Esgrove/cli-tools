# filefind-web

Local HTTP and Server-Sent Events (SSE) web dashboard server for `filefind`.

## Features

- **Dual data source**: Shares `filefindd`'s live `Arc<RwLock<MemoryIndex>>` in-process when embedded,
  queries a running daemon over 4-byte-framed postcard IPC when launched standalone via `filefind web`,
  and falls back to reading `filefind.redb` directly when the daemon is stopped.
- **Interactive views**: Overview KPIs and volumes, live filtered search with dot-pattern expansion,
  recursive directory size explorer with breadcrumbs, and filetype/size/age distribution charts.
- **Shared theme**: Uses `cli-tools-web` and `@cli-tools/web-theme` for consistent light/dark HSL tokens and SVG charts.
- **Safe local actions**: Loopback-bound by default with router-wide `TrustedAuthority` checks,
  `CsrfGuard` and `MutationGuard` extractors enforcing per-process `X-Filefind-Token` CSRF tokens,
  same-origin checks, `ActiveLockStore` coordination, and `--read-only` mutation gating.
- **Structured HTTP behavior**: Typed `ApiError` JSON responses for extractor rejections and `404`/`405` fallbacks,
  `x-request-id` correlation headers, scoped request timeouts that leave SSE and file mutations unblocked,
  and SSE-aware bounded graceful shutdown (`SIGINT` and Unix `SIGTERM`).

## Security

The dashboard is meant for a computer with one user.

- The token and the `Host` and `Origin` checks protect against websites in a browser,
  and not against programs that run on the computer.
  Any of them can read the token from the page and use it.
- The dashboard inside the daemon trashes and moves files with the rights of the daemon,
  which are administrator rights when the tray started it.
- On a computer with several users or with programs that are not trusted,
  leave `[web] enabled` off and use `filefind web`, which runs with the rights of the user who starts it.
