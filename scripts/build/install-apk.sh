#!/bin/sh
# Populate apk's cache with retries, then run package installation once, offline.
set -eu
retry=$(dirname "$0")/retry-fetch.sh
cache=$(mktemp -d)
trap 'rm -rf "$cache"' 0
sh "$retry" apk --cache-dir "$cache" update
sh "$retry" apk --cache-dir "$cache" cache download "$@"
apk --cache-dir "$cache" --no-network add "$@"
