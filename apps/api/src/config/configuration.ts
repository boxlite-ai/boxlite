/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { legalConfig } from './legal-config'
import { turnstileConfig } from './turnstile-config'
import { parseFilestoreInstances } from './filestore-instances'
import { checkpointConfig } from './checkpoint-config'
import { customDomainConfig } from './custom-domain-config'
import { secretServerConfig } from './secret-server-config'
import { cloudAppConfig } from './cloud-app-config'
import {
  DEFAULT_MAX_NET_ACTIVE_CONNECTIONS_PER_BOX,
  DEFAULT_MAX_NET_BURST_BYTES_PER_BOX,
  DEFAULT_MAX_NET_CPS_BURST_PER_BOX,
  DEFAULT_MAX_NET_NEW_CPS_PER_BOX,
  DEFAULT_MAX_NET_RX_KBPS_PER_BOX,
  DEFAULT_MAX_NET_RX_PPS_PER_BOX,
  DEFAULT_MAX_NET_TX_KBPS_PER_BOX,
  DEFAULT_MAX_NET_TX_PPS_PER_BOX,
  MAX_NETWORK_PPS,
  MAX_SAFE_NETWORK_RATE_LIMIT,
} from '../box/services/per-box-limits'

/**
 * A whole number at least 1, or a hard failure.
 *
 * `parseInt` is not usable for a setting that must be right: it reads "1e9" as
 * 1 and a typo as NaN, and both spellings look deliberate in an env file. A
 * retry budget of NaN never compares true, so nothing would ever stop retrying;
 * a budget of 1 gives up on the first blip. Refusing at boot is the only point
 * where either is still visible.
 */
function requiredCount(value: string | undefined, fallback: number, name: string): number {
  const raw = value?.trim()
  if (!raw) {
    return fallback
  }
  if (!/^\d+$/.test(raw)) {
    throw new Error(`${name} must be a whole number, got "${value}"`)
  }
  const parsed = Number(raw)
  if (!Number.isSafeInteger(parsed) || parsed < 1) {
    throw new Error(`${name} must be a whole number of at least 1, got "${value}"`)
  }
  return parsed
}

function databaseAcquisitionTimeout(): number {
  const name = 'DB_POOL_CONNECTION_TIMEOUT_MS'
  const timeout = requiredCount(process.env[name], 5000, name)
  if (timeout > 2_147_483_647) throw new Error(`${name} exceeds the Node.js timer limit`)
  return timeout
}

/**
 * Like `requiredCount` but for knobs that may legitimately stay unset, and
 * whose unset state must stay distinguishable from a configured value. Zero is
 * a valid setting for the floor (no retained idle connections) and for the
 * idle timeout (pg-pool arms its idle-eviction timer only for a positive
 * timeout, so zero leaves idle clients connected).
 */
function optionalCount(value: string | undefined, name: string, minimum: number): number | undefined {
  const raw = value?.trim()
  if (!raw) {
    return undefined
  }
  if (!/^\d+$/.test(raw)) {
    throw new Error(`${name} must be a whole number, got "${value}"`)
  }
  const parsed = Number(raw)
  if (!Number.isSafeInteger(parsed) || parsed < minimum) {
    throw new Error(`${name} must be a whole number of at least ${minimum}, got "${value}"`)
  }
  return parsed
}

function redisPingInterval(): number {
  const name = 'REDIS_PING_INTERVAL_MS'
  const interval = optionalCount(process.env[name], name, 0) ?? 0
  if (interval > 2_147_483_647) throw new Error(`${name} exceeds the Node.js timer limit`)
  return interval
}

function databasePool(): {
  max: number
  min: number
  idleTimeoutMillis: number
  warmup: { enabled: boolean }
} {
  const max = optionalCount(process.env.DB_POOL_MAX, 'DB_POOL_MAX', 1)
  // The floor stays 0 unless a deployment opts in: stages on small tiers
  // (a 25-50 connection default) cannot afford an accidental 20-connection
  // floor, and pg's own ceiling default is 10. Sized stages raise both knobs
  // through their stage store (for example DB_POOL_MIN=20, DB_POOL_MAX=25).
  const min = optionalCount(process.env.DB_POOL_MIN, 'DB_POOL_MIN', 0) ?? 0
  const effectiveMax = max ?? Math.max(10, min)
  const idleTimeoutMillis = optionalCount(process.env.DB_POOL_IDLE_TIMEOUT_MS, 'DB_POOL_IDLE_TIMEOUT_MS', 0) ?? 30_000
  // The idle timeout parks clients on a setTimeout, and Node clamps delays
  // past the 32-bit timer limit down to 1ms — a huge configured timeout would
  // evict immediately instead of never, so fail the boot like the acquisition
  // timeout above does.
  if (idleTimeoutMillis > 2_147_483_647) {
    throw new Error('DB_POOL_IDLE_TIMEOUT_MS exceeds the Node.js timer limit')
  }
  const enabled = process.env.DB_POOL_AGGRESSIVE_WARMUP_ENABLED !== 'false'
  return {
    max: effectiveMax,
    // pg-pool evicts an idle client only while the pool holds more than the
    // floor, so a floor at the ceiling is what keeps every connection open.
    min: enabled ? effectiveMax : Math.min(min, effectiveMax),
    idleTimeoutMillis,
    warmup: { enabled },
  }
}

export type DatabasePoolSettings = ReturnType<typeof databasePool>

function organizationInvitationTtlSeconds(): number {
  const name = 'ORGANIZATION_INVITATION_TTL_SECONDS'
  const seconds = requiredCount(process.env[name], 604800, name)
  if (Number.isNaN(new Date(Date.now() + seconds * 1000).getTime())) {
    throw new Error(`${name} must produce a valid expiration date`)
  }
  return seconds
}

/**
 * How long a claimed usage-export batch stays invisible to other publishers,
 * and the TTL of the lock the publish cycle holds.
 *
 * Lives here rather than beside the publisher so the timeout validation below
 * can enforce the one relationship between them that has to hold.
 */
export const USAGE_EXPORT_VISIBILITY_TIMEOUT_MS = 60_000

/**
 * An absolute http(s) URL with no query or fragment, or a hard failure.
 *
 * The caller appends its own path to whatever comes back, so `…/api?x=1` would
 * produce `…/api?x=1/internal/usage-events`, which reaches nothing. Such a
 * value is rejected rather than stripped, because stripping it would deliver
 * somewhere other than the configured destination. Rejecting it is also what
 * keeps the trailing-slash trim below honest: on a raw string that trim would
 * otherwise eat a slash inside a query value.
 *
 * The delimiters are looked for in the raw string rather than in `parsed.search`
 * and `parsed.hash`, which are both empty for a bare `?` or `#`. Asking the
 * parsed value would answer "no query" while the delimiter sits in the string
 * this returns, and `…/api?` would go out as `…/api?/internal/usage-events`.
 *
 * Only the trailing slash is normalized. Returning `origin + pathname` instead
 * would look equivalent and quietly drop userinfo, drop an explicit port and
 * lowercase the host — and axios builds Basic auth from userinfo and then
 * deletes the Authorization header, so dropping it would change which
 * credential the publisher sends.
 *
 * The offending value is deliberately not echoed: a URL is the one setting that
 * can carry credentials in its userinfo, and a boot log is the wrong place to
 * put them. The variable name is enough to find it.
 */
function requiredHttpUrl(value: string, name: string): string {
  let parsed: URL
  try {
    parsed = new URL(value)
  } catch {
    throw new Error(`${name} must be an absolute http(s) URL`)
  }
  if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:') {
    throw new Error(`${name} must use http or https`)
  }
  if (value.includes('?') || value.includes('#')) {
    throw new Error(`${name} must not carry a query or fragment`)
  }
  return value.replace(/\/+$/, '')
}

