#!/usr/bin/env bash
# Run a command without the git variables a hook exports, so test fixtures that
# spawn git keep their own directory as the repository.
set -euo pipefail

if [[ $# == 0 ]]; then
    echo 'Usage: without-git-env.sh COMMAND [ARG...]' >&2
    exit 2
fi

hook_variables="$(env | cut -d= -f1 | grep '^GIT_' || true)"
for name in $hook_variables; do
    unset "$name"
done
exec "$@"
