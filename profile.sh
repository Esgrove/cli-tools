#!/bin/bash
set -eo pipefail

# Profile a workspace binary with the profiling Cargo profile and print a text hotspot summary.
# Saves the raw samply profile or macOS xctrace bundle and the text summary under target/profile/.

# Import common functions
DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=./common.sh
source "$DIR/common.sh"

TOOL="auto"
RATE=4000
ITERATIONS=1
TOP_COUNT=25
OUTPUT_DIR="target/profile"
BUILD_BINARY=true
WRITE_FOLDED=false
WALL_CLOCK=false
SUMMARIZER="$REPO_ROOT/scripts/summarize_profile.py"

USAGE="Usage: $0 [OPTIONS] <BIN> [-- ARGS...]

Build a workspace binary with --profile profiling, capture a CPU profile,
and print top self-time functions, top inclusive-time functions, and hot call paths as plain text.
The raw profile is saved under $OUTPUT_DIR so you can also open it with samply load or Instruments.

OPTIONS: All options are optional
    -h | --help
        Display these instructions.

    -b | --no-build
        Skip cargo build --profile profiling --bin <BIN>.

    -t | --tool <auto|samply|xctrace>
        Profiler backend to use. Defaults to auto (prefers samply, falls back to xctrace on macOS).

    -r | --rate <HZ>
        Sampling rate in Hz for samply. Defaults to $RATE.

    -i | --iterations <N>
        Number of command runs to combine in samply (useful for short CLI runs). Defaults to $ITERATIONS.

    -n | --top <N>
        Number of functions and call stacks to show in the text summary. Defaults to $TOP_COUNT.

    -w | --wall-clock
        Weight samply samples by wall-clock sample count instead of on-CPU threadCPUDelta (shows blocking and waits).

    -f | --folded
        Write collapsed stack counts to <output>/<BIN>.folded for diffing or flamegraph tools.

    -o | --output <DIR>
        Directory for raw profile data and text summaries. Defaults to $OUTPUT_DIR.

    -v | --verbose
        Display commands being executed.
"

# Pick the profiler backend and verify that its required commands are installed.
select_profiler() {
    if [ "$TOOL" = "auto" ]; then
        if [ "$BASH_PLATFORM" != "windows" ] && [ -n "$(command -v samply)" ]; then
            TOOL="samply"
        elif [ "$BASH_PLATFORM" = "mac" ] && [ -n "$(command -v xctrace)" ]; then
            TOOL="xctrace"
        else
            print_error_and_exit "No supported profiler found. On macOS, install samply or Xcode command line tools (xctrace)."
        fi
    fi

    case "$TOOL" in
        samply)
            if [ "$BASH_PLATFORM" = "windows" ]; then
                print_error_and_exit "samply does not support recording on Windows"
            fi
            if [ -z "$(command -v samply)" ]; then
                print_error_and_exit "samply not found in path. Install it with: cargo install --locked samply && samply setup -y"
            fi
            ;;
        xctrace)
            if [ "$BASH_PLATFORM" != "mac" ] || [ -z "$(command -v xctrace)" ]; then
                print_error_and_exit "xctrace is only available on macOS with Xcode command line tools"
            fi
            ;;
        *)
            print_usage_and_exit "Unknown profiler tool: $TOOL (expected auto, samply, or xctrace)"
            ;;
    esac

    PYTHON="$(command -v python3 || command -v python || true)"
    if [ -z "$PYTHON" ]; then
        print_error_and_exit "python3 not found in path. Python is needed to format the text profile summary."
    fi
}

# Build the target binary with the profiling profile (release optimizations plus debug symbols).
build_profiling_binary() {
    if [ "$BUILD_BINARY" = false ]; then
        return
    fi
    if [ -z "$(command -v cargo)" ]; then
        print_error_and_exit "cargo not found in path. Install Rust first: https://rustup.rs"
    fi
    print_magenta "Building $BIN_NAME with --profile profiling"
    cargo build --profile profiling --bin "$BIN_NAME"
}

# Record a CPU profile using samply in non-interactive presymbolicated mode and print the text summary.
run_samply() {
    local profile_path="$OUTPUT_DIR/$BIN_NAME.json"
    local syms_path="$OUTPUT_DIR/$BIN_NAME.syms.json"
    local summary_path="$OUTPUT_DIR/$BIN_NAME.txt"
    local summary_args=(samply --profile "$profile_path" --syms "$syms_path" --top "$TOP_COUNT")

    if [ "$WALL_CLOCK" = true ]; then
        summary_args+=(--wall-clock)
    fi
    if [ "$WRITE_FOLDED" = true ]; then
        summary_args+=(--folded "$OUTPUT_DIR/$BIN_NAME.folded")
    fi

    rm -f "$profile_path" "$syms_path"
    print_magenta "Profiling $BIN_NAME with samply ($RATE Hz, $ITERATIONS iteration(s))"

    local target_status=0
    samply record \
        --save-only \
        --unstable-presymbolicate \
        --reuse-threads \
        -r "$RATE" \
        --iteration-count "$ITERATIONS" \
        -o "$profile_path" \
        -- "$BIN_PATH" "$@" || target_status=$?

    if [ ! -f "$profile_path" ]; then
        print_error_and_exit "samply did not produce $profile_path (exit status $target_status). On macOS, run 'samply setup -y' once."
    fi
    if [ "$target_status" -ne 0 ]; then
        print_yellow "Target command exited with status $target_status; summarizing captured samples"
    fi

    "$PYTHON" "$SUMMARIZER" "${summary_args[@]}" > "$summary_path"

    cat "$summary_path"
    print_green "Summary written to $summary_path"
    if [ "$WRITE_FOLDED" = true ]; then
        print_green "Folded stacks written to $OUTPUT_DIR/$BIN_NAME.folded"
    fi
}

