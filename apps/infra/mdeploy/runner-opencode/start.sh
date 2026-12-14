#!/bin/sh
set -eu
. "${0%/*}/common.sh"
exec "$dir/opencode" service start 2>&1