/**
 * Validate the authenticated Commerce read surface when it is enabled.
 *
 * Unlike usage export, the presence of BILLING_API_URL itself enables these
 * reads. A bad URL or missing shared token must therefore fail at startup,
 * before an authenticated request uses them.
 */
function billingApiUrlConfig(env: NodeJS.ProcessEnv = process.env): string | undefined {
  const rawUrl = env.BILLING_API_URL?.trim()
  if (!rawUrl) {
    return undefined
  }
  if (!env.USAGE_EXPORT_TOKEN?.trim()) {
    throw new Error('USAGE_EXPORT_TOKEN is required when BILLING_API_URL is set')
  }

  const url = requiredHttpUrl(rawUrl, 'BILLING_API_URL')
  const parsed = new URL(url)
  if (parsed.username || parsed.password) {
    throw new Error('BILLING_API_URL must not carry credentials')
  }
  return url
}

function validateOidcManagementHttpsUrl(value: string, name: string): void {
  let parsed: URL
  try {
    parsed = new URL(value)
  } catch {
    throw new Error(`${name} must be an absolute https URL`)
  }
  if (parsed.protocol !== 'https:') {
    throw new Error(`${name} must use https`)
  }
  if (parsed.username || parsed.password) {
    throw new Error(`${name} must not carry credentials`)
  }
}

function requiredOidcManagementBaseUrl(value: string, name: string): string {
  validateOidcManagementHttpsUrl(value, name)
  // Management resource paths are appended to this prefix.
  if (value.includes('?') || value.includes('#')) {
    throw new Error(`${name} must not carry a query or fragment`)
  }
  return value.replace(/\/+$/, '')
}

function requiredOidcManagementTokenUrl(value: string, name: string): string {
  validateOidcManagementHttpsUrl(value, name)
  // OAuth token endpoints are exact URLs, so retain their query and trailing slash.
  if (value.includes('#')) {
    throw new Error(`${name} must not carry a fragment`)
  }
  return value
}

/**
 * Internal reads and the two exporters share a server-side base URL and token.
 * An explicit USAGE_EXPORT_URL takes precedence over BILLING_API_URL's origin.
 * The export flags independently control delivery; `enabled` also gates outbox
 * writes, so a stage that never exports accumulates no rows.
 *
 * Exported so its rules can be tested directly rather than through an import
 * whose side effect is reading the process environment.
 */
export function usageExportConfig(env: NodeJS.ProcessEnv = process.env) {
  const enabled = env.USAGE_EXPORT_ENABLED === 'true'
  const allocationSnapshotEnabled = env.USAGE_ALLOCATION_SNAPSHOT_ENABLED === 'true'
  const billingApiUrl = billingApiUrlConfig(env)
  const rawUrl = env.USAGE_EXPORT_URL?.trim() || (billingApiUrl ? new URL(billingApiUrl).origin : undefined)
  const token = env.USAGE_EXPORT_TOKEN?.trim()

  // Counts are checked whether or not export is on: a value like "1e9" or a
  // typo is malformed in every state, and rejecting it costs a stage nothing it
  // could legitimately have wanted.
  const settings = {
    enabled,
    allocationSnapshotEnabled,
    url: rawUrl,
    token,
    batchSize: requiredCount(env.USAGE_EXPORT_BATCH_SIZE, 200, 'USAGE_EXPORT_BATCH_SIZE'),
    timeoutMs: requiredCount(env.USAGE_EXPORT_TIMEOUT_MS, 10_000, 'USAGE_EXPORT_TIMEOUT_MS'),
    maxAttempts: requiredCount(env.USAGE_EXPORT_MAX_ATTEMPTS, 10, 'USAGE_EXPORT_MAX_ATTEMPTS'),
  }

  // Unused destinations may remain placeholders when every consumer is disabled.
  if (!enabled && !allocationSnapshotEnabled && !billingApiUrl) {
    return settings
  }

  // Enabled without a destination would post to "undefined/internal/usage-events",
  // spend the retry budget, and block the batch — a silent stall dressed up as
  // delivery failure. A destination that is merely unusable, like "commerce",
  // fails exactly the same way, so the check has to be the URL's shape rather
  // than its length.
  const enabledBy = enabled ? 'USAGE_EXPORT_ENABLED' : 'USAGE_ALLOCATION_SNAPSHOT_ENABLED'
  if (!rawUrl) {
    throw new Error(`USAGE_EXPORT_URL is required when ${enabledBy} is true`)
  }
  if (!token) {
    throw new Error(`USAGE_EXPORT_TOKEN is required when ${enabledBy} is true`)
  }
  // A request still in flight when its rows become claimable again is delivered
  // twice — harmless, since the receiver deduplicates, but it doubles the load
  // exactly when the receiver is already too slow to answer in time. Only the
  // claim-based outbox export has this failure mode; the snapshot cron is a
  // stateless full-replace push with no claim to double up.
  if (enabled && settings.timeoutMs >= USAGE_EXPORT_VISIBILITY_TIMEOUT_MS) {
    throw new Error(
      `USAGE_EXPORT_TIMEOUT_MS must be below the ${USAGE_EXPORT_VISIBILITY_TIMEOUT_MS}ms claim visibility window, got "${env.USAGE_EXPORT_TIMEOUT_MS}"`,
    )
  }

  const url = requiredHttpUrl(rawUrl, 'USAGE_EXPORT_URL')
  const parsed = new URL(url)
  if (billingApiUrl && (parsed.username || parsed.password)) {
    throw new Error('USAGE_EXPORT_URL must not carry credentials')
  }
  return { ...settings, url }
}

/**
 * The network policy of one Box when Commerce is not connected, and the value
 * behind every field a Commerce plan leaves out. Bandwidth, PPS, connection
 * and CPS ceilings accept 0 for "unlimited"; the two burst allowances are
 * always configured, because one is granted wherever a direction is shaped.
 * Phase 2 protection stays off until a deployment turns it on.
 *
 * Exported so its rules can be tested directly rather than through an import
 * whose side effect is reading the process environment.
 */
export function boxLimitsConfig(env: NodeJS.ProcessEnv = process.env) {
  function rate(name: string, fallback: number, maximum: number): number {
    const value = optionalCount(env[name], name, 0) ?? fallback
    if (value > maximum) throw new Error(`${name} exceeds the network backend limit of ${maximum}`)
    return value
  }
  return {
    maxNetTxKbpsPerBox: rate(
      'BOX_DEFAULT_MAX_NET_TX_KBPS',
      DEFAULT_MAX_NET_TX_KBPS_PER_BOX,
      MAX_SAFE_NETWORK_RATE_LIMIT,
    ),
    maxNetRxKbpsPerBox: rate(
      'BOX_DEFAULT_MAX_NET_RX_KBPS',
      DEFAULT_MAX_NET_RX_KBPS_PER_BOX,
      MAX_SAFE_NETWORK_RATE_LIMIT,
    ),
    maxNetBurstBytesPerBox: requiredCount(
      env.BOX_DEFAULT_MAX_NET_BURST_BYTES,
      DEFAULT_MAX_NET_BURST_BYTES_PER_BOX,
      'BOX_DEFAULT_MAX_NET_BURST_BYTES',
    ),
    maxNetTxPpsPerBox: rate('BOX_DEFAULT_MAX_NET_TX_PPS', DEFAULT_MAX_NET_TX_PPS_PER_BOX, MAX_NETWORK_PPS),
    maxNetRxPpsPerBox: rate('BOX_DEFAULT_MAX_NET_RX_PPS', DEFAULT_MAX_NET_RX_PPS_PER_BOX, MAX_NETWORK_PPS),
    maxNetActiveConnectionsPerBox:
      optionalCount(env.BOX_DEFAULT_MAX_NET_ACTIVE_CONNECTIONS, 'BOX_DEFAULT_MAX_NET_ACTIVE_CONNECTIONS', 0) ??
      DEFAULT_MAX_NET_ACTIVE_CONNECTIONS_PER_BOX,
    maxNetNewCpsPerBox:
      optionalCount(env.BOX_DEFAULT_MAX_NET_NEW_CPS, 'BOX_DEFAULT_MAX_NET_NEW_CPS', 0) ??
      DEFAULT_MAX_NET_NEW_CPS_PER_BOX,
    maxNetCpsBurstPerBox: requiredCount(
      env.BOX_DEFAULT_MAX_NET_CPS_BURST,
      DEFAULT_MAX_NET_CPS_BURST_PER_BOX,
      'BOX_DEFAULT_MAX_NET_CPS_BURST',
    ),
    networkPhase2Enabled: env.BOX_NETWORK_PHASE2_ENABLED === 'true',
  }
}

