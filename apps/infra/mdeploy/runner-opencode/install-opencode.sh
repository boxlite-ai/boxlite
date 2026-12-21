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
trap 'rm -rf -- "$staging"' EXIT

printf '%s  %s\n' "$OPENCODE_ARCHIVE_SHA256" "$archive" | sha256sum --check --status ||
  fail 'OpenCode archive SHA-256 mismatch'
(ulimit -f 262144 && tar -xOzf "$archive" opencode) >"$staging/opencode"
printf '%s  %s\n' "$OPENCODE_EXECUTABLE_SHA256" "$staging/opencode" | sha256sum --check --status ||
  fail 'OpenCode executable SHA-256 mismatch'

destination=${1:-/opt/boxlite/agents/opencode}
install -d -m 0755 "$destination"
install -m 0555 "$staging/opencode" "$destination/opencode-glibc"
install -m 0444 "$OPENCODE_LICENSE" "$destination/LICENSE"
