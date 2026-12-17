#!/bin/sh
set -eu
# shellcheck source=common.sh
. "${0%/*}/common.sh"
[ -s "$token" ] && [ ! -L "$pidfile" ] || exit 1
nohup "$dir/bin/codex" app-server --listen ws://0.0.0.0:47098 \
  --ws-auth capability-token --ws-token-file "$token" </dev/null >/dev/null 2>&1 &
child=$!
printf '%s\n' "$child" >"$pidfile"
attempt=0
while [ "$attempt" -lt 12 ]; do
  kill -0 "$child" 2>/dev/null || exit 1
  if ready && running; then
    printf 'live\n'
    exit 0
  fi
  attempt=$((attempt + 1))
  sleep 1
done
exit 1
