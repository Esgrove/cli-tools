# filefind-web

Local HTTP/SSE dashboard library embedded in `filefindd` and hosted standalone by `filefind web`.

## Module Layout

- `src/lib.rs` - Public server configuration, startup/shutdown handles, browser opener, and health probe.
- `src/source.rs` - `WebDataSource` abstraction (`InProcessSource` and `IpcSource`)
  and generation-keyed analytics cache.
- `src/state.rs` - Shared `AppState`, per-process CSRF token validation, Origin/Host checks, and UNC path mapping.
- `src/charts.rs` - Server-rendered inline SVG chart builders backed by `cli-tools-web`.
- `src/actions.rs` - OS file reveal, gated trash, and gated verified moves with `ActiveLockStore` and index sync.
- `src/routes.rs` - Axum HTTP JSON, HTML, asset, and SSE routes.
- `templates/index.html` - Askama shell page embedding the theme bootstrap and CSRF meta token.
- `web/` - TypeScript and CSS frontend workspace built into `assets/app.css` and `assets/app.js`.
- `benches/analytics.rs` - Criterion benchmark of rollup, analytics, directory listing,
  and filtered search on 100k entries.
