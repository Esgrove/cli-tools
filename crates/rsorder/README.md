# cli-tools-rsorder

Check and fix the order of items in Rust source files against the rule in
[`.agents/rules/code-organization.md`](../../.agents/rules/code-organization.md).

Provides the `rsorder` binary.
See the [`rsorder` section](../../README.md#rsorder) of the main README for usage.

The library parses each file with `syn` and reports every item that comes after an item it should precede,
at file scope, in inline modules, and in inherent impl blocks.
Everything from the first `#[cfg(test)]` module onward is left out of the check.
`fix_source` and `fix_file` move the items into place,
keeping the comments and attributes above each item with it.
A fix is only applied when the result parses, holds the same items and lines, and passes the check.
The binary's own dependencies are behind the default `cli` feature,
so depend on the crate with `default-features = false` to build only the library.

```shell
cargo run --bin rsorder -- -h
cargo test -p cli-tools-rsorder
cargo install --locked --path crates/rsorder
```
