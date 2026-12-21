#!/usr/bin/env bash
# Assemble both installation layouts from the matching checkout's pinned releases.
set -euo pipefail
state=$1
mkdir -p "$state/bin"

# Pin the published Runner independently of the SDK built by this checkout.
archive=$state/boxlite-runner-v0.17.2-linux-amd64.tar.gz
digest=cd5f96fdec1a8f2d1c0716aa613db84e8ad59f0a7e4b9c04f3594d9a0218c8b0
curl --fail --location --retry 3 --proto '=https' -o "$archive" \
  "https://github.com/boxlite-ai/boxlite/releases/download/v0.17.2/${archive##*/}"
printf '%s  %s\n' "$digest" "$archive" | sha256sum -c -
tar -xzf "$archive" -C "$state/bin" boxlite-runner
test -x "$state/bin/boxlite-runner"

install_release() {
  local tree=$1 layout=$2 name=$3 dir manifest version archive digest release
  dir=$tree/apps/infra/mdeploy/runner-$name
  manifest=$dir/$name.json
  version=$(jq -er .version "$manifest")
  digest=$(jq -er .archiveSha256 "$manifest")
  archive=$state/$digest.tar.gz
  release=$state/$layout/$name
  if [[ ! -f $archive ]]; then
    curl --fail --location --retry 3 --proto '=https' -o "$archive" "$(jq -er .url "$manifest")"
  fi
  printf '%s  %s\n' "$digest" "$archive" | sha256sum --check --status
  if [[ $layout == old ]]; then
    mkdir -p "$release"
    local relative=$version/linux-amd64
    if [[ $name == codex ]]; then relative+=-$digest; fi
    ln -s "/opt/boxlite/agents/$name/$relative" "$release/current"
    release=$release/$relative
  fi
  mkdir -p "$release"
  tar --no-same-owner -xzf "$archive" -C "$release"
  cat "$tree/src/boxlite/src/agents/home.sh" "$dir/common.sh" > "$release/common.sh"
  cp "$dir/setup.sh" "$dir/start.sh" "$release/"
  cp "$dir/$name.LICENSE" "$release/LICENSE"
  if [[ $name == codex ]]; then
    cp "$dir/codex.NOTICE" "$release/NOTICE"
    cp /bin/busybox "$release/busybox"
  fi
  chmod -R a+rX,go-w "$release"
}

for agent in codex opencode; do
  install_release target/legacy old "$agent"
  install_release . current "$agent"
done
