#!/bin/bash
set -eo pipefail

# Run cargo-mutants on high-value pure-logic targets or on a git diff.
# Uses cargo-nextest via .cargo/mutants.toml and writes output under target/mutants/ by default.

# Import common functions
DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=./common.sh
source "$DIR/common.sh"

JOBS_DEFAULT=4
JOBS="${CARGO_MUTANTS_JOBS:-$JOBS_DEFAULT}"
JOBSERVER_TASKS_DEFAULT=8
JOBSERVER_TASKS="${CARGO_MUTANTS_JOBSERVER_TASKS:-$JOBSERVER_TASKS_DEFAULT}"
OUTPUT_ROOT="target/mutants"
DIFF_MODE=false
DIFF_REF=""
LIST_ONLY=false
ITERATE=false
TARGETS=()

CORE_TARGETS=(
    common
    media
    dupefind
    dots
    rsorder
    vconvert
    filefind-common
    filefind-daemon
    filemove
    dirmove
    serato
    track-rename
)

ALL_TARGETS=(
    "${CORE_TARGETS[@]}"
    slb
)

USAGE="Usage: $0 [OPTIONS]

Run cargo-mutants on named high-value pure-logic targets or on a git diff.
Defaults to running against uncommitted changes relative to HEAD when neither --diff nor --target is given.

OPTIONS: All options are optional
    -h | --help
        Display these instructions.

    -d | --diff [REF]
        Mutate only code touched by git diff against HEAD, or against REF...HEAD when REF is given.

    -t | --target <NAME>
        Run a named high-value target preset. May be repeated.
        Targets: common, media, dupefind, dots, rsorder, vconvert,
                 filefind-common, filefind-daemon, filemove, dirmove, serato,
                 track-rename, slb, core, all.

    -l | --list
        List generated mutants without building or running tests.

    -j | --jobs <N>
        Number of parallel cargo-mutants workers. Defaults to $JOBS_DEFAULT or CARGO_MUTANTS_JOBS.

    -T | --jobserver-tasks <N>
        Maximum parallel compiler and test tasks across all workers.
        Defaults to $JOBSERVER_TASKS_DEFAULT or CARGO_MUTANTS_JOBSERVER_TASKS.

    -i | --iterate
        Skip mutants that were already caught in previous runs in the same output directory.

    -o | --output <DIR>
        Root directory for mutants.out folders. Defaults to $OUTPUT_ROOT.

    -v | --verbose
        Display commands being executed.
"

# Verify that cargo-mutants and cargo-nextest are available on PATH.
require_mutant_tools() {
    if [ -z "$(command -v cargo)" ]; then
        print_error_and_exit "cargo not found in path. Install Rust first: https://rustup.rs"
    fi
    if [ -z "$(command -v cargo-mutants)" ]; then
        print_error_and_exit "cargo-mutants not found in path. Install it with: cargo install --locked cargo-mutants"
    fi
    if [ -z "$(command -v cargo-nextest)" ]; then
        print_error_and_exit "cargo-nextest not found in path. Install it with: cargo install --locked cargo-nextest"
    fi
}

# Expand a single target name into one or more concrete target identifiers.
expand_target() {
    local target="$1"
    case "$target" in
        core)
            RESOLVED_TARGETS+=("${CORE_TARGETS[@]}")
            ;;
        all)
            RESOLVED_TARGETS+=("${ALL_TARGETS[@]}")
            ;;
        common | media | dupefind | dots | rsorder | vconvert | filefind-common | filefind-daemon | filemove | dirmove | serato | track-rename | slb)
            RESOLVED_TARGETS+=("$target")
            ;;
        *)
            print_usage_and_exit "Unknown target: $target"
            ;;
    esac
}

# Run cargo-mutants against a temporary git diff file.
run_diff_mode() {
    local diff_file
    local output_dir="$OUTPUT_ROOT/diff"
    local args=(--workspace --in-diff)

    diff_file=$(mktemp "${TMPDIR:-/tmp}/cli-tools-mutants.XXXXXX.diff")
    # shellcheck disable=SC2064
    trap "rm -f '$diff_file'" EXIT

    if [ -n "$DIFF_REF" ]; then
        git diff "$DIFF_REF...HEAD" > "$diff_file"
    else
        git diff HEAD > "$diff_file"
    fi

    if [ ! -s "$diff_file" ]; then
        print_yellow "No diff lines found for cargo-mutants"
        return 0
    fi

    args+=("$diff_file")
    if [ "$LIST_ONLY" = true ]; then
        args+=(--list)
    else
        local nextest_threads=$((JOBSERVER_TASKS / JOBS))
        if [ "$nextest_threads" -lt 1 ]; then
            nextest_threads=1
        fi
        mkdir -p "$output_dir"
        args+=(-j "$JOBS" --jobserver-tasks "$JOBSERVER_TASKS" -o "$output_dir")
        if [ "$ITERATE" = true ]; then
            args+=(--iterate)
        fi
        print_magenta "Running cargo-mutants on git diff"
        NEXTEST_TEST_THREADS="$nextest_threads" cargo mutants "${args[@]}"
        return 0
    fi

    print_magenta "Running cargo-mutants on git diff"
    cargo mutants "${args[@]}"
}

