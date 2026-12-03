// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI

/** OS Config writes the live GCE ID admitted by the serving fetch revision. */
export const SECRET_FETCH_INSTANCE_ID = 'BOXLITE_SECRET_FETCH_INSTANCE_ID'
export const ENROLLED_RUNNER_POLICY = 'runner-enrolled-binary'

const readInstanceId =
  'curl -fsS --max-time 5 -H "Metadata-Flavor: Google" http://metadata.google.internal/computeMetadata/v1/instance/id'

/** A stale OS policy or unit environment must not admit a same-name replacement VM. */
export const checkSecretFetchEnrollment = `if [[ -z "$SECRET_SERVER_URL" || -z "$${SECRET_FETCH_INSTANCE_ID}" ]] ||
   ! live_id="$(${readInstanceId})" || [[ "$live_id" != "$${SECRET_FETCH_INSTANCE_ID}" ]]; then
  echo "Waiting for this GCE instance's Secret Server enrollment" >&2
  exit 1
fi`

export function enrolledInstanceEnvironment(ids: readonly string[], url: string): string {
  if (!ids.length || ids.some((id) => !/^[1-9][0-9]{0,19}$/.test(id))) {
    throw new Error('Expected decimal GCE instance IDs from the Secret Server registry')
  }
  return `live_id="$(${readInstanceId})"
case "$live_id" in
  ${ids.join('|')}) ;;
  *) echo "This GCE instance is missing from the Secret Server registry" >&2; exit 1 ;;
esac
FETCH_FILE="$(dirname "$UNIT_ENV_FILE")/secret-fetch.env"
DROPIN_DIR="\${BOXLITE_RUNNER_UNIT_DIR:-/etc/systemd/system/boxlite-runner.service.d}"
FETCH_DROPIN="$DROPIN_DIR/50-secret-fetch.conf"
FETCH_URL_LINE='SECRET_SERVER_URL=${url}'
printf -v FETCH_SETTINGS '%s\\n%s' "$FETCH_URL_LINE" "${SECRET_FETCH_INSTANCE_ID}=$live_id"
printf -v FETCH_UNIT '[Service]\\nEnvironmentFile=%s' "$FETCH_FILE"

enrollment_matches() {
  [ -f "$FETCH_FILE" ] && [ "$(cat "$FETCH_FILE")" = "$FETCH_SETTINGS" ] &&
    [ -f "$FETCH_DROPIN" ] && [ "$(cat "$FETCH_DROPIN")" = "$FETCH_UNIT" ]
}

running_with_fetch_url() {
  local pid setting
  systemctl is-active --quiet boxlite-runner || return 1
  pid="$(systemctl show --property=MainPID --value boxlite-runner)" || return 1
  [[ "$pid" =~ ^[1-9][0-9]*$ ]] || return 1
  # A startup wrapper may have a PID while still waiting for enrollment.
  [[ "$(readlink "/proc/$pid/exe")" = /usr/local/bin/boxlite-runner ]] || return 1
  while IFS= read -r -d '' setting; do
    [[ "$setting" != "$FETCH_URL_LINE" ]] || return 0
  done < "/proc/$pid/environ"
  return 1
}

install_enrollment() {
  mkdir -p -m 0750 "$(dirname "$FETCH_FILE")"
  mkdir -p -m 0755 "$DROPIN_DIR"
  if [[ ! -e "$FETCH_FILE.pending" ]]; then printf 'reload\\n' > "$FETCH_FILE.pending"; fi
  local tmp
  tmp="$(mktemp "$FETCH_FILE.XXXXXX")"
  printf '%s\\n' "$FETCH_SETTINGS" > "$tmp"
  mv -f "$tmp" "$FETCH_FILE"
  tmp="$(mktemp "$FETCH_DROPIN.XXXXXX")"
  printf '%s\\n' "$FETCH_UNIT" > "$tmp"
  chmod 0644 "$tmp"
  mv -f "$tmp" "$FETCH_DROPIN"
  systemctl daemon-reload
}`
}
