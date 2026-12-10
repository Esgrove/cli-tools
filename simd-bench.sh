#!/bin/bash
set -eo pipefail

# Benchmark the SIMD byte scanning kernels and the pipelines that use them, and write a Markdown summary table.

# Import common functions
DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=./common.sh
source "$DIR/common.sh"

USAGE="Usage: $0 [OPTIONS]

Benchmark the code paths that use the SIMD kernels, and the kernels against the scalar code they replace.
The pipeline benchmarks are saved as the Criterion baseline named pipeline and the kernels as kernels,
and a summary table is written to target/simd-bench-<os>-<arch>.md.
See docs/simd.md for how to read the results.

OPTIONS: All options are optional
    -h | --help
        Display these instructions.

    -q | --quick
        Shorter warm up and measurement times, noisier but much faster.

    -s | --summary-only
        Skip running benchmarks and only print the summary of the saved baselines.

    -v | --verbose
        Display commands being executed.
"

CRITERION_ARGS=(--noplot)
SUMMARY_ONLY=false

while [ $# -gt 0 ]; do
    case "$1" in
        -h | --help)
            echo "$USAGE"
            exit 0
            ;;
        -q | --quick)
            CRITERION_ARGS+=(--warm-up-time 1 --measurement-time 2)
            ;;
        -s | --summary-only)
            SUMMARY_ONLY=true
            ;;
        -v | --verbose)
            set -x
            ;;
        *)
            print_error_and_exit "Unknown option: $1"
            ;;
    esac
    shift
done

if [ -z "$(command -v cargo)" ]; then
    print_error_and_exit "Cargo not found in path. Maybe install rustup?"
fi

# Benchmarks that run through code using cli_tools::simd.
SLB_FILTER="scan/|format/|check/|tokenize_line|reflow_paragraph|reword"
DUPE_FILTER="normalize_stem"

cd "$REPO_ROOT"

if [ "$SUMMARY_ONLY" = false ]; then
    print_magenta "Pipeline benchmarks"
    cargo bench --bench semantic_line_breaks -- --save-baseline pipeline "${CRITERION_ARGS[@]}" "$SLB_FILTER"
    cargo bench --bench dupe_find -- --save-baseline pipeline "${CRITERION_ARGS[@]}" "$DUPE_FILTER"
    print_magenta "Kernel microbenchmarks"
    cargo bench --bench simd -- --save-baseline kernels "${CRITERION_ARGS[@]}"
fi

if [ -z "$(command -v python3)" ] && [ -z "$(command -v python)" ]; then
    print_yellow "Python not found, skipping the summary. Baselines are in target/criterion/*/pipeline and */kernels"
    exit 0
fi
PYTHON="$(command -v python3 || command -v python)"

SUMMARY="target/simd-bench-$(uname -s)-$(uname -m).md"
"$PYTHON" "$REPO_ROOT/scripts/summarize_simd_bench.py" --root target/criterion > "$SUMMARY"

cat "$SUMMARY"
print_green "Summary written to $SUMMARY"
