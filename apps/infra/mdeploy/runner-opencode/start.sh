#!/bin/sh
set -eu
dir=${0%/*}
# shellcheck source=common.sh
. "$dir/common.sh"
check_service_env "$dir"
exec "$dir/opencode" service start 2>&1
