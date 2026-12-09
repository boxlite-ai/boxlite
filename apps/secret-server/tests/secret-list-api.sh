#!/usr/bin/env bash
set -euo pipefail

# Supply a fresh disposable database: startup binds its encrypted canary to this run's key.
: "${SECRET_TEST_DATABASE_URL:?set SECRET_TEST_DATABASE_URL to a fresh PostgreSQL database}"
cd "$(dirname "$0")/../../.."
umask 077
work=$(mktemp -d)
pid=''
cleanup() {
  if [[ -n "$pid" ]]; then
    kill "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
  fi
  rm -rf -- "$work"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

(cd apps/secret-server && GOWORK=off go build -o "$work/secret-server" ./cmd/secret-server)
token=$(openssl rand -hex 32)
key=$(openssl rand -base64 32)
port=${SECRET_LIST_TEST_PORT:-18785}
export SECRET_SERVER_URL="http://127.0.0.1:$port" SECRET_SERVER_DEV_TOKEN="$token"
ENVIRONMENT=local SECRET_SERVER_ROLE=write SECRET_SERVER_AUTH_MODE=dev PORT="$port" \
  DATABASE_URL="$SECRET_TEST_DATABASE_URL" SECRET_MASTER_KEY_ID=env:test SECRET_MASTER_KEY_BASE64="$key" \
  "$work/secret-server" &
pid=$!
deadline=$((SECONDS + 60))
until curl --fail --silent --max-time 1 "$SECRET_SERVER_URL/ready" >/dev/null; do
  if ! kill -0 "$pid" 2>/dev/null || (( SECONDS >= deadline )); then
    echo 'Secret Server exited or failed to become ready within 60 seconds' >&2
    exit 1
  fi
  sleep 1
done

cd apps
yarn nx run api:test --skip-nx-cache --runInBand --testPathPatterns=boxlite-secret.controller.spec \
  --verbose --json --outputFile="$work/jest.json"
jq -er --arg metadata "lists stored routing metadata through the public API for only the caller’s organization secrets" \
  --arg pagination 'returns all 101 organization secrets in default pages of 100 and 1' '
  [.testResults[].assertionResults[]] as $tests |
  ($metadata, $pagination) as $name |
  [$tests[] | select(.title == $name) | .status] |
  if . == ["passed"] then "PASS " + $name else error("Required test did not pass: " + $name) end
' "$work/jest.json"