# Run cargo-mutants for one concrete target preset.
run_target() {
    local target="$1"
    local output_dir="$OUTPUT_ROOT/$target"
    local args=()

    case "$target" in
        common)
            args=(
                -p cli-tools-common
                -f crates/common/src/date.rs
                -f crates/common/src/simd.rs
                -f crates/common/src/utils.rs
                -f crates/common/src/paths.rs
                -f crates/common/src/batch_rename.rs
            )
            ;;
        media)
            args=(
                -p cli-tools-media
                -f crates/media/src/resolution.rs
            )
            ;;
        dupefind)
            args=(
                -p cli-tools-dupefind
                --no-default-features
            )
            ;;
        dots)
            args=(
                -p cli-tools-dots
                --no-default-features
            )
            ;;
        rsorder)
            args=(
                -p cli-tools-rsorder
                --no-default-features
            )
            ;;
        vconvert)
            args=(
                -p cli-tools-vconvert
                --no-default-features
                -f crates/vconvert/src/classification.rs
                -f crates/vconvert/src/bitrate_limit.rs
                -f crates/vconvert/src/convert/subtitles.rs
            )
            ;;
        filefind-common)
            args=(
                -p filefind-common
                -f crates/filefind-common/src/scope.rs
                -f crates/filefind-common/src/index_updates.rs
                -f crates/filefind-common/src/database/search.rs
                -f crates/filefind-common/src/database/duplicates.rs
            )
            ;;
        filefind-daemon)
            args=(
                -p filefind-daemon
                -f crates/filefind-daemon/src/usn_buffer.rs
                -f crates/filefind-daemon/src/path_cache.rs
                -f crates/filefind-daemon/src/watcher/pending_events.rs
                --cargo-test-arg=--bins
            )
            ;;
        filemove)
            args=(
                -p cli-tools-filemove
                -f crates/filemove/src/planner.rs
                -f crates/filemove/src/conflict.rs
                -f crates/filemove/src/scheduler.rs
            )
            ;;
        dirmove)
            args=(
                -p cli-tools-dirmove
                --no-default-features
            )
            ;;
        serato)
            args=(
                -p cli-tools-serato
            )
            ;;
        track-rename)
            args=(
                -p cli-tools-track-rename
                --no-default-features
                -f crates/track-rename/src/formatting.rs
                -f crates/track-rename/src/genre.rs
                -f crates/track-rename/src/serato/serato_crate.rs
            )
            ;;
        slb)
            args=(
                -p cli-tools-slb
                --no-default-features
            )
            ;;
        *)
            print_error_and_exit "Unhandled target: $target"
            ;;
    esac

    if [ "$LIST_ONLY" = true ]; then
        print_magenta "Mutants for target: $target"
        cargo mutants "${args[@]}" --list
        return 0
    fi

    local nextest_threads=$((JOBSERVER_TASKS / JOBS))
    if [ "$nextest_threads" -lt 1 ]; then
        nextest_threads=1
    fi

    mkdir -p "$output_dir"
    args+=(-j "$JOBS" --jobserver-tasks "$JOBSERVER_TASKS" -o "$output_dir")
    if [ "$ITERATE" = true ]; then
        args+=(--iterate)
    fi

    print_magenta "Running cargo-mutants for target: $target"
    NEXTEST_TEST_THREADS="$nextest_threads" cargo mutants "${args[@]}"
}

while [ $# -gt 0 ]; do
    case "$1" in
        -h | --help)
            echo "$USAGE"
            exit 0
            ;;
        -d | --diff)
            DIFF_MODE=true
            if [ $# -ge 2 ] && [[ "$2" != -* ]]; then
                DIFF_REF="$2"
                shift
            fi
            ;;
        -t | --target)
            [ $# -ge 2 ] || print_usage_and_exit "Missing value for $1"
            TARGETS+=("$2")
            shift
            ;;
        -l | --list)
            LIST_ONLY=true
            ;;
        -j | --jobs)
            [ $# -ge 2 ] || print_usage_and_exit "Missing value for $1"
            [[ "$2" =~ ^[1-9][0-9]*$ ]] || print_usage_and_exit "$1 needs a positive whole number, got '$2'"
            JOBS="$2"
            shift
            ;;
        -T | --jobserver-tasks)
            [ $# -ge 2 ] || print_usage_and_exit "Missing value for $1"
            [[ "$2" =~ ^[1-9][0-9]*$ ]] || print_usage_and_exit "$1 needs a positive whole number, got '$2'"
            JOBSERVER_TASKS="$2"
            shift
            ;;
        -i | --iterate)
            ITERATE=true
            ;;
        -o | --output)
            [ $# -ge 2 ] || print_usage_and_exit "Missing value for $1"
            OUTPUT_ROOT="$2"
            shift
            ;;
        -v | --verbose)
            set -x
            ;;
        *)
            print_usage_and_exit "Unknown option: $1"
            ;;
    esac
    shift
done

require_mutant_tools
cd "$REPO_ROOT"

if [ "$DIFF_MODE" = true ] && [ "${#TARGETS[@]}" -gt 0 ]; then
    print_usage_and_exit "Cannot combine --diff with --target"
fi

if [ "$DIFF_MODE" = true ] || [ "${#TARGETS[@]}" -eq 0 ]; then
    run_diff_mode
    exit 0
fi

RESOLVED_TARGETS=()
for target in "${TARGETS[@]}"; do
    expand_target "$target"
done

for target in "${RESOLVED_TARGETS[@]}"; do
    run_target "$target"
done

print_green "Mutation testing completed"
