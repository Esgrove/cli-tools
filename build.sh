#!/bin/bash
set -eo pipefail

# Build release binaries and put them in the repository root.

# Import common functions
DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=./common.sh
source "$DIR/common.sh"

USAGE="Usage: $0 [OPTIONS]

Build all Rust binaries.

OPTIONS: All options are optional
    -h | --help
        Display these instructions.

    -v | --verbose
        Display commands being executed.
"

while [ $# -gt 0 ]; do
    case "$1" in
        -h | --help)
            echo "$USAGE"
            exit 0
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

require_build_tools

cd "$REPO_ROOT"

print_magenta "Building binaries..."
# Cargo reports the actual executable paths, including for redirected targets.
artifacts_file=$(mktemp)
trap 'rm -f "$artifacts_file"' EXIT
collect_cargo_binary_artifacts "$artifacts_file" --release --workspace --bins

# Check all replacements before moving any existing binary.
executables=()
replacements=()
executable_names=$(get_rust_executable_names)
while IFS= read -r executable; do
    [ -n "$executable" ] || continue
    resolve_binary_artifact "$artifacts_file" "$executable"
    executables+=("$executable")
    replacements+=("$RESOLVED_BINARY_ARTIFACT")
done <<< "$executable_names"

for index in "${!executables[@]}"; do
    executable=${executables[index]}
    print_green "${executable%.exe}"
    mv -f -- "${replacements[index]}" "./$executable"
    ./"$executable" --version
    ./"$executable" -h || :
    echo ""
done

if [ -x "./xtask.exe" ]; then
    ./xtask.exe clean --dryrun --quiet || :
elif [ -x "./xtask" ]; then
    ./xtask clean --dryrun --quiet || :
fi
