---
name: optimize-performance
description: Profile, analyze, and apply benchmark-backed performance and code-quality optimizations across the workspace or a selected crate.
argument-hint: "[all|<crate>] [changes|path] [check-only] [focus]"
---

# Optimize performance and code quality

Perform a structured, measurement-driven performance optimization pass while preserving correctness, safety,
and repository code quality.
Arguments: $ARGUMENTS
Treat arguments or instructions appended to this command as scope, mode, and optimization focus.
If the arguments line still shows a literal `$ARGUMENTS` placeholder, use the text the user wrote after the command.
Default to the whole workspace, profiling hot paths, applying verified improvements, and keeping their benchmarks.
`check-only` profiles, audits, and reports prioritized opportunities with benchmark proposals without editing files.

## Select scope and target

Default to inspecting the current first-party code across the whole workspace, not just the latest diff.
Do not infer a narrower scope from an open file, current directory, or recent conversation about one area.
Accept these scope selectors, case-insensitively:

- `all`, or no selector: every crate under `crates/`.
- A crate directory name under `crates/`:
  that crate, plus the shared crates (`common`, `db`, `media`, `version`, `web`, `filefind-common`)
  where its hot paths spend time.

An explicit file or directory further narrows the scope.
`changes` selects staged, unstaged, and non-ignored untracked changes relative to `HEAD`,
plus the hot callers and benchmarks they affect.
A clean `changes` selection is a no-op, not permission to sweep the whole workspace.
An optional focus narrows attention to one area,
such as `algorithms`, `allocations`, `cow`, `simd`, `io`, or a named command or pipeline.
Exclude `target/`, checked-in binaries, `fuzz/corpus`, `fuzz/artifacts`, and `crates/slb/tests/fixtures`.

## Preparation and performance targets

1. Read root `AGENTS.md`, `docs/simd.md`, the selected crates' `README.md` and nested `AGENTS.md` files,
   `.agents/rules/code-organization.md`, and `.agents/rules/comments.md`.
2. Record `git status --short`, host OS, CPU and architecture, and available measurement tools
   (`cargo`, `hyperfine`, `samply`, `xctrace`, `cargo asm`, `slb`).
3. State the interpreted scope, mode (`optimize` or `check-only`), focus, and host platform before starting.
4. Preserve unrelated work in the working tree.
   Do not stage, commit, clean build directories, silently install global tools, or run destructive Git commands.

Apply the workspace performance targets from `AGENTS.md`:

- Hardware targets are Apple Silicon (M1 and newer, NEON) and x86-64 Windows with AVX2 as the minimum.
  Local builds use `-C target-cpu=native` from `.cargo/config.toml`,
  so scalar Rust code is already auto-vectorized by LLVM for the build machine.
- Memory use is not an optimization goal.
  Assume 32 GB or more of system memory.
  Using hundreds of megabytes, or 1 to 2 GB, for precomputed tables, indexes, arenas, or caches is encouraged
  when it produces a clear speedup.
- Back every kept optimization with a benchmark that demonstrates the gain, and keep the benchmark.

## Measure and profile first

Profile and capture baselines before changing code.
Do not optimize cold paths or speculate about bottlenecks when measurement is practical.

### CPU and assembly profiling

- Prefer `./profile.sh` to build with `--profile profiling` and capture a compact plain-text hotspot summary
  (top self time, top inclusive time, hot call paths, and optional `--folded` stack counts)
  while saving the raw profile under `target/profile/` for visual inspection:

  ```shell
  ./profile.sh -i 5 -f <bin> -- [args]
  ```

- `./profile.sh` prefers `samply` on macOS, weighting by on-CPU `threadCPUDelta` by default
  or by wall-clock samples with `--wall-clock` to expose lock contention and waits,
  and falls back to `xctrace` (`--tool xctrace`).
  On Windows, use Criterion, `hyperfine`, and `cargo asm` for measurement and report CPU profiling as unavailable
  unless a Windows ETW profiler is installed.