# Record a CPU profile using macOS xctrace Time Profiler, export XML, and print the text summary.
run_xctrace() {
    local trace_path="$OUTPUT_DIR/$BIN_NAME.trace"
    local xml_path="$OUTPUT_DIR/$BIN_NAME.xctrace.xml"
    local summary_path="$OUTPUT_DIR/$BIN_NAME.txt"
    local summary_args=(xctrace --trace "$trace_path" --xml "$xml_path" --top "$TOP_COUNT")

    if [ "$WRITE_FOLDED" = true ]; then
        summary_args+=(--folded "$OUTPUT_DIR/$BIN_NAME.folded")
    fi

    rm -rf "$trace_path" "$xml_path"
    print_magenta "Profiling $BIN_NAME with xctrace Time Profiler"

    local target_status=0
    xctrace record \
        --template 'Time Profiler' \
        --output "$trace_path" \
        --launch -- "$BIN_PATH" "$@" || target_status=$?

    if [ ! -d "$trace_path" ]; then
        print_error_and_exit "xctrace did not produce $trace_path (exit status $target_status)"
    fi
    if [ "$target_status" -ne 0 ]; then
        print_yellow "xctrace returned status $target_status; exporting captured samples"
    fi

    xctrace export \
        --input "$trace_path" \
        --xpath '/trace-toc/run[@number="1"]/data/table[@schema="time-profile"]' \
        --output "$xml_path"

    "$PYTHON" "$SUMMARIZER" "${summary_args[@]}" > "$summary_path"
    rm -f "$xml_path"

    cat "$summary_path"
    print_green "Summary written to $summary_path"
    if [ "$WRITE_FOLDED" = true ]; then
        print_green "Folded stacks written to $OUTPUT_DIR/$BIN_NAME.folded"
    fi
}

BIN_NAME=""
TARGET_ARGS=()

while [ $# -gt 0 ]; do
    case "$1" in
        -h | --help)
            echo "$USAGE"
            exit 0
            ;;
        -b | --no-build)
            BUILD_BINARY=false
            ;;
        -t | --tool)
            [ $# -ge 2 ] || print_usage_and_exit "Missing value for $1"
            TOOL="$2"
            shift
            ;;
        -r | --rate)
            [ $# -ge 2 ] || print_usage_and_exit "Missing value for $1"
            [[ "$2" =~ ^[1-9][0-9]*$ ]] || print_usage_and_exit "$1 needs a positive whole number, got '$2'"
            RATE="$2"
            shift
            ;;
        -i | --iterations)
            [ $# -ge 2 ] || print_usage_and_exit "Missing value for $1"
            [[ "$2" =~ ^[1-9][0-9]*$ ]] || print_usage_and_exit "$1 needs a positive whole number, got '$2'"
            ITERATIONS="$2"
            shift
            ;;
        -n | --top)
            [ $# -ge 2 ] || print_usage_and_exit "Missing value for $1"
            [[ "$2" =~ ^[1-9][0-9]*$ ]] || print_usage_and_exit "$1 needs a positive whole number, got '$2'"
            TOP_COUNT="$2"
            shift
            ;;
        -w | --wall-clock)
            WALL_CLOCK=true
            ;;
        -f | --folded)
            WRITE_FOLDED=true
            ;;
        -o | --output)
            [ $# -ge 2 ] || print_usage_and_exit "Missing value for $1"
            OUTPUT_DIR="$2"
            shift
            ;;
        -v | --verbose)
            set -x
            ;;
        --)
            shift
            if [ -z "$BIN_NAME" ]; then
                [ $# -ge 1 ] || print_usage_and_exit "Missing binary name after --"
                BIN_NAME="$1"
                shift
            fi
            TARGET_ARGS=("$@")
            break
            ;;
        -*)
            print_usage_and_exit "Unknown option: $1"
            ;;
        *)
            BIN_NAME="$1"
            shift
            if [ "${1:-}" = "--" ]; then
                shift
            fi
            TARGET_ARGS=("$@")
            break
            ;;
    esac
    shift
done

if [ -z "$BIN_NAME" ]; then
    print_usage_and_exit "Missing workspace binary name"
fi

select_profiler
cd "$REPO_ROOT"
build_profiling_binary

BIN_PATH="$REPO_ROOT/target/profiling/$BIN_NAME"
if [ ! -x "$BIN_PATH" ]; then
    print_error_and_exit "Profiling binary not found or not executable: $BIN_PATH"
fi

mkdir -p "$OUTPUT_DIR"

if [ "$TOOL" = "samply" ]; then
    run_samply "${TARGET_ARGS[@]}"
else
    run_xctrace "${TARGET_ARGS[@]}"
fi
