# cli-tools-dupefind

Find duplicate files.

Provides the `dupefind` binary.
The library exposes the core logic so other projects can reuse and extend it without the rest of `cli-tools`.
With `-I/--index` it reads the candidate files from the filefind index instead of walking the directories,
which is much faster on network shares and large libraries.
Directories the index does not cover are walked as usual,
such as the ones the `exclude` option of the filefind daemon names by their full path,
and files deleted since they were indexed are left out of the groups.
Files that the daemon leaves out by name or pattern, such as with `exclude_patterns`, are not found in this mode.
Without paths it searches every indexed volume, and only the files in the index.

Without `-p/--print` or `-m/--move`, an interactive view walks through the groups one at a time.
It lists every group with its decision and reclaimable size beside a table of the current group's files,
highlights the best value of each column, marks the suggested file to keep with "★",
and marks files with identical contents with "≡" when hashing.
"o" opens the selected file, "e" shows it in the file manager, and "?" lists every key.
It uses the web dashboard colors as true color in terminals that support it,
and `tui_theme` in the `[dupefind]` config section selects "dark", "light", or "ansi".
See the [`dupefind` section](../../README.md#dupefind) of the main README for usage.

```shell
cargo run --bin dupefind -- -h
cargo test -p cli-tools-dupefind
cargo install --locked --path crates/dupefind
```
