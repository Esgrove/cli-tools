# filefind-web

Local HTTP/SSE dashboard library embedded in `filefindd` and hosted standalone by `filefind web`.

## Module Layout

- `src/lib.rs` - Public server configuration, startup/shutdown handles, browser opener,
  and structured `/api/health` probing and reuse policy enforcement.
- `src/source.rs` - `WebDataSource` abstraction (`InProcessSource` and `IpcSource`),
  scope-aware index persistence in embedded/IPC/offline modes, and revision-keyed analytics cache.
- `src/state.rs` - Shared `AppState`, router-wide bound `TrustedAuthority` (`Host`/`Origin`) checks,
  CSPRNG CSRF token validation, and UNC path mapping.
- `src/charts.rs` - Server-rendered inline SVG chart builders backed by `cli-tools-web`.
- `src/actions.rs` - OS file reveal, gated trash, and gated verified moves with `ActiveLockStore`,
  exact path verification, and durable index synchronization.
- `src/routes.rs` - Axum HTTP JSON, HTML, asset, and SSE routes with pause-aware status signatures
  and prompt disconnect/shutdown cleanup.
- `templates/index.html` - Askama shell page embedding the theme bootstrap, inline favicon, and CSRF meta token.
- `web/` - TypeScript and CSS frontend workspace built
  as a classic IIFE bundle into `assets/app.css` and `assets/app.js`,
  verified by unit tests and a real headless Chrome CDP smoke test (`web/tests/browser_smoke.ts`).
- `benches/analytics.rs` - Criterion benchmark of rollup, analytics, directory listing,
  and filtered search on 100k entries.
