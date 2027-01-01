# cli-tools-dots

Rename files to use dot formatting.

Provides the `dots` binary.
The library exposes the core logic so other projects can reuse and extend it without the rest of `cli-tools`.
See the [`dots` section](../../README.md#dots) of the main README for usage.

`dots` takes none of the file locks that other tools in this repository hold on the files they work on,
so do not run it on files that one of them is moving or converting at the same time.

```shell
cargo run --bin dots -- -h
cargo test -p cli-tools-dots
cargo install --locked --path crates/dots
```
