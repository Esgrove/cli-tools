# cli-tools-dupefind

Find duplicate files.

Provides the `dupefind` binary.
The library exposes the core logic so other projects can reuse and extend it without the rest of `cli-tools`.
With `-I/--index` it reads the candidate files from the filefind index instead of walking the directories,
which is much faster on network shares and large libraries.
Directories the index does not cover are walked as usual,
and files deleted since they were indexed are left out of the groups.
Without paths it searches every indexed volume.
See the [`dupefind` section](../../README.md#dupefind) of the main README for usage.

```shell
cargo run --bin dupefind -- -h
cargo test -p cli-tools-dupefind
cargo install --locked --path crates/dupefind
```