/**
 * Status sync: pushes component health to incident.io as alert events plus a
 * heartbeat ping (see status-sync/). Off by default; a stage arms it by
 * setting the token, and infra derives STATUS_SYNC_ENABLED from that secret so
 * a stage holding a source id but no token boots dark instead of crash-looping.
 *
 * Exported so its rules can be tested directly rather than through an import
 * whose side effect is reading the process environment.
 */
export function incidentIoConfig(env: NodeJS.ProcessEnv = process.env) {
  const enabled = env.STATUS_SYNC_ENABLED === 'true'
  const token = env.INCIDENT_IO_TOKEN?.trim()
  const alertSourceConfigId = env.INCIDENT_IO_ALERT_SOURCE_CONFIG_ID?.trim()
  const heartbeatId = env.INCIDENT_IO_HEARTBEAT_ID?.trim()
  const rawApiUrl = env.INCIDENT_IO_API_URL?.trim() || 'https://api.incident.io'
  const dedupPrefix = env.STATUS_SYNC_DEDUP_PREFIX?.trim() || `boxlite-${env.ENVIRONMENT?.trim() || 'dev'}`

  // Counts are checked whether or not sync is on — same rationale as
  // usageExportConfig: a malformed number is wrong in every state.
  const settings = {
    enabled,
    token,
    alertSourceConfigId,
    heartbeatId,
    dedupPrefix,
    apiUrl: rawApiUrl,
    timeoutMs: requiredCount(env.INCIDENT_IO_TIMEOUT_MS, 10_000, 'INCIDENT_IO_TIMEOUT_MS'),
    probeTimeoutMs: requiredCount(env.STATUS_SYNC_PROBE_TIMEOUT_MS, 5_000, 'STATUS_SYNC_PROBE_TIMEOUT_MS'),
  }

  if (!enabled) {
    return settings
  }

  // Enabled without credentials would push every tick into a 401 and page
  // nobody; refusing at boot is the only point where that is still visible.
  if (!token) {
    throw new Error('INCIDENT_IO_TOKEN is required when STATUS_SYNC_ENABLED is true')
  }
  if (!alertSourceConfigId) {
    throw new Error('INCIDENT_IO_ALERT_SOURCE_CONFIG_ID is required when STATUS_SYNC_ENABLED is true')
  }
  // The prefix leads every deduplication key; a stray space or capital would
  // fork new alert identities on the incident.io side instead of updating the
  // existing ones.
  if (!/^[a-z0-9][a-z0-9-]*$/.test(dedupPrefix)) {
    throw new Error(`STATUS_SYNC_DEDUP_PREFIX must be a lowercase slug, got "${dedupPrefix}"`)
  }

  const apiUrl = requiredHttpUrl(rawApiUrl, 'INCIDENT_IO_API_URL')
  // The client presents INCIDENT_IO_TOKEN as a bearer header on this URL;
  // plaintext transport would hand the credential to the network (CWE-319).
  if (new URL(apiUrl).protocol !== 'https:') {
    throw new Error('INCIDENT_IO_API_URL must use https')
  }
  return { ...settings, apiUrl }
}

function oidcManagementApiConfig(env: NodeJS.ProcessEnv = process.env) {
  const enabled = env.OIDC_MANAGEMENT_API_ENABLED === 'true'
  const rawBaseUrl = env.OIDC_MANAGEMENT_API_BASE_URL?.trim()
  const rawTokenUrl = env.OIDC_MANAGEMENT_API_TOKEN_URL?.trim()
  const settings = {
    enabled,
    clientId: env.OIDC_MANAGEMENT_API_CLIENT_ID,
    clientSecret: env.OIDC_MANAGEMENT_API_CLIENT_SECRET,
    audience: env.OIDC_MANAGEMENT_API_AUDIENCE,
    baseUrl: rawBaseUrl,
    tokenUrl: rawTokenUrl,
  }

  if (!enabled) {
    return settings
  }

  const issuer = env.OIDC_ISSUER_BASE_URL || env.OID_ISSUER_BASE_URL
  if (!issuer) {
    throw new Error('OIDC_ISSUER_BASE_URL is required when OIDC_MANAGEMENT_API_ENABLED is true')
  }

  const normalizedIssuer = requiredHttpUrl(issuer, 'OIDC_ISSUER_BASE_URL')
  const issuerUrl = new URL(normalizedIssuer)
  const hasIssuerPath = issuerUrl.pathname !== '/'
  if (hasIssuerPath && !rawBaseUrl) {
    throw new Error(
      'OIDC_MANAGEMENT_API_BASE_URL is required when OIDC_MANAGEMENT_API_ENABLED is true with a path-based issuer',
    )
  }
  if (hasIssuerPath && !rawTokenUrl) {
    throw new Error(
      'OIDC_MANAGEMENT_API_TOKEN_URL is required when OIDC_MANAGEMENT_API_ENABLED is true with a path-based issuer',
    )
  }

  const baseUrl = rawBaseUrl || `${issuerUrl.origin}/api/v2`
  const tokenUrl = rawTokenUrl || `${issuerUrl.origin}/oauth/token`
  return {
    ...settings,
    baseUrl: requiredOidcManagementBaseUrl(baseUrl, 'OIDC_MANAGEMENT_API_BASE_URL'),
    tokenUrl: requiredOidcManagementTokenUrl(tokenUrl, 'OIDC_MANAGEMENT_API_TOKEN_URL'),
  }
}

/**
 * The login-time account link, merging a person's logins into one account.
 *
 * The Post-Login Action proves the person holds both accounts and links them
 * inside Auth0. Moving BoxLite's own rows is the one step it cannot take, so
 * it asks this API to, and asks whether BoxLite knows a user, signing both
 * requests with the HS256 key it holds as `ACCOUNT_LINK_SECRET` and this API
 * reads as `OIDC_ACCOUNT_LINK_SECRET`. Present means on; absent means off.
 */
export function oidcAccountLinkConfig(env: NodeJS.ProcessEnv = process.env) {
  const secret = env.OIDC_ACCOUNT_LINK_SECRET?.trim()
  if (!secret) {
    return { enabled: false, secret: undefined as string | undefined }
  }
  // RFC 7518 §3.2: an HS256 key must be at least as long as the hash, 256 bits.
  if (secret.length < 32) {
    throw new Error('OIDC_ACCOUNT_LINK_SECRET must hold at least 32 characters')
  }
  return { enabled: true, secret }
}

/**
 * Batched flush of runner job-status updates. Batching defaults to true; only an
 * explicit `JOB_STATUS_BATCH_FLUSH_ENABLED=false` disables it: each update then
 * runs its own single-row statement outside the shared queue and single-flight
 * gate, restoring per-request concurrency and failure isolation.
 *
 * Exported so its rule can be tested directly rather than through an import
 * whose side effect is reading the process environment.
 */
