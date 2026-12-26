#!/bin/bash
set -eo pipefail

# Restart Explorer, so it loads a new build of the shell extension.

# Import common functions
DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=./common.sh
source "$DIR/../../common.sh"

USAGE="Usage: $0 [OPTIONS]

Restart Explorer to load a new build of the filemove shell extension.
This closes every open folder window.

OPTIONS: All options are optional
    -h | --help
        Display these instructions.
"

if [ $# -gt 0 ]; then
    case "$1" in
        -h | --help)
            echo "$USAGE"
            exit 0
            ;;
        *)
            print_error_and_exit "Unknown option: $1"
            ;;
    esac
fi

if [ "$BASH_PLATFORM" != "windows" ]; then
    print_error_and_exit "Explorer runs only on Windows"
fi

taskkill //F //IM explorer.exe
# The start command returns at once, so this script does not wait for Explorer to end.
cmd //C start explorer.exe
