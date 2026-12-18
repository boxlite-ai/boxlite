#!/bin/bash
# Build the release CLI and package the runtime reported by Cargo.
set -euo pipefail

if [[ ($# -ne 1 && $# -ne 3) || ! "$1" =~ ^[a-zA-Z0-9][a-zA-Z0-9_-]*$ ]]; then
    printf 'Usage: %s <release-target> [<source-root> <verified-version>]\n' "$0" >&2
    exit 2
fi

script_dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
project_root=$(cd "${2:-$script_dir/../..}" && pwd)
cd "$project_root"

if [[ $# -eq 3 ]]; then
    version=$3
else
    package_id=$(cargo pkgid -p boxlite-cli)
    # Cargo qualifies the version as #name@version when the directory and crate names differ.
    version=${package_id##*#}
    version=${version##*@}
fi
if [[ ! "$version" =~ ^[0-9][a-zA-Z0-9.+-]*$ ]]; then
    printf 'Invalid runtime archive version: %s\n' "$version" >&2
    exit 1
fi
archive="$project_root/boxlite-runtime-v${version}-$1.tar.gz"
rm -f "$archive"

staging=$(mktemp -d "$project_root/.boxlite-runtime.XXXXXX")
trap 'rm -rf "$staging"' EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

runtime_dir=$(bash "$script_dir/cargo-runtime-dir.sh" -p boxlite-cli --release)
for binary in boxlite-shim boxlite-guest guest-mke2fs guest-resize2fs; do
    if [[ ! -f "$runtime_dir/$binary" || ! -s "$runtime_dir/$binary" || ! -x "$runtime_dir/$binary" ]]; then
        printf 'Missing or invalid runtime executable: %s\n' "$runtime_dir/$binary" >&2
        exit 1
    fi
done
for asset in guest-initramfs.cpio; do
    if [[ ! -f "$runtime_dir/$asset" || ! -s "$runtime_dir/$asset" || ! -r "$runtime_dir/$asset" ]]; then
        printf 'Missing or invalid runtime asset: %s\n' "$runtime_dir/$asset" >&2
        exit 1
    fi
done

# Give the archive its release layout without copying the unpacked runtime.
ln -s "$runtime_dir" "$staging/boxlite-runtime"
tar -chzf "$staging/runtime.tar.gz" -C "$staging" boxlite-runtime/
chmod 0644 "$staging/runtime.tar.gz"
mv "$staging/runtime.tar.gz" "$archive"