- When invoking `samply` directly, always pass `--save-only --unstable-presymbolicate`
  so it exits without starting a local server or opening a browser:

  ```shell
  samply record --save-only --unstable-presymbolicate --reuse-threads -r 4000 -o target/profile/<name>.json -- \
    target/profiling/<name> [args]
  ```

  On macOS, `samply` requires a one-time `samply setup -y` to codesign its binary.
- On macOS, `xctrace` can also profile heap allocations directly, and `xctrace export` outputs XML for text analysis:

  ```shell
  xctrace record --template 'Allocations' --output target/profile/<name>-alloc.trace --launch -- \
    target/profiling/<name> [args]
  ```
- Use `cargo asm` (`cargo-show-asm`) to inspect emitted NEON or AVX2 assembly for a hot function
  and verify whether LLVM auto-vectorized a scalar loop or folded `fearless_simd` dispatch:

  ```shell
  cargo asm -p <package> --lib <symbol_filter>
  ```

- Report unavailable profiling tools on the current host honestly instead of guessing.

### Criterion microbenchmarks and pipeline benchmarks

- Discover existing benchmarks in `crates/*/benches/*.rs` and the benchmark inventory in `AGENTS.md`.
- Save a baseline right before editing in the same session:
  `cargo bench --bench <suite> -- --save-baseline before`
- Compare after each change in the same session with `cargo bench --bench <suite> -- --baseline before`.
- For filtered workspace runs, pass `--bench` so library test harnesses do not reject Criterion arguments:
  `cargo bench --workspace --bench '*' -- "<filter>"`
- Always include at least one untouched control benchmark in the same session to detect machine or thermal drift.
  Sessions across different days or thermal states can drift by 5 to 12 percent even with identical code.
- Use `--quick` only for rapid iteration, never as final evidence.
- Never edit source files while a benchmark command is still running,
  because the next `cargo bench` invocation recompiles mid-run.
- When an important hot path has no Criterion coverage, move pure logic to the crate's library
  so the benchmark imports it directly without duplicating code.
  Add a Criterion benchmark covering typical small inputs and scaled realistic workloads,
  using `std::hint::black_box` and `Throughput` where meaningful, and save its baseline before optimizing.

### Hyperfine end-to-end CLI benchmarks

Use `hyperfine` when optimizing full CLI pipelines to capture startup, argument and config loading,
real filesystem traversal, and database I/O that microbenchmarks miss.

- Build the baseline release binary (`cargo build --release --bin <name>`)
  and copy it aside (for example to `target/bench-before/<name>`) before rebuilding the optimized binary.
- Run the baseline and optimized binaries back to back in one `hyperfine` invocation to eliminate session drift:

  ```shell
  hyperfine --warmup 3 --min-runs 10 --export-markdown target/hyperfine-<name>.md \
    'target/bench-before/<name> ...' \
    'target/release/<name> ...'
  ```
- Pass `--prepare` to reset temporary fixture state between mutating runs, and increase `--min-runs` for fast commands.
- Always isolate benchmark runs from user data and user configuration:
  set `CLI_TOOLS_CONFIG=""` (or a temporary config file),
  set `FILEFIND_DB` and `FILEFIND_CONFIG` into temporary directories,
  and operate only on disposable temporary fixture trees.
- If `hyperfine` is not installed, report it as unavailable and rely on Criterion.

## Optimization checklist

Inspect candidates in roughly this priority order, because higher-level wins usually dwarf micro-optimizations.

### Algorithmic improvements

- Replace quadratic scans, nested loops, and repeated linear searches with faster algorithms or data structures,
  such as sorted prefix indexes (see `crates/dirmove/src/prefix_index.rs`), hash maps or sets, or binary search.
- Merge multiple passes over the same data into single-pass aggregations
  (see `crates/filefind-common/src/memory_index.rs`).
- Add cheap fast-path shortcuts and early exits before expensive work,
  such as skipping regexes or UTF-8 decoding when a cheap scan proves no match or transformation is needed.
- Batch `redb` read and write transactions and cross-tool `active_locks` leases in `cli-tools-db`
  instead of committing or locking per file.
