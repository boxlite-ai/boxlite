#!/bin/bash
# Operator-only, existing personal login and existing SSH key. No IAM or deployment changes.
set +x
set -euo pipefail
umask 077
unset KUBECONFIG

export PATH="$PATH:/opt/homebrew/share/google-cloud-sdk/bin"
: "${CP_ULTRA_PROJECT:?}" "${ZONE:?}" "${HOST_KEY:?}"
[[ "$ZONE" =~ ^us-east5-[abc]$ ]]
for cmd in gcloud gke-gcloud-auth-plugin kubectl ssh jq ssh-keygen nc; do command -v "$cmd" >/dev/null || { echo "Missing $cmd"; exit 1; }; done
read -rp 'Create Trace ID > ' tid
[[ "$tid" =~ ^[0-9a-f]{32}$ ]] || exit 1
cfg=$(gcloud config list --format='json(core.account,core.project,auth,api_endpoint_overrides)' --quiet)
who=$(jq -er --arg p "$CP_ULTRA_PROJECT" 'select(.core.project==$p and ([.auth[]?,.api_endpoint_overrides[]?]|map(select(.))|length)==0) | .core.account | select(contains("@") and (endswith("gserviceaccount.com")|not))' <<<"$cfg")
flags=(--project="$CP_ULTRA_PROJECT" --account="$who" --quiet)
vm=$(gcloud compute instances describe ultra-management --zone="$ZONE" "${flags[@]}" --format='value(id)')
[[ "$vm" =~ ^[1-9][0-9]+$ ]]
known="$HOME/.ssh/google_compute_known_hosts"
actual=$(ssh-keygen -F "compute.$vm" -f "$known" | awk '$2=="ssh-ed25519"' | ssh-keygen -lf - | awk '{print $2}')
[[ "$actual" == "$HOST_KEY" ]] || { echo 'Verify ED25519 host key in 01'; exit 1; }
login=$(gcloud compute os-login describe-profile "${flags[@]}" --format='json(posixAccounts)' | jq -er '.posixAccounts[] | select(.primary and .operatingSystemType!="WINDOWS") | .username')
[[ "$login" =~ ^[a-zA-Z0-9_][a-zA-Z0-9_-]*$ ]]
tmp=$(mktemp -d)
pid=
cleanup() {
  if [[ -n "${pid:-}" ]]; then kill "$pid" 2>/dev/null || true; wait "$pid" 2>/dev/null || true; fi
  rm -rf -- "${tmp:?}"
}
trap cleanup EXIT
trap 'exit 1' INT TERM
export KUBECONFIG="$tmp/config"
gcloud container clusters get-credentials ultra --region=us-east5 --internal-ip "${flags[@]}"
ctx="gke_${CP_ULTRA_PROJECT}_us-east5_ultra"
[[ "$(kubectl config current-context)" == "$ctx" ]]
ep=$(kubectl config view --minify -o jsonpath='{.clusters[0].cluster.server}')
[[ "$ep" =~ ^https://(10\.|172\.(1[6-9]|2[0-9]|3[01])\.|192\.168\.)[0-9.]+$ ]]
ip=${ep#https://}
port=${CK_TUNNEL_PORT:-19443}
[[ "$port" =~ ^[1-5][0-9]{4}$ ]]
printf -v proxy '%q ' gcloud compute start-iap-tunnel ultra-management 22 --listen-on-stdin --zone="$ZONE" "${flags[@]}" --verbosity=error
ssh -F /dev/null -NT -o BatchMode=yes -o StrictHostKeyChecking=yes -o ForwardAgent=no \
  -o HostKeyAlgorithms=ssh-ed25519 -o HostKeyAlias="compute.$vm" -o UserKnownHostsFile="$known" \
  -o IdentitiesOnly=yes -i "$HOME/.ssh/google_compute_engine" -o ProxyCommand="$proxy" \
  -o ExitOnForwardFailure=yes -L "127.0.0.1:$port:$ip:443" "$login@ultra-management" &
pid=$!
for i in {1..100}; do
  kill -0 "$pid" || exit 1
  nc -z 127.0.0.1 "$port" 2>/dev/null && break
  sleep 0.2
done
kill -0 "$pid"
k=(kubectl --cache-dir="$tmp/cache" --context="$ctx" -n ultra --request-timeout=30s --server="https://127.0.0.1:$port" --tls-server-name="$ip")
"${k[@]}" get pod clickhouse-0 -o name >&2
"${k[@]}" auth can-i create pods/clickhouse-0 --subresource=exec >&2 || { echo "Missing exec on ultra/clickhouse-0. Stop and use an authorized reader." >&2; exit 1; }
"${k[@]}" exec clickhouse-0 -c clickhouse -- \
  clickhouse-client --readonly=1 --max_execution_time=10 --param_tid="$tid" --query "
  SELECT ServiceName, SpanName, SpanId, ParentSpanId, round(Duration / 1000000, 3) AS elapsed_ms, StatusCode
  FROM otel.otel_traces
  WHERE Timestamp >= now() - INTERVAL 7 DAY
    AND TraceId = {tid:String} AND ServiceName IN ('cp-api','cp-runner')
  ORDER BY Timestamp, SpanId LIMIT 300 FORMAT TSVWithNames"
