#!/bin/sh
set -eu
# shellcheck source=common.sh
. "${0%/*}/common.sh"
[ "$(uname -s)/$(uname -m)" = Linux/x86_64 ]
command -v curl >/dev/null || [ -x "$dir/busybox" ]
for helper in cat ln od tr nohup readlink sleep; do
  command -v "$helper" >/dev/null
done
[ ! -L "$runtime" ] || exit 1
mkdir -p "$CODEX_HOME" "$runtime"
chmod 700 "$runtime"
[ -w "$CODEX_HOME" ] && [ ! -L "$token" ] && [ ! -L "$pidfile" ] || exit 1
[ -x "$dir/bin/codex" ] || exit 1
# The SDK reads this path. Only the link travels with a disk checkpoint.
sdk_token=$CODEX_HOME/boxlite.token
if [ -L "$sdk_token" ]; then
  [ "$(readlink "$sdk_token")" = "$token" ] || exit 1
else
  if [ -e "$sdk_token" ]; then
    # Only replace a legacy service token (32 random bytes in hex plus LF).
    [ -f "$sdk_token" ] && [ "$(wc -c < "$sdk_token")" -eq 65 ] || exit 1
    IFS= read -r legacy < "$sdk_token" || exit 1
    [ "${#legacy}" -eq 64 ] || exit 1
    case "$legacy" in *[!0123456789abcdef]*) exit 1 ;; esac
    unset legacy
    if ready; then exit 1; fi
    ln -sfn "$token" "$sdk_token"
  else
    ln -s "$token" "$sdk_token"
  fi
fi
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
