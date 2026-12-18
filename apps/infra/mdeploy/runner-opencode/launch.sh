#!/bin/sh
set -eu
dir=${0%/*}
if [ -x /lib/ld-musl-x86_64.so.1 ]; then
  export LD_LIBRARY_PATH="$dir${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
  exec "$dir/opencode-musl" "$@"
fi
if [ -x /lib64/ld-linux-x86-64.so.2 ]; then
  exec "$dir/opencode-glibc" "$@"
fi
echo "OpenCode requires a Linux x86_64 glibc or musl loader" >&2
exit 78
