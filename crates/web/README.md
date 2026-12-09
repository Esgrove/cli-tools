# cli-tools-web

Shared web theme assets and inline SVG chart primitives used by `cli-tools` HTML reports and local web UIs,
such as `visaparse` and `filefind-web`.

## Contents

- `src/lib.rs` exports the embedded `THEME_CSS` stylesheet and `theme_bootstrap_script()` for early dark-mode detection.
- `src/charts.rs` provides theme-token-styled SVG primitives
  (palette colors, XML escaping, Y-axis grids, vertical bars, horizontal bars, and donut charts).
- `theme/` is the `@cli-tools/web-theme` Bun package containing light and dark HSL color tokens,
  shared component CSS, and browser interaction helpers.

## Frontend Commands

Run from the repository root:

```shell
bun run --cwd crates/web build
bun run --cwd crates/web verify
```
