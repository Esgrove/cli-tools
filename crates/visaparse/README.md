# cli-tools-visaparse

Parse Finvoice XML credit card statements, store them incrementally in `cli-tools.redb`,
compute multi-year spending analytics, render Unicode terminal charts,
and generate CSV, Excel, and self-contained offline HTML reports.

Provides the `visaparse` binary and the `cli_tools_visaparse` library.
Statement payloads are keyed by BLAKE3 content hash with independent canonical source-path tracking,
`--print` runs without creating or mutating `cli-tools.redb`,
and filtered reports count every unique contributing statement while reconciling full statement totals.
To refresh previously cached statements from the original Finvoice XML files after parser updates,
run `visaparse import --reparse <XML_PATHS>`.
Library users can disable CLI dependencies with `default-features = false`.
See the [`visaparse` section](../../README.md#visaparse) of the main README for usage.

When upgrading from v14 `SQLite`, stop running v14 workers, run `visaparse migrate`,
and verify imported statements with `visaparse status`.

```shell
cargo run --bin visaparse -- -h
cargo test -p cli-tools-visaparse
cargo install --locked --path crates/visaparse
bun run --cwd crates/visaparse/web verify
bun run --cwd crates/visaparse/web build
```
