# cli-tools-flipdate

Flip dates in file and directory names.

Provides the `flipdate` binary.
See the [`flipdate` section](../../README.md#flipdate) of the main README for usage.
With `--force`, an existing file is replaced,
but two files that map to the same new name in one run are never allowed to overwrite each other.

It takes none of the file locks that other tools in this repository hold on the files they work on,
so do not run it on files that one of them is moving or converting at the same time.

The end to end tests in `tests/` run the binary on nested temporary trees.

```shell
cargo run --bin flipdate -- -h
cargo test -p cli-tools-flipdate
cargo install --locked --path crates/flipdate
```
