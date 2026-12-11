#!/bin/bash
set -euo pipefail

fail() {
  printf '%s\n' "$*" >&2
  exit 1
}

[[ $(uname -s)/$(uname -m) == Linux/x86_64 && ${OPENCODE_PLATFORM:-} == linux-amd64 ]] ||
  fail 'The Runner requires a Linux amd64 OpenCode build'
[[ ${OPENCODE_VERSION:-} =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] ||
  fail 'The Runner requires an exact OpenCode version'
[[ ${OPENCODE_ARCHIVE_SHA256:-} =~ ^[0-9a-f]{64}$ && ${OPENCODE_EXECUTABLE_SHA256:-} =~ ^[0-9a-f]{64}$ ]] ||
  fail 'OpenCode requires pinned SHA-256 digests for the archive and executable'
[[ -f ${OPENCODE_LICENSE:-} ]] || fail 'OpenCode requires its upstream license notice'

archive=${OPENCODE_ARCHIVE:-}
[[ -f $archive && ! -L $archive ]] || fail 'OpenCode requires a regular archive file'
staging=$(mktemp -d)
publish=
trap 'rm -rf -- "$staging"; if [[ -n $publish ]]; then rm -rf -- "$publish"; fi' EXIT

printf '%s  %s\n' "$OPENCODE_ARCHIVE_SHA256" "$archive" | sha256sum --check --status ||
  fail 'OpenCode archive SHA-256 mismatch'
(ulimit -f 262144 && tar -xOzf "$archive" opencode) >"$staging/opencode"
printf '%s  %s\n' "$OPENCODE_EXECUTABLE_SHA256" "$staging/opencode" | sha256sum --check --status ||
  fail 'OpenCode executable SHA-256 mismatch'

version_dir="${1:-/opt/boxlite/agents/opencode}/$OPENCODE_VERSION"
install -d -m 0755 "$version_dir/$OPENCODE_PLATFORM"
publish=$(mktemp -d "$version_dir/.opencode.XXXXXX")
install -m 0555 "$staging/opencode" "$publish/opencode"
install -m 0444 "$OPENCODE_LICENSE" "$publish/LICENSE"
printf '%s  %s/opencode\n' "$OPENCODE_EXECUTABLE_SHA256" "$OPENCODE_PLATFORM" >"$publish/executable.sha256"
chmod 0444 "$publish/executable.sha256"
mv -f -- "$publish/LICENSE" "$version_dir/$OPENCODE_PLATFORM/LICENSE"
mv -f -- "$publish/opencode" "$version_dir/$OPENCODE_PLATFORM/opencode"
mv -f -- "$publish/executable.sha256" "$version_dir/$OPENCODE_PLATFORM.sha256"
