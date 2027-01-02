# filefind-web

Local HTTP/SSE dashboard library embedded in `filefindd` and hosted standalone by `filefind web`.

## Module Layout

- `src/lib.rs` - Public server configuration,
  startup and bounded graceful shutdown handles (`SHUTDOWN_DRAIN_TIMEOUT` and `shutdown_signal`),
  and the re-exported `/api/health` probing and reuse policy of `filefind_common::web_health`.
- `src/errors.rs` - Typed `ApiError` responses (`{ "error", "code" }`) with internal error redaction,
  plus `JsonBody<T>` and `QueryParams<T>` extractors mapping Axum rejections to JSON.
- `src/source.rs` - `WebDataSource` abstraction (`InProcessSource` and `IpcSource`),
  scope-aware index persistence in embedded, IPC, and offline modes, and revision-keyed analytics cache.
- `src/state.rs` - Shared `AppState`, router-wide bound `TrustedAuthority` (`Host` and `Origin`) checks,
  CSPRNG CSRF token validation, `CsrfGuard` and `MutationGuard` `FromRequestParts` extractors,
  the `Sec-Fetch-Site` check that refuses API requests from pages of other sites,
  shutdown watch channel, and UNC path mapping.
  The token and the authority checks protect against websites in a browser,
  and not against programs on the computer, which can read the token from the page.
  The embedded dashboard trashes and moves files with the rights of the daemon,
  which are administrator rights when the tray started it.
  Where that is not acceptable, `[web] enabled` stays off and `filefind web` runs with the rights of its user.
- `src/charts.rs` - Server-rendered inline SVG chart builders backed by `cli-tools-web`.
- `src/actions.rs` - OS file reveal, gated trash, and gated verified moves with `ActiveLockStore`,
  which also refuse a directory while another tool holds a file inside it,
  exact path verification, and durable index synchronization.
- `src/routes.rs` - `#[axum::debug_handler]` HTTP JSON, HTML, and asset routes,
  JSON `404` and `405` fallbacks, `x-request-id` propagation,
  response headers that forbid framing, and scoped `TimeoutLayer` and `TraceLayer` middleware.
- `src/routes/dto.rs` - Request/response DTOs, query-parameter structs, Askama shell template,
  and search filter conversion helpers.
- `src/routes/daemon.rs` - Daemon status, control action handlers,
  and pause-aware SSE status streams with prompt disconnect and shutdown cleanup.
- `templates/index.html` - Askama shell page embedding the theme bootstrap, inline favicon, and CSRF meta token.
- `web/` - TypeScript and CSS frontend workspace built
  as a classic IIFE bundle into `assets/app.css` and `assets/app.js`,
  verified by unit tests and a real headless Chrome CDP smoke test (`web/tests/browser_smoke.ts`).
- `tests/` - Socket-free in-process `TestApp` route tests (`tests/route_tests.rs`, `tests/helpers/mod.rs`)
  and live TCP server integration tests (`tests/server_tests.rs`).
- `benches/analytics.rs` - Criterion benchmark of rollup, analytics, directory listing,
  and filtered search on 100k entries.
