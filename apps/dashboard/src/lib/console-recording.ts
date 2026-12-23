/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */
import type { CaptureResult, PostHog, PostHogConfig } from 'posthog-js'
import { consolePage } from '@/hooks/useConsoleAnalytics'
import { errorFormatHeader, redactedErrorFormat } from '../../../shared/console-analytics'
import { replayMasking } from './replay-masking'

const identityEvents = new Set(['$identify', '$create_alias', '$groupidentify'])
const droppedProperties = [
  '$referrer',
  '$referring_domain',
  '$initial_referrer',
  '$initial_referring_domain',
  '$initial_current_url',
  '$exception_steps',
]
const errorTypes = ['TypeError', 'RangeError', 'ReferenceError', 'SyntaxError', 'URIError', 'AggregateError']
let recording = false
let reportsAllowed = false
// True while the account's usage analytics is on; `beforeSend` drops identity events otherwise.
let identityAllowed = false

/** Lets `$identify`, `$create_alias` and `$groupidentify` through while usage analytics is on. */
export function allowIdentity(allowed: boolean) {
  identityAllowed = allowed
}

/**
 * The first-party `/ingest` on the Console's own origin, which forwards posthog-js to PostHog.
 * Not the API host: it prefixes every path with `/api`, where the proxy does not exist.
 */
export function posthogProxy(): string {
  return globalThis.location.origin + '/ingest'
}

/** A page URL reduced to its origin and Console route template, such as `/dashboard/boxes/:boxId`. */
export function templateUrl(url: string): string {
  try {
    const { origin, pathname } = new URL(url, globalThis.location?.href)
    return origin + (consolePage(pathname) ?? '')
  } catch {
    return ''
  }
}

/** Recording options pinned in code, so PostHog project settings cannot widen what is captured. */
export const recordingOptions: Partial<PostHogConfig> = {
  disable_session_recording: true,
  enable_recording_console_log: false,
  session_recording: {
    ...replayMasking,
    captureCanvas: { recordCanvas: false },
    recordCrossOriginIframes: false,
    recordHeaders: false,
    recordBody: false,
    maskCapturedNetworkRequestFn: (request) => ({ ...request, name: templateUrl(request.name) }),
  },
}

// The recorder adds the whole SDK config, `request_headers` included, as this custom event.
const isRecordedConfig = (entry: { type?: number; data?: { tag?: string } }) =>
  entry?.type === 5 && entry.data?.tag === '$posthog_config'

function scrubPage(properties: Record<string, unknown>) {
  for (const key of Object.keys(properties)) if (key.startsWith('$session_entry_')) delete properties[key]
  for (const key of droppedProperties) delete properties[key]
  properties.$current_url = templateUrl(String(properties.$current_url ?? ''))
  properties.$pathname = consolePage(String(properties.$pathname ?? '')) ?? ''
}

/**
 * Passes identity events, snapshots and exceptions under their respective permissions,
 * with URLs reduced to templates. Identity events keep `$set` (such as email) and the website's
 * `$initial_utm_*` from `$set_once`; other events omit the person envelope, which carries first-visit URLs.
 */
export function beforeSend(event: CaptureResult | null): CaptureResult | null {
  if (!event) return null
  if (identityEvents.has(event.event)) {
    if (!identityAllowed) return null
    const properties = { ...event.properties }
    scrubPage(properties)
    const campaign = Object.entries(event.$set_once ?? {}).filter(([key]) => key.startsWith('$initial_utm_'))
    return {
      uuid: event.uuid,
      event: event.event,
      timestamp: event.timestamp,
      properties,
      ...(event.$set && { $set: event.$set }),
      ...(campaign.length && { $set_once: Object.fromEntries(campaign) }),
    }
  }
  if (!(recording && event.event === '$snapshot') && !(reportsAllowed && event.event === '$exception')) return null
  const properties = { ...event.properties }
  const sent = { uuid: event.uuid, event: event.event, timestamp: event.timestamp, properties }
  if (event.event === '$snapshot') {
    properties.$snapshot_data = properties.$snapshot_data?.filter?.((entry: never) => !isRecordedConfig(entry))
    return sent
  }
  scrubPage(properties)
  // Exception causes, stack frames and SDK metadata can all contain customer content.
  const { token, distinct_id, $session_id, $window_id, $current_url, $pathname, $exception_list } = properties
  const errors = Array.isArray($exception_list) ? $exception_list : []
  sent.properties = { token, distinct_id, $session_id, $window_id, $current_url, $pathname }
  sent.properties.$exception_list = errors.map((entry) => ({
    type: errorTypes.includes(entry?.type) ? entry.type : 'Error',
    value: '[redacted]',
  }))
  return sent
}

function relayHeaders(token: string) {
  return { Authorization: `Bearer ${token}`, [errorFormatHeader]: redactedErrorFormat }
}

/**
 * Sends recordings and unhandled errors through the API relay, which checks consent again.
 * posthog-js attaches `request_headers` to every request, so flags move to the relay too:
 * the bearer token must never reach PostHog.
 */
export function startConsoleRecording(
  posthog: PostHog,
  relay: string,
  token: string,
  permissions: { recording: boolean; reports: boolean },
) {
  recording = permissions.recording
  reportsAllowed = permissions.reports
  posthog.set_config({
    api_host: relay,
    flags_api_host: relay,
    request_headers: relayHeaders(token),
    request_batching: true,
    disable_session_recording: !recording,
    capture_exceptions: reportsAllowed && { capture_unhandled_errors: true, capture_unhandled_rejections: true },
  })
  posthog.opt_in_capturing({ captureEventName: false })
}

/** Refresh the bearer token only while using the authenticated relay. */
export function refreshRecordingToken(posthog: PostHog, token: string) {
  if (recording || reportsAllowed) posthog.set_config({ request_headers: relayHeaders(token) })
}

export function stopConsoleRecording(posthog: PostHog, host: string) {
  recording = false
  reportsAllowed = false
  posthog.set_config({
    api_host: host,
    flags_api_host: host,
    request_headers: {},
    request_batching: false,
    disable_session_recording: true,
    capture_exceptions: false,
  })
}
