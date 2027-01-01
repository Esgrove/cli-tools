# cli-tools-common

Shared helpers for the cli-tools binaries: path handling, formatting, printing, config, and shell completion.

Library crate shared by the `cli-tools` binaries.

The `completion` feature adds `generate_shell_completion` and pulls in clap,
so a library that reads no command line arguments can leave it out.
The `diff` feature adds the coloured diff helpers.

The `test-support` feature adds `test_support` with `TempTree` for directory trees,
`isolated_command` for running a tool apart from the user's config and databases,
and `fake_tool` for external programs.
It builds nested files, directories, symlinks, and non-UTF-8 names in a temporary directory with a visible name,
and snapshots the tree as sorted relative paths so a test can compare the whole result at once.
Enable it from a dev-dependency:

```toml
[dev-dependencies]
cli-tools-common = { workspace = true, features = ["test-support"] }
```

Property tests in `tests/common_property_tests.rs` and the `simd` module check the helpers against plain reference code,
including the scalar fallback of every SIMD kernel.

```shell
cargo test -p cli-tools-common
```
