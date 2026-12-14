#!/bin/sh
# Check the environment inherited by the SDK's independent shell.
check_service_env() {
  [ -n "${HOME:-}" ] || [ -n "${XDG_STATE_HOME:-}" ] || return 78
  [ -x "$1/opencode" ] && [ "$(command -v opencode)" = "$1/opencode" ] || return 78
}
