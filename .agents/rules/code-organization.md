---
description: Code organization, module boundaries, and file structure for the cli-tools workspace
trigger: glob
globs: crates/**, fuzz/**, scripts/**, *.sh, *.py
paths:
  - "crates/**"
  - "fuzz/**"
  - "scripts/**"
  - "*.sh"
  - "*.py"
alwaysApply: false
---

# Code organization

These rules apply to first-party Rust sources, shell scripts, and Python scripts in the workspace.

## Workspace and crate boundaries

- Each tool is its own crate under `crates/` with a package name prefixed by `cli-tools-`.
  The `filefind-*` crates keep their own names.
- Shared helpers live in `cli-tools-common`, `cli-tools-db`, `cli-tools-media`, and `cli-tools-version`.
  A helper that is not specific to one tool belongs in a shared library crate,
  such as `crates/common/src/utils.rs` or `crates/common/src/diff.rs`, never inside a binary.
- Tools with reusable logic expose it as a library from the same crate.
  A crate with both a library and a binary keeps the library in `src/lib.rs` and the binary in `src/bin/<name>/main.rs`.
  A binary only crate keeps its binary in `src/main.rs`.
- When extracting algorithmic code for benchmarking, move the pure functions and types to the library part of the crate
  and import them from the benchmark. Do not duplicate code in benchmark files.
- The root `Cargo.toml` is a virtual workspace holding shared package metadata, dependency versions, lints, and profiles.
  Every crate uses `workspace = true` for these.
  The `fuzz/` crate is a separate nightly workspace with its own `Cargo.lock`.
- A new tool is a new crate that only depends on the workspace crates and dependencies it actually uses,
  so a project that pulls in one tool does not build the others.
- Give each crate a short `README.md`.

## Rust declaration order and modules

Keep `use` imports at the top of each file or module, never inside functions.
Place platform- or config-gated imports at file scope behind the same `#[cfg]` gate as the code that uses them.
Order items within a Rust file or module as follows:

1. Module-level constants and statics.
2. Structs (public before private).
3. Enums (public before private).
4. Trait implementations and inherent `impl` blocks, in the order their types are defined.
5. Public functions.
6. Private functions.
7. The `#[cfg(test)]` module.

Within an inherent `impl` block, put associated constants and types first, then constructors and factories:
`new`, `new_*`, `default`, `from_*`, associated functions whose return type holds `Self`,
such as `Self`, `Result<Self>`, `Option<Self>`, `Arc<Self>`, or `(Self, Receiver)`,
and builder-style `with_*` methods that return `Self`, also inside a `Result`.
Order the remaining methods by visibility first, then by receiver:

1. Public instance methods.
2. Public associated functions (no `self` receiver).
3. Private instance methods.
4. Private associated functions.

The order details that the lists leave open:

- Any `pub` visibility, including `pub(crate)` and `pub(super)`, counts as public.
- `use`, `mod`, and `extern crate` items stay at the top, before the constants.
- Traits, unions, and type aliases sort with the structs.
- Impl blocks for types defined elsewhere follow the impl blocks of the file's own types.
- Item-level macro calls that close a file, `criterion_group!`, `criterion_main!`, and `proptest!`,
  go after the private functions.
- Macro calls that define statics, `thread_local!` and `lazy_static!`, sort with the statics.
  Macro calls that define a struct, `bitflags!` and the objc2 class macros, sort with the structs.
- Every other macro call, such as `compile_error!` or `include!`, keeps its place,
  and the items before and after it are ordered separately.
- A `macro_rules!` definition stays directly after the item it follows.
- Items behind different `#[cfg]` gates keep their relative order within the same position.
- Trait implementation members are not reordered.
- Everything from the first `#[cfg(test)]` module onward is left as written.

`rsorder` reports items that break this order, and `rsorder -f` moves them into place.
Declaration sorting is subordinate to correctness and lifetime or initialization dependencies.

- Keep visibility as narrow as possible.
  A helper that only crosses into a sibling module of the same parent is `pub(super)`, not `pub`.
- Prefer small structs with descriptive named fields over tuples in struct fields, return types,
  parameters, and collections, unless the tuple is genuinely trivial or immediately obvious
  (such as a `(start, end)` range or a standard `(key, value)` pair).
- Use named constants instead of repeated or unexplained magic literals.
- Avoid shadowing variables in a way that hides meaning. Rename instead of suppressing the warning.

## File size and cohesion

- Keep substantial reusable types in cohesive files within their owning domain.
  Small related helper types and enums may remain together without mechanically demanding one type per file.
- Around 1000 lines of non-test code is a signal to inspect whether a file mixes separate concerns,
  not a hard limit or permission for arbitrary splits or tiny single-helper files.
  Going over 1000 lines is fine when most of the file is test code.
- When splitting, split along the concerns the file has grown into, one file per concern,
  and give each new file its own `//!` documentation naming that concern.
- Avoid very small files. Fold tiny helpers into the closest topic file in the same domain.

## Tests

- Keep unit tests next to the code they exercise,
  property tests in `tests/<crate>_property_tests.rs` or a root-level `test_*_properties` module,
  and fuzz targets in `fuzz/fuzz_targets/`.
- Never nest modules inside test modules.
  Every test module is a separate root-level `#[cfg(test)]` module, and none is wrapped in a parent `mod tests`.
- When several files share test helpers, put them in a `#[cfg(test)]` gated module declared from `mod.rs`.
  See `crates/slb/src/test_helpers.rs`.

## Code style

- Rust 2024 edition, with clippy pedantic and nursery lints and the workspace restriction lints
  (`unwrap_used`, `panic`, `indexing_slicing`, `string_slice`, and others in the root `Cargo.toml`) enabled.
  `clippy.toml` relaxes the unwrap, panic, and indexing restrictions in tests.
- No plain `unwrap` in non-test code. Use proper error handling, or `.expect()` in constants.
  Tests may use `unwrap()`, and use `.expect()` only when its message adds real diagnostic value.
- Use `anyhow` with `Result<T>` return types for error handling.
- Give every `#[allow]` or `#[expect]` a `reason = "..."` and prefer `#[expect]` for intentional exceptions.
- Use `clap` derive macros. Every CLI argument has both a short and a long option.
- Use descriptive names, no single character variables, and full names over abbreviations.
- Performance targets are Apple Silicon NEON (M1 and newer) and x86-64 with AVX2 as the minimum.
  Memory use is not an optimization goal, so trade memory for speed freely. See "Performance targets" in `AGENTS.md`.

## Shell and Python scripts

- Keep scripts in separate files rather than embedding them in configuration files or in other scripts,
  so they can be syntax-highlighted, formatted, linted, and type-checked.
- Never embed inline Python (`python - << 'EOF'` or `python -c ...`) inside shell scripts.
  Put Python helpers in standalone `.py` files (for example under `scripts/`),
  declare PEP 723 `# /// script` metadata when standalone,
  and verify them with `uv run --frozen ruff format`, `uv run --frozen ruff check`, and `uv run --frozen ty check`.
- Source `common.sh` for shared helpers and `REPO_ROOT`.
  Use `BASH_PLATFORM` (`mac`, `windows`, or `linux`) from `common.sh` for platform checks
  unless there is a clear reason for something else.
- Give every option defined by a shell script both a short and a long form, and list both in its help text.
- Always pass `--locked` to `cargo install`, including in setup instructions and error messages.
- Start every script with a short comment explaining what it does,
  and put a brief doc comment above every function.
