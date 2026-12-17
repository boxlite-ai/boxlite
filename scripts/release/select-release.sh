#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
# Copyright (c) 2026 BoxLite AI
# Select the product Release. Only a successful, complete listing proves absence.
set -euo pipefail

lookup() {
    gh api --paginate "repos/$GH_REPO/releases?per_page=100" \
        --jq '.[] | {id, tag_name, draft, target_commitish}' |
        jq -cs --arg tag "$TAG" '
            map(select(.tag_name == $tag)) |
            if length > 1 then error("Multiple releases for " + $tag) else .[0] end'
}

release=$(lookup)
if [[ "$release" == null ]]; then
    if [[ "$COMMAND" != publish ]]; then
        echo "No release found for $TAG" >&2
        exit 1
    fi
    if [[ "${1:-}" != --open ]]; then exit 0; fi
    gh release create "$TAG" --draft --verify-tag --target "$SHA" --generate-notes
    release=$(lookup)
fi

case "$COMMAND" in
    publish) jq -e '.draft == true' <<< "$release" >/dev/null || { echo "Expected a draft for $TAG" >&2; exit 1; } ;;
    repair-*) jq -e '.draft == false' <<< "$release" >/dev/null || { echo 'Repair requires a public Release' >&2; exit 1; } ;;
esac
if [[ "${1:-}" == --open ]]; then
    [[ "$TAG" =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ && "$SHA" =~ ^[0-9a-f]{40}$ ]] || { echo 'Invalid release tag or commit' >&2; exit 1; }
    tag_sha=$(gh api "repos/$GH_REPO/commits/refs%2Ftags%2F$TAG" --jq .sha)
    [[ "$tag_sha" == "$SHA" ]] || { echo "Release tag $TAG moved" >&2; exit 1; }
    target=$(jq -er '.target_commitish | strings | select(length > 0)' <<< "$release")
    if [[ "$target" =~ ^[0-9a-fA-F]{40}$ && "$target" != "$SHA" ]]; then
        echo "Conflicting draft commit for $TAG" >&2
        exit 1
    fi
fi
jq -er 'select(.id > 0) | "id=\(.id)\npublic=\(.draft | not)"' <<< "$release" >> "$GITHUB_OUTPUT"
