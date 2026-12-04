#!/bin/sh
# Show, set, or check Forwiroh's release version.
set -eu

usage() {
    printf 'Usage: %s [VERSION | --check]\n' "$0"
}

case $# in
    0) set -- --show ;;
    1)
        case $1 in
            -h|--help) usage; exit 0 ;;
            --check) set -- ;;
            *) set -- "--set=$1" ;;
        esac
        ;;
    *) usage >&2; exit 1 ;;
esac

exec python3 "$(dirname "$0")/scripts/check-release.py" "$@"