- Parallelize independent CPU-bound work with `rayon` and bound I/O-heavy concurrency appropriately,
  avoiding per-item mutex contention and false sharing by preferring `fold` and `reduce` or thread-local buffers.

### Duplicate work and precalculation

- Hoist invariant work out of loops: regex and glob compilation, `ByteSet` creation,
  lowercasing, case folding, path normalization, canonicalization, and rule or config lookups.
- Precompute and store normalized keys, lowercased parts, lookup tables, byte bitmaps, or derived metadata once
  instead of recomputing them during matching, sorting, or grouping.
- Eliminate redundant parsing, scanning, hashing, or repeated `stat` and `metadata` syscalls
  when directory walk entries or an earlier pass already supply the metadata.
- Store static regexes and `ByteSet` tables in `const` or `LazyLock` items.

### Allocation reduction

- Remove unnecessary `.clone()`, `.to_string()`, `.to_owned()`, and `PathBuf` copies on hot paths.
- Avoid intermediate `.collect::<Vec<_>>()` allocations where streaming iterators or direct loops work cleanly.
- Pre-size `Vec`, `String`, `HashMap`, and `HashSet` with `with_capacity` when counts or bounds are known.
- Reuse scratch `String`, `Vec`, and `ByteBitmap` buffers across loop iterations via `.clear()`.
- Replace repeated `format!` calls with `std::fmt::Write` into a reusable buffer or direct string slicing.
- Prefer flat arenas, compact integer indices, or small stack arrays over per-element heap allocations.

### Copy-on-Write (`Cow`) evaluation

- Evaluate `std::borrow::Cow<'_, str>`, `Cow<'_, Path>`, and `Cow<'_, [u8]>` for functions that normalize,
  escape, strip, or transform text and paths but frequently return the input unchanged.
- Return `Cow::Borrowed` on the unmodified fast path and allocate `Cow::Owned` only when a change occurs.
- Keep `Cow` only when the unmodified path is common and callers can borrow the result without immediately cloning it.
- Reject `Cow` when most calls allocate anyway, when callers require owned values immediately,
  or when added lifetime signatures hurt readability without a measurable gain.

### SIMD evaluation with `fearless_simd`

- Read `crates/common/src/simd.rs` and `docs/simd.md` before proposing any SIMD work.
- Keep all `fearless_simd` kernels centralized in `crates/common/src/simd.rs` behind safe public functions
  so `unsafe_code = "deny"` holds across the workspace.
- Reuse existing primitives first (`ByteSet`, `ByteBitmap`, `find_byte_in`, `contains_byte_in`,
  `has_adjacent_bytes_in`, `byte_positions`, `count_chars`, `count_chars_excluding`) before adding a new kernel.
- Favor precomputed `const ByteSet` nibble tables and single-pass `ByteBitmap` classification,
  rather than rebuilding byte sets or restarting scans on every short token.
- Account for known poor fits documented in `docs/simd.md`:
  inputs shorter than 16 bytes lose to scalar loops due to vector load and setup cost,
  `std` ASCII checks and `regex` prefilters and `blake3` already use SIMD,
  and collecting positions into a `Vec` can outweigh the scan speedup on short file names.
- **Keep threshold**: keep a SIMD optimization only when it delivers a **consistent improvement greater than 5 percent**,
  measured back to back in the same session on realistic pipeline or end-to-end benchmarks,
  and confirmed against untouched control benchmarks.
  Discard any SIMD change that gains 5 percent or less, only wins on synthetic oversized inputs,
  or regresses typical short inputs.
- For every new or modified SIMD kernel, add correctness tests comparing it against a scalar reference
  across every length up to at least 200 bytes (crossing 16, 32, and 64 byte block boundaries),
  mixed ASCII and multibyte UTF-8 inputs, and edge alignments,
  and add kernel microbenchmarks to `crates/common/benches/simd.rs`.
- Run `./simd-bench.sh` (full mode for final proof) when modifying SIMD kernels or their callers,
  and inspect generated instructions with `cargo asm -p cli-tools-common --lib <kernel>` when verifying vectorization.

### Data layout, I/O, and code quality

