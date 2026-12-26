#!/bin/sh
# Sourced by both launch stages. Keep state off the shared read-only release.
set -eu
umask 077
dir=${0%/*}
export CODEX_HOME=${CODEX_HOME:-${HOME:?missing HOME}/.codex}
case "$CODEX_HOME" in
  /*) ;;
  *) exit 1 ;;
esac
# /dev/shm is a fresh tmpfs on each boot, outside the captured disk.
runtime=/dev/shm/boxlite-codex
token=$runtime/boxlite.token
pidfile=$runtime/boxlite.pid

ready() {
  if command -v curl >/dev/null; then
    curl --noproxy '*' -fsS --max-time 1 http://127.0.0.1:47098/readyz >/dev/null 2>&1
  else
    # Keep the probe on loopback even if a foreign listener redirects it.
    # Keep stdin open for the probe window. An early EOF makes nc
    # half-close the socket before the app-server can send its response.
    { printf 'GET /readyz HTTP/1.0\r\nHost: 127.0.0.1:47098\r\n\r\n'; sleep 1; } |
      "$dir/busybox" nc -n -w 1 127.0.0.1 47098 2>/dev/null |
      (read -r protocol status _ &&
        { [ "$protocol" = HTTP/1.1 ] || [ "$protocol" = HTTP/1.0 ]; } &&
        [ "$status" = 200 ])
  fi
}

running() {
  [ -f "$pidfile" ] || return 1
  pid=$(cat "$pidfile")
  case "$pid" in
    ''|*[!0-9]*) return 1 ;;
  esac
  kill -0 "$pid" 2>/dev/null && [ "$(readlink "/proc/$pid/exe")" = "$dir/bin/codex" ]
}
