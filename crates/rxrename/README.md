# cli-tools-rxrename

Remove a trailing "_1" from file names.

Provides the `rxrename` binary.
See the [`rxrename` section](../../README.md#rxrename) of the main README for usage.
A name that is only the suffix, such as "_1.txt", is left as it is.

It takes none of the file locks that other tools in this repository hold on the files they work on,
so do not run it on files that one of them is moving or converting at the same time.

The end to end tests in `tests/` run the binary on nested temporary trees.

```shell
cargo run --bin rxrename -- -h
cargo test -p cli-tools-rxrename
cargo install --locked --path crates/rxrename
```
