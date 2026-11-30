#!/bin/bash
set -eo pipefail

# Build or install the workspace release binaries using the artifact paths reported by Cargo.

# Import common functions
DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=./common.sh
source "$DIR/common.sh"

USAGE="Usage: $0 [OPTIONS]

Build and/or copy every workspace binary into the Cargo bin directory:
\$CARGO_INSTALL_ROOT/bin, else \$CARGO_HOME/bin, else ~/.cargo/bin.
Reads the exact executable paths reported by Cargo's JSON build output.

OPTIONS: All options are optional
    -b | --build-only
        Run the locked release build and write its artifact manifest without copying binaries.

    -m | --manifest <PATH>
        Path to the JSON-lines artifact manifest to write (with --build-only) or read.

    -h | --help
        Display these instructions.

    -v | --verbose
        Display commands being executed.
"

BUILD_ONLY=false
MANIFEST_PATH=""

while [ $# -gt 0 ]; do
    case "$1" in
        -b | --build-only)
            BUILD_ONLY=true
            ;;
        -m | --manifest)
            if [ $# -lt 2 ]; then
                print_usage_and_exit "Missing path for $1"
            fi
            MANIFEST_PATH="$2"
            shift
            ;;
        -h | --help)
            echo "$USAGE"
            exit 0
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

# Print the directory cargo install would put binaries in.
cargo_bin_directory() {
    if [ -n "$CARGO_INSTALL_ROOT" ]; then
        echo "$CARGO_INSTALL_ROOT/bin"
    elif [ -n "$CARGO_HOME" ]; then
        echo "$CARGO_HOME/bin"
    else
        echo "$HOME/.cargo/bin"
    fi
}

# Replace the target with the source through a temporary file in the target directory,
# so a running binary keeps its old file and nothing sees a partially written one.
# Windows cannot replace a running executable, but it can rename it out of the way first.
replace_binary() {
    local source="$1"
    local target="$2"
    local temporary
    temporary="$(dirname "$target")/.$(basename "$target").$$.tmp"
    cp "$source" "$temporary"
    if mv -f "$temporary" "$target" 2> /dev/null; then
        return
    fi
    rm -f "$target.old" 2> /dev/null || true
    if mv -f "$target" "$target.old" && mv -f "$temporary" "$target"; then
        return
    fi
    rm -f "$temporary"
    print_error_and_exit "Failed to replace $target"
}

cd "$REPO_ROOT"

if [ "$BUILD_ONLY" = true ]; then
    require_build_tools
    if [ -z "$MANIFEST_PATH" ]; then
        if [ -n "$XTASK_LOG_DIR" ]; then
            MANIFEST_PATH="$XTASK_LOG_DIR/release-artifacts.jsonl"
        else
            print_usage_and_exit "Pass --manifest <PATH> or set XTASK_LOG_DIR when using --build-only"
        fi
    fi
    collect_cargo_binary_artifacts "$MANIFEST_PATH" --release --locked --workspace --bins
    exit 0
fi

TEMP_MANIFEST=""
if [ -n "$MANIFEST_PATH" ]; then
    if [ -z "$(command -v jq)" ]; then
        print_error_and_exit "jq not found in path. Install jq to read Cargo's build output."
    fi
    if [ ! -f "$MANIFEST_PATH" ]; then
        print_error_and_exit "Missing build artifact manifest: $MANIFEST_PATH"
    fi
    artifacts_file="$MANIFEST_PATH"
elif [ -n "$XTASK_LOG_DIR" ] && [ -f "$XTASK_LOG_DIR/release-artifacts.jsonl" ]; then
    if [ -z "$(command -v jq)" ]; then
        print_error_and_exit "jq not found in path. Install jq to read Cargo's build output."
    fi
    artifacts_file="$XTASK_LOG_DIR/release-artifacts.jsonl"
else
    require_build_tools
    TEMP_MANIFEST=$(mktemp)
    trap 'rm -f "$TEMP_MANIFEST"' EXIT
    collect_cargo_binary_artifacts "$TEMP_MANIFEST" --release --locked --workspace --bins
    artifacts_file="$TEMP_MANIFEST"
fi

# Validate every replacement before modifying any installed binary.
executables=()
replacements=()
executable_names=$(get_rust_executable_names)
while IFS= read -r executable; do
    [ -n "$executable" ] || continue
    resolve_binary_artifact "$artifacts_file" "$executable"
    executables+=("$executable")
    replacements+=("$RESOLVED_BINARY_ARTIFACT")
done <<< "$executable_names"

BIN_DIRECTORY=$(cargo_bin_directory)
mkdir -p "$BIN_DIRECTORY"

for index in "${!executables[@]}"; do
    replace_binary "${replacements[index]}" "$BIN_DIRECTORY/${executables[index]}"
done

print_green "Copied ${#executables[@]} binaries to $BIN_DIRECTORY"