export function jobStatusFlushConfig(env: NodeJS.ProcessEnv = process.env) {
  return {
    batchEnabled: env.JOB_STATUS_BATCH_FLUSH_ENABLED?.trim().toLowerCase() !== 'false',
  }
}

/**
 * Read-side toggle for the exec admission snapshots. Reads default to on; only
 * an explicit `BOX_EXEC_SNAPSHOT_READ_ENABLED=false` disables them, which sends
 * every exec admission back through the full lookup path (`findOneByIdOrName`,
 * served by the query-result cache and PostgreSQL). Useful to keep admission
 * accurate while a write-through rollout is incomplete.
 *
 * Exported so its rule can be tested directly rather than through an import
 * whose side effect is reading the process environment.
 */
export function boxExecSnapshotConfig(env: NodeJS.ProcessEnv = process.env) {
  return {
    readEnabled: env.BOX_EXEC_SNAPSHOT_READ_ENABLED?.trim().toLowerCase() !== 'false',
  }
}

export const DEFAULT_PLATFORM_SUBDOMAIN_MIN_LENGTH = 5
/** A DNS label is at most 63 octets (RFC 1035 §2.3.4). */
export const DNS_LABEL_MAX_LENGTH = 63

/**
 * A decimal setting that must sit in a range. `parseFloat` reads "abc" as NaN
 * and "10%" as 10; a NaN compares false everywhere, so the setting it controls
 * would silently stop applying. Refused at boot instead.
 */
function boundedNumber(
  value: string | undefined,
  fallback: number,
  name: string,
  isValid: (n: number) => boolean,
  range: string,
): number {
  const raw = value?.trim()
  if (!raw) {
    return fallback
  }
  const parsed = Number(raw)
  if (!Number.isFinite(parsed) || !isValid(parsed)) {
    throw new Error(`${name} must be ${range}, got "${value}"`)
  }
  return parsed
}

/**
 * Online expansion of the runner data disks, plus the disk settings the
 * placement and heartbeat paths read.
 *
 * The `expansion` block drives the runner-disk-expansion cron: it grows a
 * GCP runner's data disk through `disks.update` on sustained or urgent pressure,
 * rate-limited to GCP's own budget (2 expansions per 4 hours)
 * and a configured cap. `enabled` defaults to true; only an explicit
 * `RUNNER_DISK_EXPANSION_ENABLED=false` keeps the cron dormant. The cap is its
 * own key rather than reusing `expandLimitGiB` because that key feeds the
 * placement admission formula: sharing it would widen the admission ceiling
 * the moment expansion is enabled. Resolution order:
 * `expansion.capGiB ?? expandLimitGiB ?? twice the disk's baseline size` —
 * the last option requires a positive baseline.
 *
 * Exported so its rules can be tested directly rather than through an import
 * whose side effect is reading the process environment.
 */
export function runnerDiskConfig(env: NodeJS.ProcessEnv = process.env) {
  const dryRun = env.RUNNER_DISK_EXPANSION_DRY_RUN?.trim().toLowerCase()
  if (dryRun && dryRun !== 'true' && dryRun !== 'false') {
    throw new Error('RUNNER_DISK_EXPANSION_DRY_RUN must be true or false')
  }
  return {
    // Hard disk admission for runner selection; see RunnerService.findAvailableRunners.
    overcommitRatio: boundedNumber(
      env.RUNNER_DISK_OVERCOMMIT_RATIO,
      1,
      'RUNNER_DISK_OVERCOMMIT_RATIO',
      (n) => n > 0,
      'a number above 0',
    ),
    // What a runner's data disk can grow to. Unset means its reported diskGiB.
    expandLimitGiB: env.RUNNER_DISK_EXPAND_LIMIT_GIB?.trim()
      ? requiredCount(env.RUNNER_DISK_EXPAND_LIMIT_GIB, 0, 'RUNNER_DISK_EXPAND_LIMIT_GIB')
      : undefined,
    minFreePercentage: boundedNumber(
      env.RUNNER_DISK_MIN_FREE_PERCENTAGE,
      10,
      'RUNNER_DISK_MIN_FREE_PERCENTAGE',
      (n) => n >= 0 && n < 100,
      'a percentage from 0 up to (not including) 100',
    ),
    expansion: {
      // Master switch. Off stops the controller and sampling.
      // Existing disk_expand_exhausted marks are not lifted while off.
      enabled: env.RUNNER_DISK_EXPANSION_ENABLED?.trim().toLowerCase() !== 'false',
      dryRun: dryRun === 'true',
      // Expansion ceiling. Unset resolves at evaluation time to the admission
      // expand limit, then to a per-runner default of twice the disk's
      // baseline size — the size at its first expansion attempt, fixed across
      // expansions so the ceiling bounds total growth (clamped to the
      // Hyperdisk Balanced maximum). ENABLED alone turns the feature on with
      // a sane ceiling.
      capGiB: env.RUNNER_DISK_EXPANSION_CAP_GIB?.trim()
        ? requiredCount(env.RUNNER_DISK_EXPANSION_CAP_GIB, 0, 'RUNNER_DISK_EXPANSION_CAP_GIB')
        : undefined,
      // Ordinary low-space confirmation starts below this free share or the floor.
      triggerPercentage: boundedNumber(
        env.RUNNER_DISK_EXPANSION_TRIGGER_PERCENT,
        20,
        'RUNNER_DISK_EXPANSION_TRIGGER_PERCENT',
        (n) => n > 0 && n <= 100,
        'a percentage above 0 up to 100',
      ),
      // Minimum ordinary free-space threshold and minimum purchase step.
      headroomFloorGiB: requiredCount(
        env.RUNNER_DISK_EXPANSION_HEADROOM_FLOOR_GIB,
        20,
        'RUNNER_DISK_EXPANSION_HEADROOM_FLOOR_GIB',
      ),
      // Grow by at least this share of capacity per expansion.
      stepPercentage: boundedNumber(
        env.RUNNER_DISK_EXPANSION_STEP_PERCENT,
        25,
        'RUNNER_DISK_EXPANSION_STEP_PERCENT',
        (n) => n > 0 && n <= 100,
        'a percentage above 0 up to 100',
      ),
      // Accepted for configuration compatibility. The fixed step ignores historical growth.
      safetyFactor: boundedNumber(
        env.RUNNER_DISK_EXPANSION_SAFETY_FACTOR,
        2.0,
        'RUNNER_DISK_EXPANSION_SAFETY_FACTOR',
        (n) => n > 0,
        'a number above 0',
      ),
      // Trailing window for GCP's per-disk resize budget.
      growthWindowHours: requiredCount(
        env.RUNNER_DISK_EXPANSION_GROWTH_WINDOW_HOURS,
        4,
        'RUNNER_DISK_EXPANSION_GROWTH_WINDOW_HOURS',
      ),
      // Local count of accepted expansions per trailing window. GCP's hard
      // limit is 2 per ~4h (a third returns 400); this is the conservative
      // local mirror that avoids hitting it.
      maxExpansionsPerWindow: requiredCount(
        env.RUNNER_DISK_EXPANSION_MAX_PER_WINDOW,
        2,
        'RUNNER_DISK_EXPANSION_MAX_PER_WINDOW',
      ),
      // Storage bucket width. Confirmation always uses minute rounds.
      sampleIntervalMinutes: requiredCount(
        env.RUNNER_DISK_EXPANSION_SAMPLE_INTERVAL_MIN,
        10,
        'RUNNER_DISK_EXPANSION_SAMPLE_INTERVAL_MIN',
      ),
      // Samples older than this are deleted by the expansion cron.
      sampleRetentionHours: requiredCount(
        env.RUNNER_DISK_EXPANSION_SAMPLE_RETENTION_HOURS,
        48,
        'RUNNER_DISK_EXPANSION_SAMPLE_RETENTION_HOURS',
      ),
      // A pending expansion older than this without filesystem confirmation
      // fails as unconfirmed and alerts.
      confirmTimeoutMinutes: requiredCount(
        env.RUNNER_DISK_EXPANSION_CONFIRM_TIMEOUT_MIN,
        10,
        'RUNNER_DISK_EXPANSION_CONFIRM_TIMEOUT_MIN',
      ),
      // Lift the exhausted mark only below this usage line. It mirrors the
      // scheduler's usage penalty brake (RUNNER_DISK_PENALTY_THRESHOLD, also
      // 75 by default) -- the controller re-trusts a runner exactly when
      // scheduling stops penalizing it -- as a separate knob, so a stage can
      // keep the two lines aligned when it retunes the brake.
      liftPercentage: boundedNumber(
        env.RUNNER_DISK_EXPANSION_LIFT_PERCENT,
        75,
        'RUNNER_DISK_EXPANSION_LIFT_PERCENT',
        (n) => n > 0 && n < 100,
        'a percentage above 0 up to 100',
      ),
    },
  }
}

