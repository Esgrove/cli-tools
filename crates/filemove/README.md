# cli-tools-filemove

Copy and move files in parallel with verification, a job queue, and error recovery.

The `filemove` binary is the command line tool, described in the [main README](../../README.md#filemove).
The library is the transfer engine.
A `TransferJob` names the sources, the target directory, and the `TransferOptions`.
The library reads no command line arguments and prints nothing.

```toml
[dependencies]
cli-tools-filemove = { git = "https://github.com/Esgrove/cli-tools", default-features = false }
```

```shell
cargo test -p cli-tools-filemove
```
