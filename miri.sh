#!/bin/bash
set -eo pipefail

# Run the unit tests of the crates that parse untrusted bytes under Miri, which detects undefined behavior.
# Miri needs the nightly toolchain with the miri component, and cargo-nextest runs the tests in parallel.

# Import common functions
DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=./common.sh
source "$DIR/common.sh"

# The Serato tag parsers read GEOB frames from any audio file, and AudioBatch uses them too.
PACKAGES=(
    cli-tools-serato
)

INSTALL=false

USAGE="Usage: $0 [OPTIONS]

Run the unit tests of the crates that parse untrusted bytes under Miri: ${PACKAGES[*]}.
Needs the nightly toolchain with the miri component, and cargo-nextest.
Tests whose run time Miri would multiply into hours, such as the property tests, are ignored under Miri.

OPTIONS: All options are optional
    -h | --help
        Display these instructions.

    -i | --install
        Install the nightly toolchain with the miri and rust-src components first.

    -v | --verbose
        Display commands being executed.
"

while [ $# -gt 0 ]; do
    case "$1" in
        -h | --help)
            echo "$USAGE"
            exit 0
            ;;
        -i | --install)
            INSTALL=true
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

if [ -z "$(command -v rustup)" ]; then
    print_error_and_exit "rustup not found in path, it provides the nightly toolchain that Miri needs"
fi
if [ -z "$(command -v cargo-nextest)" ]; then
    print_error_and_exit "cargo-nextest not found in path. Install it with: cargo install --locked cargo-nextest"
fi

if [ "$INSTALL" = true ]; then
    print_magenta "Installing nightly Miri..."
    rustup toolchain install nightly --profile minimal --component miri,rust-src
fi
if ! cargo +nightly miri --version > /dev/null 2>&1; then
    print_error_and_exit "Miri is not installed, run: $0 --install"
fi

cd "$REPO_ROOT"

# Miri interprets the code for the host it runs on, so the native CPU flags of .cargo/config.toml do not apply.
export RUSTFLAGS=""

package_args=()
for package in "${PACKAGES[@]}"; do
    package_args+=(-p "$package")
done

print_magenta "Running ${PACKAGES[*]} under Miri..."
cargo +nightly miri nextest run --no-fail-fast "${package_args[@]}" --lib
