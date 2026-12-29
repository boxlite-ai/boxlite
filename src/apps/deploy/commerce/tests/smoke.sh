#!/usr/bin/env bash
# On a disposable Linux guest, confine the services to one network namespace.
set -euo pipefail
cd "$(dirname "$0")"
umask 077
unset DOCKER_CONTEXT DOCKER_TLS_VERIFY DOCKER_CERT_PATH
export DOCKER_HOST=unix:///var/run/docker.sock
[[ $(uname -s) == Linux && $EUID != 0 ]]
pg=$(docker run --pull=never --network=none --rm -d --tmpfs /var/lib/postgresql/data -e POSTGRES_HOST_AUTH_METHOD=trust postgres:16.9-alpine)
cache=
trap 'if [ -n "$cache" ]; then docker stop -t 2 "$cache" >/dev/null || true; fi; docker stop -t 3 "$pg" >/dev/null' EXIT
cache=$(docker run --pull=never --rm --network=container:"$pg" -d valkey/valkey:9.1.0 valkey-server --bind 127.0.0.1 --save "")
for _ in $(seq 1 35); do
  if docker exec "$pg" pg_isready -U postgres -h 127.0.0.1 >/dev/null 2>&1; then break;fi
  sleep 0.2
done
docker exec -i "$pg" psql -XqAt -U postgres -v ON_ERROR_STOP=1 <db.sql >/dev/null
docker exec "$cache" valkey-cli HSET bl:v1:ultra:regions meta '{"config_version":1,"min_instances":0,"max_instances":4,"region_order":["us-east5"]}' us-east5 '{"region_id":"us-east5","allow_create":true,"allow_scale_out":false,"min_instances":0,"max_instances":4,"policy_version":1,"zones":["us-east5-a"],"machine_types":["n4-standard-32"]}' >/dev/null
python3 -IB smoke.py fixtures > seed.sql
docker exec -i "$pg" psql -XqAt -U postgres -v ON_ERROR_STOP=1 <seed.sql >/dev/null
pid=$(docker inspect -f '{{.State.Pid}}' "$pg")
sudo nsenter -t "$pid" -n unshare -m --propagation private /bin/bash -c '
  set -eu
  mount -t tmpfs -o size=8m tmpfs /mnt
  temp=$(mktemp -d /mnt/smoke.XXXXXX)
  mkdir "$temp/overlay" "$temp/work"
  mount -t overlay overlay -o lowerdir=/etc,upperdir="$temp/overlay",workdir="$temp/work" /etc
  mkdir -p /etc/boxlite/tls
  mount --bind "$PWD/tls" /etc/boxlite/tls
  exec runuser -u "$1" -- env QEMU_LD_PREFIX="$2" python3 -IB smoke.py check
' _ "$(id -un)" "${QEMU_LD_PREFIX:-/}"
observed=$(docker exec "$pg" psql -XqAt -U postgres -v ON_ERROR_STOP=1 -c 'SELECT count(*) FROM usage_outbox WHERE delivered_at IS NOT NULL; SELECT cardinality(negative_orgs) FROM commerce_task WHERE task=$$balances$$;')
[[ "$observed" == $'1\n0' ]]
echo "PASS one usage row acknowledged, balance cleared, allocation snapshot received"
