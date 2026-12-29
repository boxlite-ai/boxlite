#!/usr/bin/env bash
# Run a bridge build, test, or vet against the same patched versions.
set -euo pipefail

case "${1:-}" in
  build|test|vet) operation=$1; shift ;;
  *) printf 'usage: %s {build|test|vet} [go arguments...]\n' "$0" >&2; exit 2 ;;
esac

bridge_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
cd -- "$bridge_dir"
workspace=$(mktemp -d "${TMPDIR:-/tmp}/boxlite-gvproxy.XXXXXXXX")
trap 'rm -rf -- "$workspace"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
workspace=$(cd -- "$workspace" && pwd -P)
export GOWORK=off
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_COMMON_DIR

modfile=
if [[ ! -d vendor ]]; then
  modfile="$workspace/bridge.mod"
  cp go.mod "$modfile"
  cp go.sum "$workspace/bridge.sum"
fi

# The vendor tree already has the rest of the required files. The Go overlay
# swaps only the patched sources and leaves both the vendor tree and cwd intact.
prepare_dependency() {
  local module=$1 version=$2 patch=$3
  shift 3
  local staged="$workspace/upstream/$module" actual source file
  local version_format='{{.Version}}{{if .Replace}} (replaced){{end}}'
  if [[ -z $modfile ]]; then
    actual=$(go list -mod=vendor -m -f "$version_format" "$module")
  else
    actual=$(go list -mod=readonly "-modfile=$modfile" -m -f "$version_format" "$module")
  fi
  if [[ $actual != "$version" ]]; then
    printf 'gvproxy patch %s requires %s at %s, found %s\n' "$patch" "$module" "$version" "$actual" >&2
    return 1
  fi

  if [[ -z $modfile ]]; then
    for file in "$@"; do
      source="vendor/$module/$file"
      mkdir -p "$staged/${file%/*}"
      cp "$source" "$staged/$file"
      chmod u+w "$staged/$file"
    done
  else
    go mod download "-modfile=$modfile" "$module@$version"
    source=$(go list -mod=readonly "-modfile=$modfile" -m -f '{{.Dir}}' "$module")
    mkdir -p "${staged%/*}"
    cp -R "$source" "$staged"
    chmod -R u+w "$staged"
  fi
  GIT_CEILING_DIRECTORIES="$workspace" git -C "$staged" apply -- "$bridge_dir/patches/$patch"

  if [[ -n $modfile ]]; then
    go mod edit "-modfile=$modfile" "-replace=$module@$version=$staged"
  fi
}

prepare_dependency gvisor.dev/gvisor v0.0.0-20240916094835-a174eb65023f \
  gvisor-packet-owner.patch pkg/tcpip/network/ipv4/ipv4.go pkg/tcpip/network/ipv6/ipv6.go \
  pkg/tcpip/transport/tcp/endpoint.go pkg/tcpip/adapters/gonet/gonet.go \
  pkg/tcpip/stack/stack.go pkg/tcpip/stack/iptables.go
prepare_dependency github.com/containers/gvisor-tap-vsock v0.8.7 \
  ../gvisor-tap-vsock.patch pkg/services/dns/dns.go pkg/services/forwarder/ports.go \
  pkg/services/forwarder/udp.go pkg/services/forwarder/udp_proxy.go pkg/tcpproxy/tcpproxy.go \
  pkg/tap/link.go pkg/tap/switch.go pkg/types/configuration.go \
  pkg/virtualnetwork/services.go pkg/virtualnetwork/virtualnetwork.go

if [[ -z $modfile ]]; then
  host_os=$(go env GOHOSTOS)
  host_arch=$(go env GOHOSTARCH)
  GOOS="$host_os" GOARCH="$host_arch" CGO_ENABLED=0 GOFLAGS= go run -mod=vendor write-vendor-overlay.go \
    "$bridge_dir/vendor" "$workspace/upstream" > "$workspace/vendor-overlay.json"
  go "$operation" -mod=vendor "-overlay=$workspace/vendor-overlay.json" "$@"
else
  go "$operation" -mod=readonly "-modfile=$modfile" "$@"
fi