- Check cache locality on hot collections: flat storage, compact field ordering,
  and avoiding unnecessary `Box` indirection or bloated enum variants.
- Buffer file reads and writes (`BufReader`, `BufWriter`) and avoid redundant directory walks or per-entry syncs.
- Preserve code quality and maintainability alongside speed:
  follow `.agents/rules/code-organization.md` and `.agents/rules/comments.md`,
  keep `unsafe_code = "deny"`, avoid plain `unwrap`, satisfy clippy pedantic and nursery lints,
  use descriptive full names and small named structs over non-trivial tuples,
  keep visibility narrow (`pub(super)` for sibling helpers),
  and document why non-obvious optimizations exist as current state rather than change history.
- Never trade away filesystem safety, collision handling, dry-run accuracy, symlink or non-UTF-8 safety,
  or public API contracts for marginal gains.

## Optimization workflow

1. Map the selected crates, existing benchmarks, and hot paths.
2. Profile hot workloads and capture fresh same-session baselines (Criterion, plus `hyperfine` for CLI binaries).
3. Rank candidate optimizations by expected real-world impact:
   algorithmic and duplicate-work wins first, then allocation and `Cow` reductions,
   then data layout and I/O, and finally `fearless_simd` where byte scanning remains a measured hotspot.
4. In `check-only` mode, stop here and report the prioritized opportunities with profiling evidence,
   estimated impact, code-quality notes, and proposed benchmarks.
5. In optimize mode, apply one logical optimization at a time:
   - Write or run equivalence tests confirming identical behavior on happy paths and edge cases
     (empty inputs, single elements, scaled inputs, multibyte UTF-8, case folding, collisions, and block boundaries).
   - Measure against the fresh same-session baseline alongside untouched control benchmarks.
   - Keep the change only when it is clean, behavior-preserving, and clears the gain bar
     (a clear win above session noise, and strictly greater than 5 percent consistently for SIMD).
   - If a candidate fails the bar or adds complexity without clear benefit,
     undo those edits cleanly without destructive Git commands and record why it was rejected.
6. After completing the kept optimizations, run a final full (non-`--quick`) Criterion comparison
   (plus `hyperfine` for touched CLI tools and `./simd-bench.sh` when SIMD paths changed).
7. Remove any temporary baseline binary copies under `target/bench-before/` when finished,
   while keeping every added benchmark and equivalence test in source control.

## Verification

After edits, verify all touched crates and every dependent of any changed shared crate:

- `cargo fmt`
- `cargo run --bin rsorder -- -f -x crates/slb/tests/fixtures <touched paths>`
- `cargo clippy --workspace --all-targets -- -Dwarnings`
- `cargo test --workspace`
  (use `cargo nextest run --workspace -E 'package(<name>)'` for fast iteration, then finish with a full workspace test run)
- `cargo check -p filefind-common --no-default-features` when `filefind-common` changed
- `slb` (check) or `slb -f` (fix) on touched comments and Markdown files
- Run deeper verification from `.agents/commands/all-checks.md`,
  such as property tests with higher `PROPTEST_CASES` or fuzz targets when available,
  if changes affect SIMD kernels, persistence formats, concurrency, or file handling.

Never weaken tests, lints, tolerances, or assertions to make an optimization pass.
Report unavailable tools and untested platforms (such as Windows-only crates or x86-64 AVX2 on Apple Silicon) honestly.

## Report

Finish with a concise, evidence-based summary:

1. **Benchmark results**: table of before, after, delta, untouched control benchmark delta,
   tool used (`criterion`, `hyperfine`, or `simd-bench.sh`), and host OS and CPU.
2. **Kept optimizations**: file and line range, optimization category, summary of change and code-quality impact,
   and benchmarks and equivalence tests added or updated.
3. **Evaluated and rejected or deferred candidates**: investigated ideas
   (including `Cow` and `fearless_simd` evaluations that did not clear the threshold)
   with measured numbers or concrete reasons so the same work is not repeated.
4. **Verification and limits**: commands run with outcomes, platform and tool coverage gaps,
   and a final `git status --short` confirming unrelated work remained untouched.
