#!/bin/sh
set -eu
. "${0%/*}/common.sh"
remote="$("$dir/opencode" service get remote)"
if [ "$remote" != false ]; then echo remote; exit 0; fi
record="${XDG_STATE_HOME:-$HOME/.local/state}/opencode/service.json"
pid=""
url=""
if [ -f "$record" ]; then
  pid="$(sed -n 's/.*"pid":\([0-9][0-9]*\).*/\1/p' "$record")"
  url="$(sed -n 's/.*"url":"\([^"]*\)".*/\1/p' "$record")"
fi
running=""
if [ -n "$pid" ] && [ -r "/proc/$pid/cmdline" ]; then
  case "$(tr '\0' ' ' <"/proc/$pid/cmdline" 2>/dev/null)" in
    *opencode*" serve "*--service*) running=1 ;;
  esac
fi
if [ -n "$running" ]; then
  if [ "$url" != "http://0.0.0.0:$1" ]; then echo "foreign $url"; exit 0; fi
  echo live
else
  rm -f "$record"
  [ "$("$dir/opencode" service get hostname)" = 0.0.0.0 ] || "$dir/opencode" service set hostname 0.0.0.0
  [ "$("$dir/opencode" service get port)" = "$1" ] || "$dir/opencode" service set port "$1"
  echo stopped
fi
"$dir/opencode" service get password
