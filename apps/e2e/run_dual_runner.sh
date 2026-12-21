#!/usr/bin/env bash
# Assemble both installation layouts from the matching checkout's pinned releases.
set -euo pipefail
[[ ${RUNNER_ENVIRONMENT:-} == github-hosted && ${GITHUB_ACTIONS:-} == true ]] || {
  echo "Requires a disposable GitHub-hosted VM" >&2
  exit 1
}
cd "$(dirname "$0")/../.."
state=target/e2e
test -c /dev/fuse
mode=$(stat -c '%a' /dev/kvm)
trap 'sudo chmod "$mode" /dev/kvm' EXIT
sudo chmod a+rw /dev/kvm
make _ensure-kvm

corepack enable
make setup:submodules
curl -fsSL --retry 3 https://s3.amazonaws.com/mountpoint-s3-release/1.20.0/x86_64/mount-s3-1.20.0-x86_64.deb -o /tmp/mount-s3.deb
echo '090a767c34889a1fe9f8a10f009745ead4129707890725625a50d3254136cc36  /tmp/mount-s3.deb' | sha256sum -c -
sudo apt-get update -qq -o Acquire::Retries=3
sudo apt-get install -y --no-install-recommends /tmp/mount-s3.deb busybox-static \
  libcap-dev meson ninja-build patchelf protobuf-compiler python3-venv

make test:e2e:deps test:e2e:deps:apps
make test:e2e:build:python test:e2e:build:runner test:e2e:build:proxies

# Check out only the installation inputs corresponding to the release binary.
git clone --quiet --filter=blob:none --no-checkout --depth=1 --branch v0.17.2 \
  https://github.com/boxlite-ai/boxlite.git target/legacy
git -C target/legacy checkout 97af9a7f9b226d7d9e52bcce3f1e3a1487377fbc -- \
  apps/infra/mdeploy/runner-codex apps/infra/mdeploy/runner-opencode src/boxlite/src/agents/home.sh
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

export PYTHONPATH="$PWD/apps/e2e"
export BOXLITE_E2E_DUAL_RUNNER=1
export BOXLITE_E2E_RUNNER_LOG="$PWD/$state/logs/runner.log"
.venv-e2e/bin/python -m pytest apps/e2e/cases/test_checkpoints.py -vs --tb=short \
  --timeout=300 -o timeout_func_only=true --junitxml="$state/agent-lifecycle.xml"
.venv-e2e/bin/python -c 'from dual_runner import REPORT, verify_report; verify_report(REPORT)'