/**
 * Platform subdomains: `<name>.<appDomain>` routes to one box port.
 *
 * `appDomain` is unset where the deployment has no wildcard certificate and
 * record for it; the API then refuses new claims rather than minting URLs
 * nothing serves. Like `PROXY_DOMAIN`, it may carry a port for a local stack
 * whose proxy does not listen on 80/443: the port goes into the URL, never
 * into the hostname a name is stored and resolved under (`appHost`). The
 * minimum length bounds only the name a caller picks, not the suffix, and
 * only new claims: a name already held stays usable, including when the
 * deployment no longer offers new claims.
 *
 * Exported so its rules can be tested directly rather than through an import
 * whose side effect is reading the process environment.
 */
export function domainConfig(env: NodeJS.ProcessEnv = process.env) {
  const appDomain = env.PROXY_APP_DOMAIN?.trim().toLowerCase() || undefined
  const appDomainShape =
    /^(?<host>[a-z0-9]([a-z0-9-]*[a-z0-9])?(\.[a-z0-9]([a-z0-9-]*[a-z0-9])?)+)(:(?<port>[1-9][0-9]{0,4}))?$/
  const appDomainMatch = appDomain === undefined ? undefined : appDomainShape.exec(appDomain)
  if (appDomain !== undefined && (!appDomainMatch || Number(appDomainMatch.groups?.port) > 65535)) {
    throw new Error(
      `PROXY_APP_DOMAIN must be a hostname such as "app.example.com", optionally with a port, got "${env.PROXY_APP_DOMAIN}"`,
    )
  }
  const appHost = appDomainMatch?.groups?.host
  const rawMinLength = env.PLATFORM_SUBDOMAIN_MIN_LENGTH?.trim()
  const platformSubdomainMinLength = rawMinLength ? Number(rawMinLength) : DEFAULT_PLATFORM_SUBDOMAIN_MIN_LENGTH
  if (
    !Number.isInteger(platformSubdomainMinLength) ||
    platformSubdomainMinLength < 1 ||
    platformSubdomainMinLength > DNS_LABEL_MAX_LENGTH
  ) {
    throw new Error(
      `PLATFORM_SUBDOMAIN_MIN_LENGTH must be an integer from 1 to ${DNS_LABEL_MAX_LENGTH}, got "${env.PLATFORM_SUBDOMAIN_MIN_LENGTH}"`,
    )
  }
  if (
    appHost &&
    (appHost.split('.').some((label) => label.length > DNS_LABEL_MAX_LENGTH) ||
      appHost.length + 1 + platformSubdomainMinLength > 253)
  ) {
    throw new Error('PROXY_APP_DOMAIN must leave room for the minimum subdomain within a valid DNS hostname')
  }
  return { appDomain, appHost, platformSubdomainMinLength }
}

function ciWorkerResources() {
  const cpus = Number(process.env.CI_WORKER_CPUS ?? '2')
  const memoryGB = Number(process.env.CI_WORKER_MEMORY_GB ?? '2')
  const memoryMiB = memoryGB * 1024
  if (!Number.isInteger(cpus) || cpus < 1 || cpus > 16)
    throw new Error('CI_WORKER_CPUS must be an integer between 1 and 16')
  if (!Number.isInteger(memoryMiB) || memoryMiB < 128 || memoryMiB > 131072)
    throw new Error('CI_WORKER_MEMORY_GB must convert to whole MiB between 128 MiB and 128 GiB')
  return { workerCPUs: cpus, workerMemoryGB: memoryGB }
}

