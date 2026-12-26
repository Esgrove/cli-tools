#!/bin/bash
set -eo pipefail

# Shared helpers sourced by the other scripts:
# the repository root, platform detection, coloured printing, and Rust build and binary helpers.

# Absolute path to the repo root, which is the directory of this file.
# It is not taken from the current directory, so running a script from inside another git repository still targets this one.
REPO_ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
export REPO_ROOT

# Check platform: BSD (Mac) and GNU (Linux & Git for Windows) coreutils implementations have some differences
# for example in the available command line options.
# The bash OSTYPE variable is preferred over uname,
# since a native Windows uname earlier on PATH, such as the uutils coreutils one, prints "Windows_NT".
# When OSTYPE is unset, uname is the fallback, and every Windows form of its output is recognized.
PLATFORM_NAME="${OSTYPE:-$(uname -s)}"
case "$PLATFORM_NAME" in
    "darwin"* | "Darwin")
        BASH_PLATFORM="mac"
        ;;
    "msys" | "cygwin" | "MINGW"* | "MSYS"* | "CYGWIN"* | "Windows_NT")
        BASH_PLATFORM="windows"
        ;;
    *)
        BASH_PLATFORM="linux"
        ;;
esac
export BASH_PLATFORM

# Print a message with green color
print_green() {
    printf "\e[1;49;32m%s\e[0m\n" "$1"
}

# Print a message with magenta color
print_magenta() {
    printf "\e[1;49;35m%s\e[0m\n" "$1"
}

# Print a message with red color
print_red() {
    printf "\e[1;49;31m%s\e[0m\n" "$1"
}

# Print a message with yellow color
print_yellow() {
    printf "\e[1;49;33m%s\e[0m\n" "$1"
}

# Print an error and exit the program
print_error_and_exit() {
    print_red "ERROR: $1"
    # use exit code if given as second argument, otherwise default to 1
    exit "${2:-1}"
}

# Print usage and exit the program. An optional error message can be given as well.
print_usage_and_exit() {
    if [ $# -eq 1 ]; then
        print_red "ERROR: $1"
    fi
    if [ -z "$USAGE" ]; then
        print_red "No usage text provided in variable USAGE"
    else
        echo "$USAGE"
    fi
    # use exit code if given as second argument, otherwise default to 1
    exit "${2:-1}"
}

# Get all Rust executable names from the workspace crate manifests
get_rust_executable_names() {
    local suffix=""
    if [ "$BASH_PLATFORM" = "windows" ]; then
        suffix=".exe"
    fi
    awk -F'=' -v suffix="$suffix" '/\[\[bin\]\]/,/name/ {
        if ($1 ~ /name/) {
            gsub(/[ "\r]/, "", $2)
            print $2 suffix
        }
    }' "$REPO_ROOT"/crates/*/Cargo.toml
}

# if DRYRUN or DRY_RUN has been set, only print commands instead of running them
run_command() {
    if [ "$DRY_RUN" = true ] || [ "$DRYRUN" = true ]; then
        echo "DRYRUN: $*"
    else
        echo "Running: $*"
        "$@"
    fi
}

# Run the xtask runner built from this repository with the repository task file.
# The installed xtask can be older than the task file, so the scripts always build the one in crates/xtask.
run_xtask() {
    cargo run --quiet --locked --manifest-path "$REPO_ROOT/Cargo.toml" --package cli-tools-xtask --bin xtask -- \
        --config "$REPO_ROOT/xtask.toml" "$@"
}

# Verify that cargo and jq are available on PATH for reading Cargo's JSON build output.
require_build_tools() {
    if [ -z "$(command -v cargo)" ]; then
        print_error_and_exit "Cargo not found in path. Maybe install rustup?"
    fi
    if [ -z "$(command -v jq)" ]; then
        print_error_and_exit "jq not found in path. Install jq to read Cargo's build output."
    fi
}

# Run `cargo build` with the given arguments and write `{name, executable}` JSON lines to `manifest_path`,
# for the binary targets and for the DLLs that a build with `--lib` makes.
collect_cargo_binary_artifacts() {
    local manifest_path="$1"
    shift
    mkdir -p "$(dirname "$manifest_path")"
    cargo build "$@" --message-format=json-render-diagnostics |
        jq -Rc 'fromjson? | objects | select(.reason == "compiler-artifact") | .target.name as $name |
            if .executable != null and (.target.kind | index("bin")) then {name: $name, executable}
            elif (.target.kind | index("cdylib")) then
                .filenames[] | select(endswith(".dll")) | {name: $name, executable: .}
            else empty end' > "$manifest_path"
}

# Resolve the unique built executable path for `executable` from `manifest_path`,
# converting Windows paths via cygpath and verifying that the replacement is an executable file.
# Stores the resolved path in RESOLVED_BINARY_ARTIFACT without spawning a subshell.
resolve_binary_artifact() {
    local manifest_path="$1"
    local executable="$2"
    local name="${executable%.exe}"
    local replacement
    if ! replacement=$(jq -esj --arg name "${name%.dll}" \
        'map(select(.name == $name) | .executable) | select(length == 1) | first' "$manifest_path"); then
        print_error_and_exit "Expected exactly one Cargo replacement for $executable."
    fi
    if [ "$BASH_PLATFORM" = "windows" ]; then
        replacement=$(cygpath -u -- "$replacement")
    fi
    if [ ! -f "$replacement" ] || [ ! -x "$replacement" ]; then
        print_error_and_exit "Replacement for $executable is not an executable file: $replacement"
    fi
    RESOLVED_BINARY_ARTIFACT="$replacement"
    export RESOLVED_BINARY_ARTIFACT
}
