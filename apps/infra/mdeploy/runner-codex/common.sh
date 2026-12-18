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
token=$CODEX_HOME/boxlite.token
pidfile=$CODEX_HOME/boxlite.pid

ready() {
  curl --noproxy '*' -fsS --max-time 1 http://127.0.0.1:47098/readyz >/dev/null 2>&1
}

running() {
  [ -f "$pidfile" ] || return 1
  pid=$(cat "$pidfile")
  case "$pid" in
    ''|*[!0-9]*) return 1 ;;
  esac
  kill -0 "$pid" 2>/dev/null && [ "$(readlink "/proc/$pid/exe")" = "$dir/bin/codex" ]
}
