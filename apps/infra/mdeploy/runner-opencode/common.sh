#!/bin/sh
dir=${0%/*}
export PATH="$dir:${PATH:-}"
if [ -z "${HOME:-}" ]; then
  if uid=$(id -u 2>/dev/null) && [ -r /etc/passwd ]; then
    while IFS=: read -r name password account_uid gid gecos home shell; do
      [ "$account_uid" = "$uid" ] || continue
      case "$home" in /*) export HOME="$home" ;; esac
      break
    done </etc/passwd
  fi
  if [ -z "${HOME:-}" ] && [ -z "${XDG_STATE_HOME:-}" ]; then
    printf '%s\n' missing-home
    exit 78
  fi
fi
