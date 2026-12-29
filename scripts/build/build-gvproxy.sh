#!/usr/bin/env bash
# Build the Linux network manager using the embedded bridge's pinned patches.
set -euo pipefail

profile=${1:-release}
if [[ $(uname -s) != Linux || ($profile != release && $profile != debug) ]]; then
    echo "Building gvproxy requires Linux and a debug or release profile" >&2
    exit 1
fi

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
output="$root/target/$profile"
mkdir -p "$output"

# The manager runs in a private mount namespace without host libraries.
bash "$root/src/deps/libgvproxy-sys/gvproxy-bridge/go-with-gvproxy-patch.sh" \
    build -tags=netgo,osusergo -ldflags="-s -w -linkmode=external -extldflags=-static" \
    -o "$output/boxlite-gvproxy" .