const configuration = {
  turnstile: turnstileConfig(),
  legal: legalConfig(),
  checkpoint: checkpointConfig(),
  fileUploadChunksEnabled: process.env.FILE_UPLOAD_CHUNKS_ENABLED === 'true',
  customDomains: customDomainConfig(),
  cloudApps: cloudAppConfig(),
  production: process.env.NODE_ENV === 'production',
  version: process.env.VERSION || '0.0.0-dev',
  environment: process.env.ENVIRONMENT,
  runMigrations: process.env.RUN_MIGRATIONS === 'true',
  port: parseInt(process.env.PORT, 10),
  appUrl: process.env.APP_URL,
  database: {
    host: process.env.DB_HOST,
    port: parseInt(process.env.DB_PORT || '5432', 10),
    username: process.env.DB_USERNAME,
    password: process.env.DB_PASSWORD,
    database: process.env.DB_DATABASE,
    tls: {
      enabled: process.env.DB_TLS_ENABLED === 'true',
      rejectUnauthorized: process.env.DB_TLS_REJECT_UNAUTHORIZED !== 'false',
    },
    pool: {
      ...databasePool(),
      connectionTimeoutMillis: databaseAcquisitionTimeout(),
    },
  },
  redis: {
    host: process.env.REDIS_HOST,
    port: parseInt(process.env.REDIS_PORT || '6379', 10),
    username: process.env.REDIS_USERNAME,
    password: process.env.REDIS_PASSWORD,
    tls: process.env.REDIS_TLS === 'true' ? {} : undefined,
    // Application-level keepalive ping, off by default: kernel TCP keepalive
    // (see getRedisConfig) already keeps LB/NAT flows alive and surfaces
    // half-open connections. Enabling this adds one PING per instance per
    // interval for liveness visibility in structured logs. Do not enable in
    // tests or with skipConnections=true: a ping on a lazy client triggers a
    // real connect.
    pingIntervalMs: redisPingInterval(),
  },
  posthog: {
    apiKey: process.env.POSTHOG_API_KEY,
    host: process.env.POSTHOG_HOST,
    environment: process.env.POSTHOG_ENVIRONMENT,
    consentBacklogLimit: requiredCount(
      process.env.POSTHOG_CONSENT_BACKLOG_LIMIT,
      1000,
      'POSTHOG_CONSENT_BACKLOG_LIMIT',
    ),
  },
  oidc: {
    clientId: process.env.OIDC_CLIENT_ID || process.env.OID_CLIENT_ID,
    issuer: process.env.OIDC_ISSUER_BASE_URL || process.env.OID_ISSUER_BASE_URL,
    publicIssuer: process.env.PUBLIC_OIDC_DOMAIN,
    audience: process.env.OIDC_AUDIENCE || process.env.OID_AUDIENCE,
    endSessionEndpoint: process.env.OIDC_END_SESSION_ENDPOINT,
    postLogoutRedirectAllowlist: process.env.OIDC_POST_LOGOUT_REDIRECT_ALLOWLIST,
    managementApi: oidcManagementApiConfig(),
    accountLink: oidcAccountLinkConfig(),
  },
  organizationInvitation: {
    ttlSeconds: organizationInvitationTtlSeconds(),
  },
  mcp: {
    // The public URL of `/mcp`; setting it publishes the endpoint's OAuth discovery metadata
    // and makes it the audience MCP OAuth tokens must name.
    resourceUrl: process.env.MCP_RESOURCE_URL,
  },
  smtp: {
    host: process.env.SMTP_HOST,
    port: parseInt(process.env.SMTP_PORT || '587', 10),
    user: process.env.SMTP_USER,
    password: process.env.SMTP_PASSWORD,
    secure: process.env.SMTP_SECURE === 'true',
    from: process.env.SMTP_EMAIL_FROM || 'noreply@mail.boxlite.io',
  },
  dashboardUrl: process.env.DASHBOARD_URL,
  // Default to empty string - dashboard will then hit '/api'
  dashboardBaseApiUrl: process.env.DASHBOARD_BASE_API_URL || '',
  // Currently unconsumed (upstream-port residue): nothing reads `systemSourceRegistry`.
  // Box images are pulled straight from their upstream registry by the runner — the
  // curated set (box/constants/curated-images.constant.ts) plus whatever the admission
  // gate allows a tenant to name — rather than mirrored through a source registry.
  // Kept as a reserved surface for the gateway a private-registry path would need.
  systemSourceRegistry: {
    name: process.env.BOXLITE_SYSTEM_SOURCE_REGISTRY_NAME || 'BoxLite System Source Registry',
    url: process.env.BOXLITE_SYSTEM_SOURCE_REGISTRY_URL,
    username: process.env.BOXLITE_SYSTEM_SOURCE_REGISTRY_USERNAME,
    password: process.env.BOXLITE_SYSTEM_SOURCE_REGISTRY_PASSWORD,
    projectId: process.env.BOXLITE_SYSTEM_SOURCE_REGISTRY_PROJECT_ID || '',
  },
  s3: {
    endpoint: process.env.S3_ENDPOINT,
    stsEndpoint: process.env.S3_STS_ENDPOINT,
    region: process.env.S3_REGION,
    accessKey: process.env.S3_ACCESS_KEY,
    secretKey: process.env.S3_SECRET_KEY,
    defaultBucket: process.env.S3_DEFAULT_BUCKET,
    accountId: process.env.S3_ACCOUNT_ID,
    roleName: process.env.S3_ROLE_NAME,
  },
  volume: {
    // Which object store backs volume buckets. Must match the runner's
    // VOLUME_STORAGE_BACKEND: the API creates the bucket the runner mounts.
    storageBackend: process.env.VOLUME_STORAGE_BACKEND || 's3',
    // Filestore is a GCP deployment feature. The deployment turns it off on
    // other clouds; local APIs default to enabled so an explicit instance list
    // keeps working without hosted deployment metadata.
    filestoreSupported: process.env.FILESTORE_SUPPORTED !== 'false',
    // The Filestore instances a create may select or dispatch may resolve;
    // invalid configuration refuses to start the API.
    filestoreInstances: parseFilestoreInstances(),
  },
  gcs: {
    // Credentials come from Application Default Credentials, never a key file,
    // so only placement is configured here. Keep the location co-located with
    // the runner fleet: cross-region reads are billed and slower.
    location: process.env.GCS_LOCATION?.trim(),
    projectId: process.env.GCS_PROJECT_ID?.trim(),
  },
  registrySecrets: {
    // Where a private registry's password is written: `gcp` or `file`. Unset
    // leaves private registries off. `file` is for a local stack only.
    store: process.env.REGISTRY_SECRET_STORE?.trim(),
    directory: process.env.REGISTRY_SECRET_DIR?.trim(),
  },
  notificationGatewayDisabled: process.env.NOTIFICATION_GATEWAY_DISABLED === 'true',
  skipConnections: process.env.SKIP_CONNECTIONS === 'true',
  maintananceMode: process.env.MAINTENANCE_MODE === 'true',
  disableCronJobs: process.env.DISABLE_CRON_JOBS === 'true',
  appRole: process.env.APP_ROLE || 'all',
  proxy: {
    domain: process.env.PROXY_DOMAIN,
    protocol: process.env.PROXY_PROTOCOL,
    apiKey: process.env.PROXY_API_KEY,
    templateUrl: process.env.PROXY_TEMPLATE_URL,
  },
  domain: domainConfig(),
  audit: {
    asyncWritesEnabled: process.env.AUDIT_ASYNC_WRITES_ENABLED !== 'false',
    writeBatchingEnabled: process.env.AUDIT_WRITE_BATCHING_ENABLED !== 'false',
    consumerThreadEnabled: process.env.BOXLITE_AUDIT_CONSUMER_THREAD_ENABLED !== 'false',
    retentionDays: process.env.AUDIT_LOG_RETENTION_DAYS
      ? parseInt(process.env.AUDIT_LOG_RETENTION_DAYS, 10)
      : undefined,
    consoleLogEnabled: process.env.AUDIT_CONSOLE_LOG_ENABLED === 'true',
    publish: {
      enabled: process.env.AUDIT_PUBLISH_ENABLED === 'true',
      batchSize: process.env.AUDIT_PUBLISH_BATCH_SIZE ? parseInt(process.env.AUDIT_PUBLISH_BATCH_SIZE, 10) : 1000,
      mode: (process.env.AUDIT_PUBLISH_MODE || 'direct') as 'direct' | 'kafka',
      storageAdapter: process.env.AUDIT_PUBLISH_STORAGE_ADAPTER || 'opensearch',
      opensearchIndexName: process.env.AUDIT_PUBLISH_OPENSEARCH_INDEX_NAME || 'audit-logs',
    },
  },
  kafka: {
    enabled: process.env.KAFKA_ENABLED === 'true',
    brokers: process.env.KAFKA_BROKERS || 'localhost:9092',
    clientId: process.env.KAFKA_CLIENT_ID,
    sasl: {
      mechanism: process.env.KAFKA_SASL_MECHANISM,
      username: process.env.KAFKA_SASL_USERNAME,
      password: process.env.KAFKA_SASL_PASSWORD,
    },
    tls: {
      enabled: process.env.KAFKA_TLS_ENABLED === 'true',
      rejectUnauthorized: process.env.KAFKA_TLS_REJECT_UNAUTHORIZED !== 'false',
    },
  },
  opensearch: {
    nodes: process.env.OPENSEARCH_NODES || 'https://localhost:9200',
    username: process.env.OPENSEARCH_USERNAME,
    password: process.env.OPENSEARCH_PASSWORD,
    aws: {
      roleArn: process.env.OPENSEARCH_AWS_ROLE_ARN,
      region: process.env.OPENSEARCH_AWS_REGION,
    },
    tls: {
      rejectUnauthorized: process.env.OPENSEARCH_TLS_REJECT_UNAUTHORIZED !== 'false',
    },
  },
  cronTimeZone: process.env.CRON_TIMEZONE,
  maxConcurrentBackupsPerRunner: parseInt(process.env.MAX_CONCURRENT_BACKUPS_PER_RUNNER || '6', 10),
  webhook: {
    authToken: process.env.SVIX_AUTH_TOKEN?.trim(),
    serverUrl: process.env.SVIX_SERVER_URL,
  },
  healthCheck: {
    apiKey: process.env.HEALTH_CHECK_API_KEY,
  },
  billing: {
    apiKey: process.env.BILLING_API_KEY,
  },
  boxCreationQuota: {
    redisEnabled: process.env.BOX_CREATION_QUOTA_REDIS_ENABLED !== 'false',
  },
  boxCreationSpeculativeCreate: {
    enabled: process.env.BOX_CREATION_SPECULATIVE_CREATE_ENABLED !== 'false',
    inflightLimit: requiredCount(
      process.env.BOX_CREATION_SPECULATIVE_INFLIGHT_LIMIT,
      100,
      'BOX_CREATION_SPECULATIVE_INFLIGHT_LIMIT',
    ),
  },
  organizationBoxDefaultLimitedNetworkEgress: process.env.ORGANIZATION_BOX_DEFAULT_LIMITED_NETWORK_EGRESS === 'true',
  pylonAppId: process.env.PYLON_APP_ID,
  googleTagManagerId: process.env.GOOGLE_TAG_MANAGER_ID,
  // Links a new signup's earlier boxlite.ai visits to its HubSpot contact; all three IDs are
  // needed, and HUBSPOT_REGION picks the Forms API host for portals outside na1.
  hubspot: {
    portalId: process.env.HUBSPOT_PORTAL_ID,
    signupFormId: process.env.HUBSPOT_SIGNUP_FORM_ID,
    region: process.env.HUBSPOT_REGION,
    accessToken: process.env.HUBSPOT_ACCESS_TOKEN,
  },
  billingApiUrl: billingApiUrlConfig(),
  boxLimits: boxLimitsConfig(),
  analyticsApiUrl: process.env.ANALYTICS_API_URL,
  usageExport: usageExportConfig(),
  secretServer: secretServerConfig(),
  incidentIo: incidentIoConfig(),
  defaultRunner: {
    domain: process.env.DEFAULT_RUNNER_DOMAIN,
    apiKey: process.env.DEFAULT_RUNNER_API_KEY,
    proxyUrl: process.env.DEFAULT_RUNNER_PROXY_URL,
    apiUrl: process.env.DEFAULT_RUNNER_API_URL,
    cpu: parseInt(process.env.DEFAULT_RUNNER_CPU || '4', 10),
    memory: parseInt(process.env.DEFAULT_RUNNER_MEMORY || '8', 10),
    disk: parseInt(process.env.DEFAULT_RUNNER_DISK || '50', 10),
    apiVersion: (process.env.DEFAULT_RUNNER_API_VERSION || '2') as '0' | '2',
    name: process.env.DEFAULT_RUNNER_NAME,
  },
  runnerScore: {
    thresholds: {
      declarativeBuild: parseInt(process.env.RUNNER_DECLARATIVE_BUILD_SCORE_THRESHOLD || '10', 10),
      availability: parseInt(process.env.RUNNER_AVAILABILITY_SCORE_THRESHOLD || '10', 10),
      start: parseInt(process.env.RUNNER_START_SCORE_THRESHOLD || '3', 10),
    },
    weights: {
      cpuUsage: parseFloat(process.env.RUNNER_CPU_USAGE_WEIGHT || '0.25'),
      memoryUsage: parseFloat(process.env.RUNNER_MEMORY_USAGE_WEIGHT || '0.4'),
      diskUsage: parseFloat(process.env.RUNNER_DISK_USAGE_WEIGHT || '0.4'),
      allocatedCpu: parseFloat(process.env.RUNNER_ALLOCATED_CPU_WEIGHT || '0.03'),
      allocatedMemory: parseFloat(process.env.RUNNER_ALLOCATED_MEMORY_WEIGHT || '0.03'),
      allocatedDisk: parseFloat(process.env.RUNNER_ALLOCATED_DISK_WEIGHT || '0.03'),
      startedBoxes: parseFloat(process.env.RUNNER_STARTED_BOXES_WEIGHT || '0.1'),
    },
    penalty: {
      exponents: {
        cpuLoadAvg: parseFloat(process.env.RUNNER_CPU_LOAD_AVG_PENALTY_EXPONENT || '0.1'),
        cpu: parseFloat(process.env.RUNNER_CPU_PENALTY_EXPONENT || '0.15'),
        memory: parseFloat(process.env.RUNNER_MEMORY_PENALTY_EXPONENT || '0.15'),
        disk: parseFloat(process.env.RUNNER_DISK_PENALTY_EXPONENT || '0.15'),
      },
      thresholds: {
        // cpuLoadAvg is a normalized per-CPU load average (e.g. load_avg / num_cpus), not a percentage like the cpu/memory/disk thresholds below.
        cpuLoadAvg: parseFloat(process.env.RUNNER_CPU_LOAD_AVG_PENALTY_THRESHOLD || '0.7'),
        cpu: parseInt(process.env.RUNNER_CPU_PENALTY_THRESHOLD || '90', 10),
        memory: parseInt(process.env.RUNNER_MEMORY_PENALTY_THRESHOLD || '75', 10),
        disk: parseInt(process.env.RUNNER_DISK_PENALTY_THRESHOLD || '75', 10),
      },
    },
    targetValues: {
      optimal: {
        cpu: parseInt(process.env.RUNNER_OPTIMAL_CPU || '0', 10),
        memory: parseInt(process.env.RUNNER_OPTIMAL_MEMORY || '0', 10),
        disk: parseInt(process.env.RUNNER_OPTIMAL_DISK || '0', 10),
        allocCpu: parseInt(process.env.RUNNER_OPTIMAL_ALLOC_CPU || '100', 10),
        allocMem: parseInt(process.env.RUNNER_OPTIMAL_ALLOC_MEM || '100', 10),
        allocDisk: parseInt(process.env.RUNNER_OPTIMAL_ALLOC_DISK || '100', 10),
        startedBoxes: parseInt(process.env.RUNNER_OPTIMAL_STARTED_BOXES || '0', 10),
      },
      critical: {
        cpu: parseInt(process.env.RUNNER_CRITICAL_CPU || '100', 10),
        memory: parseInt(process.env.RUNNER_CRITICAL_MEMORY || '100', 10),
        disk: parseInt(process.env.RUNNER_CRITICAL_DISK || '100', 10),
        allocCpu: parseInt(process.env.RUNNER_CRITICAL_ALLOC_CPU || '500', 10),
        allocMem: parseInt(process.env.RUNNER_CRITICAL_ALLOC_MEM || '500', 10),
        allocDisk: parseInt(process.env.RUNNER_CRITICAL_ALLOC_DISK || '500', 10),
        startedBoxes: parseInt(process.env.RUNNER_CRITICAL_STARTED_BOXES || '100', 10),
      },
    },
  },
  runnerDisk: runnerDiskConfig(),
  rateLimit: {
    anonymous: {
      ttl: process.env.RATE_LIMIT_ANONYMOUS_TTL ? parseInt(process.env.RATE_LIMIT_ANONYMOUS_TTL, 10) : undefined,
      limit: process.env.RATE_LIMIT_ANONYMOUS_LIMIT ? parseInt(process.env.RATE_LIMIT_ANONYMOUS_LIMIT, 10) : undefined,
    },
    failedAuth: {
      ttl: process.env.RATE_LIMIT_FAILED_AUTH_TTL ? parseInt(process.env.RATE_LIMIT_FAILED_AUTH_TTL, 10) : undefined,
      limit: process.env.RATE_LIMIT_FAILED_AUTH_LIMIT
        ? parseInt(process.env.RATE_LIMIT_FAILED_AUTH_LIMIT, 10)
        : undefined,
    },
    authenticated: {
      ttl: process.env.RATE_LIMIT_AUTHENTICATED_TTL
        ? parseInt(process.env.RATE_LIMIT_AUTHENTICATED_TTL, 10)
        : undefined,
      limit: process.env.RATE_LIMIT_AUTHENTICATED_LIMIT
        ? parseInt(process.env.RATE_LIMIT_AUTHENTICATED_LIMIT, 10)
        : undefined,
    },
    boxCreate: {
      ttl: process.env.RATE_LIMIT_BOX_CREATE_TTL ? parseInt(process.env.RATE_LIMIT_BOX_CREATE_TTL, 10) : undefined,
      limit: process.env.RATE_LIMIT_BOX_CREATE_LIMIT
        ? parseInt(process.env.RATE_LIMIT_BOX_CREATE_LIMIT, 10)
        : undefined,
    },
    boxLifecycle: {
      ttl: process.env.RATE_LIMIT_BOX_LIFECYCLE_TTL
        ? parseInt(process.env.RATE_LIMIT_BOX_LIFECYCLE_TTL, 10)
        : undefined,
      limit: process.env.RATE_LIMIT_BOX_LIFECYCLE_LIMIT
        ? parseInt(process.env.RATE_LIMIT_BOX_LIFECYCLE_LIMIT, 10)
        : undefined,
    },
    boxUsage: {
      ttl: process.env.RATE_LIMIT_BOX_USAGE_TTL ? parseInt(process.env.RATE_LIMIT_BOX_USAGE_TTL, 10) : undefined,
      limit: process.env.RATE_LIMIT_BOX_USAGE_LIMIT ? parseInt(process.env.RATE_LIMIT_BOX_USAGE_LIMIT, 10) : undefined,
    },
  },
  log: {
    console: {
      disabled: process.env.LOG_CONSOLE_DISABLED === 'true',
    },
    level: process.env.LOG_LEVEL || 'info',
    requests: {
      enabled: process.env.LOG_REQUESTS_ENABLED === 'true',
    },
  },
  defaultRegion: {
    id: process.env.DEFAULT_REGION_ID || 'us',
    name: process.env.DEFAULT_REGION_NAME || 'us',
    enforceQuotas: process.env.DEFAULT_REGION_ENFORCE_QUOTAS === 'true',
  },
  admin: {
    apiKey: process.env.ADMIN_API_KEY,
  },
  skipUserEmailVerification: process.env.SKIP_USER_EMAIL_VERIFICATION === 'true',
  // Whether a newly created non-default organization starts suspended until a
  // payment method exists. Separate from billingApiUrl on purpose: pointing the
  // dashboard at a billing service and demanding payment up front are different
  // decisions, and conflating them means any billing service — including one that
  // cannot register a card — locks every new organization out permanently.
  requirePaymentMethod: process.env.REQUIRE_PAYMENT_METHOD === 'true',
  apiKey: {
    prefix: process.env.API_KEY_PREFIX || 'blk',
    validationCacheTtlSeconds: parseInt(process.env.API_KEY_VALIDATION_CACHE_TTL_SECONDS || '10800', 10),
    userCacheTtlSeconds: parseInt(process.env.API_KEY_USER_CACHE_TTL_SECONDS || '60', 10),
  },
  runnerAuthCache: {
    enabled: process.env.ENABLE_RUNNER_AUTH_CACHE !== 'false',
  },
  apiModuleCache: {
    enabled: process.env.ENABLE_API_MODULE_CACHE !== 'false',
  },
  runnerDirectCreate: {
    enabled: process.env.RUNNER_DIRECT_CREATE_ENABLED !== 'false',
  },
  runnerHealthTimeout: parseInt(process.env.RUNNER_HEALTH_TIMEOUT_SECONDS || '3', 10),
  warmPool: {
    candidateLimit: parseInt(process.env.WARM_POOL_CANDIDATE_LIMIT || '300', 10),
  },
  boxOtel: {
    endpointUrl: process.env.BOX_OTEL_ENDPOINT_URL,
  },
  otel: {
    spanCiListenerEnabled: process.env.OTEL_SPAN_CI_LISTENER_ENABLE === 'true',
  },
  otelCollector: {
    apiKey: process.env.OTEL_COLLECTOR_API_KEY,
  },
  clickhouse: {
    url: process.env.CLICKHOUSE_READER_URL || process.env.CLICKHOUSE_URL,
    host: process.env.CLICKHOUSE_HOST,
    port: parseInt(process.env.CLICKHOUSE_PORT || '8123', 10),
    database: process.env.CLICKHOUSE_DATABASE || 'otel',
    username: process.env.CLICKHOUSE_USERNAME || 'default',
    password: process.env.CLICKHOUSE_PASSWORD,
    protocol: process.env.CLICKHOUSE_PROTOCOL || 'https',
  },
  boxActivity: {
    throttleTtlSeconds: parseInt(process.env.BOX_ACTIVITY_THROTTLE_TTL_SECONDS || '5', 10),
    flushBatchSize: parseInt(process.env.BOX_ACTIVITY_FLUSH_BATCH_SIZE || '1000', 10),
  },
  boxSync: {
    organizationActivityAsync: process.env.BOX_ORGANIZATION_ACTIVITY_ASYNC !== 'false',
    // How long a claimed startup job may sit without completing before a
    // runner reporting the box as started is allowed to close it out. This is
    // a backstop for a lost job-completion callback, not a fast path: raise it
    // if legitimate startups ever get closed out ahead of their own callback.
    startConfirmationStallSeconds: parseInt(process.env.BOX_SYNC_START_CONFIRMATION_STALL_SECONDS || '60', 10),
  },
  agentAccounts: {
    encryptionKeys: process.env.AGENT_ACCOUNT_ENCRYPTION_KEYS,
    // The account types this server offers besides ChatGPT and OpenAI, each once it has run real work.
    types: process.env.AGENT_ACCOUNT_TYPES?.split(',').map((type) => type.trim()),
    pairs: process.env.AGENT_ACCOUNT_PAIRS?.split(',').map((pair) => pair.trim()),
    // The relay, as an agent inside a Box reaches it: this API's `/api/agent-model/v1`.
    modelUrl: process.env.AGENT_MODEL_URL || undefined,
    // Where an API key is used. A local stack can name any server that speaks OpenAI's Responses API.
    openaiApiUrl: process.env.OPENAI_API_URL || undefined,
    openaiClientId: process.env.OPENAI_SIGN_IN_CLIENT_ID || undefined,
    openaiRedirectUri: process.env.OPENAI_SIGN_IN_REDIRECT_URI || undefined,
  },
  ci: {
    schedulerGeneration: process.env.CI_SCHEDULER_GENERATION,
    workerGroup: process.env.CI_WORKER_GROUP_NAME || 'boxlite-ci-runner',
    workerImage: process.env.CI_WORKER_IMAGE || 'ghcr.io/boxlite-ai/boxlite-jitbox:latest',
    ...ciWorkerResources(),
    githubOAuthClientId: process.env.CI_GITHUB_OAUTH_CLIENT_ID,
    githubOAuthClientSecret: process.env.CI_GITHUB_OAUTH_CLIENT_SECRET,
    githubWebhookSecret: process.env.CI_GITHUB_WEBHOOK_SECRET,
    githubClientId: process.env.CI_GITHUB_APP_CLIENT_ID,
    githubClientSecret: process.env.CI_GITHUB_APP_CLIENT_SECRET,
    githubAppSlug: process.env.CI_GITHUB_APP_SLUG,
    githubPrivateKey: process.env.CI_GITHUB_APP_PRIVATE_KEY,
    githubOrgClientId: process.env.CI_GITHUB_ORG_APP_CLIENT_ID,
    githubOrgClientSecret: process.env.CI_GITHUB_ORG_APP_CLIENT_SECRET,
    githubOrgAppSlug: process.env.CI_GITHUB_ORG_APP_SLUG,
    githubOrgPrivateKey: process.env.CI_GITHUB_ORG_APP_PRIVATE_KEY,
    githubOrgWebhookSecret: process.env.CI_GITHUB_ORG_WEBHOOK_SECRET,
    secretEncryptionKey: process.env.CI_SECRET_ENCRYPTION_KEY,
  },
  encryption: {
    key: process.env.ENCRYPTION_KEY,
    salt: process.env.ENCRYPTION_SALT,
  },
}

export { configuration }
