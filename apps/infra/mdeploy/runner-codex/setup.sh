#!/bin/sh
set -eu
# shellcheck source=common.sh
. "${0%/*}/common.sh"
[ "$(uname -s)/$(uname -m)" = Linux/x86_64 ]
command -v curl >/dev/null || [ -x "$dir/busybox" ]
for helper in cat od tr nohup readlink sleep; do
  command -v "$helper" >/dev/null
done
[ ! -L "$runtime" ] || exit 1
mkdir -p "$CODEX_HOME" "$runtime"
chmod 700 "$runtime"
[ -w "$CODEX_HOME" ] && [ ! -L "$token" ] && [ ! -L "$pidfile" ] || exit 1
[ -x "$dir/bin/codex" ] || exit 1
if running; then
  [ -s "$token" ] && ready || exit 1
  printf 'live\n'
  exit 0
fi
# A service without our pid file is never adopted or terminated.
if ready; then exit 1; fi
if [ ! -e "$token" ]; then
  value=$(od -An -N32 -tx1 /dev/urandom | tr -d ' \n')
  [ "${#value}" -eq 64 ]
  (set -C; printf '%s\n' "$value" >"$token")
fi
[ -f "$token" ] && [ -s "$token" ] || exit 1
chmod 600 "$token"
printf 'stopped\n'
