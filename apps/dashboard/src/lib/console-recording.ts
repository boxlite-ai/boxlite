/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */
import type { CaptureResult, PostHog, PostHogConfig } from 'posthog-js'
import { consolePage } from '@/hooks/useConsoleAnalytics'

const forwardedEvents = new Set(['$snapshot', '$exception'])
const droppedProperties = [
  '$referrer',
  '$referring_domain',
  '$initial_referrer',
  '$initial_referring_domain',
  '$initial_current_url',
  '$exception_steps',
]
const urlSuffix = /(https?:\/\/[^\s?#'"]+)[?#][^\s'"]*/g
// True only between a verified grant and its end; `beforeSend` drops everything else.
let granted = false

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
    maskAllInputs: true,
    maskTextSelector: '*',
    blockSelector: '.xterm, iframe, canvas, video',
    captureCanvas: { recordCanvas: false },
    recordCrossOriginIframes: false,
    recordHeaders: false,
    recordBody: false,
    maskCapturedNetworkRequestFn: (request) => ({ ...request, name: templateUrl(request.name) }),
  },
}

/** Passes only recordings and exceptions, only while granted, with URLs reduced to templates. */
export function beforeSend(event: CaptureResult | null): CaptureResult | null {
  if (!granted || !event || !forwardedEvents.has(event.event)) return null
  if (event.event !== '$exception') return event
  const properties = { ...event.properties }
  for (const key of droppedProperties) delete properties[key]
  properties.$current_url = templateUrl(String(properties.$current_url ?? ''))
  properties.$pathname = consolePage(String(properties.$pathname ?? '')) ?? ''
  properties.$exception_list = properties.$exception_list?.map((entry: { value?: string }) => ({
    ...entry,
    value: entry.value?.replace(urlSuffix, '$1'),
  }))
  return { uuid: event.uuid, event: event.event, timestamp: event.timestamp, properties }
}

/**
 * Sends recordings and unhandled errors through the API relay, which checks consent again.
 * posthog-js attaches `request_headers` to every request, so flags move to the relay too:
 * the bearer token must never reach PostHog.
 */
export function startConsoleRecording(posthog: PostHog, relay: string, token: string) {
  granted = true
  posthog.set_config({
    api_host: relay,
    flags_api_host: relay,
    request_headers: { Authorization: `Bearer ${token}` },
    disable_session_recording: false,
    capture_exceptions: { capture_unhandled_errors: true, capture_unhandled_rejections: true },
  })
  posthog.opt_in_capturing({ captureEventName: false })
}

/** Replaces the relay's bearer token; ignored unless recording. */
export function refreshRecordingToken(posthog: PostHog, token: string) {
  if (granted) posthog.set_config({ request_headers: { Authorization: `Bearer ${token}` } })
}

export function stopConsoleRecording(posthog: PostHog, host: string) {
  granted = false
  posthog.set_config({
    api_host: host,
    flags_api_host: host,
    request_headers: {},
    disable_session_recording: true,
    capture_exceptions: false,
  })
  posthog.opt_out_capturing()
}
