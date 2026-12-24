#!/usr/bin/env bash
# Check the release exactly as a Runner host reads it, without registry credentials.
set -euo pipefail
tag=${1:?missing Runner tag}
sha=${2:?missing Runner commit}
[[ "$tag" =~ ^v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$ && "$sha" =~ ^[a-f0-9]{40}$ ]]
repo="ghcr.io/$GITHUB_REPOSITORY/runner"
manifest=$(jq -er '.manifest | select(test("^sha256:[0-9a-f]{64}$"))' runner.json)
archive=$(jq -er '.archive | select(test("^sha256:[0-9a-f]{64}$"))' runner.json)
if [[ -n "${3:-}" ]]; then
  local_archive=$(sha256sum -- "$3")
  [[ "sha256:${local_archive%% *}" == "$archive" ]] || { echo 'Local Runner archive differs from the candidate' >&2; exit 1; }
fi
anonymous="$RUNNER_TEMP/anonymous-registry.json"
printf '{"auths":{}}\n' > "$anonymous"
resolved=$(oras resolve --registry-config "$anonymous" "$repo:$tag-$sha")
[[ "$resolved" == "$manifest" ]] || { echo 'Runner tag differs from the candidate manifest' >&2; exit 1; }
oras manifest fetch --registry-config "$anonymous" "$repo@$manifest" | jq -e --arg archive "$archive" \
  --arg tag "$tag" --arg sha "$sha" -f "$(dirname "${BASH_SOURCE[0]}")/runner-manifest.jq" >/dev/null
downloaded=$(oras blob fetch --output - --registry-config "$anonymous" "$repo@$archive" | sha256sum)
[[ "sha256:${downloaded%% *}" == "$archive" ]] || { echo 'Anonymous Runner download differs from the candidate' >&2; exit 1; }
