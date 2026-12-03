// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI

/** OS Config writes the live GCE ID admitted by the serving fetch revision. */
export const SECRET_FETCH_INSTANCE_ID = 'BOXLITE_SECRET_FETCH_INSTANCE_ID'

const readInstanceId =
  'curl -fsS --max-time 5 -H "Metadata-Flavor: Google" http://metadata.google.internal/computeMetadata/v1/instance/id'

/** A stale OS policy or unit environment must not admit a same-name replacement VM. */
export const checkSecretFetchEnrollment = `if [[ -z "$SECRET_SERVER_URL" || -z "$${SECRET_FETCH_INSTANCE_ID}" ]] ||
   ! live_id="$(${readInstanceId})" || [[ "$live_id" != "$${SECRET_FETCH_INSTANCE_ID}" ]]; then
  echo "Waiting for this GCE instance's Secret Server enrollment" >&2
  exit 1
fi`

export function enrolledInstanceEnvironment(ids: readonly string[]): string {
  if (!ids.length || ids.some((id) => !/^[1-9][0-9]{0,19}$/.test(id))) {
    throw new Error('Expected decimal GCE instance IDs from the Secret Server registry')
  }
  return `live_id="$(${readInstanceId})"
case "$live_id" in
  ${ids.join('|')}) UNIT_ENV_EXPECTED+=("${SECRET_FETCH_INSTANCE_ID}=$live_id") ;;
  *) echo "This GCE instance is missing from the Secret Server registry" >&2; exit 1 ;;
esac`
}
