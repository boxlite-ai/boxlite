#!/usr/bin/env bash
# Run each standalone program against isolated local and REST runtimes.
set -euo pipefail

root=$(mktemp -d /tmp/boxlite-programs-XXXXXX)
server=
cleanup() {
  if [[ -n $server ]]; then
    kill -INT "$server" 2>/dev/null || true
    wait "$server" || true
  fi
  rm -rf "$root"
}
trap cleanup EXIT

export BOXLITE_HOME="$root/local"
# macOS strips DYLD_LIBRARY_PATH when launching the system Bash.
if [[ $OSTYPE == darwin* ]]; then
  export DYLD_LIBRARY_PATH="$LIBRARY_PATH"
fi
unset BOXLITE_REST_URL BOXLITE_REST_API_KEY BOXLITE_SERVE_API_KEY
export NO_PROXY=127.0.0.1 no_proxy=127.0.0.1
run_example() {
  echo "Running $1"
  blood build "examples.$1.main" -o "$root/$1"
  "$root/$1"
}

run_example run_simplebox
run_example set_cmd_and_user
run_example copy_files
run_example run_codebox

: >"$root/server.log"
BOXLITE_HOME="$root/server" "$1" serve --host 127.0.0.1 --port 0 >"$root/server.log" 2>&1 &
server=$!
for ((attempt = 0; attempt < 150; attempt++)); do
  if [[ $(<"$root/server.log") =~ listening\ on\ (http://127\.0\.0\.1:[0-9]+) ]]; then
    export BOXLITE_REST_URL="${BASH_REMATCH[1]}"
    break
  fi
  kill -0 "$server" 2>/dev/null || break
  sleep 0.1
done
if [[ -z ${BOXLITE_REST_URL:-} ]]; then
  cat "$root/server.log" >&2
  exit 1
fi
run_example run_commands
run_example configure_boxes
run_example rest_copy_files
