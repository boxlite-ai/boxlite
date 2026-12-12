/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */
import type { CaptureResult, PostHog } from 'posthog-js'
import { afterEach, describe, expect, it, vi } from 'vitest'
import {
  beforeSend,
  recordingOptions,
  refreshRecordingToken,
  startConsoleRecording,
  stopConsoleRecording,
  templateUrl,
} from './console-recording'

const event = (name: string, properties: Record<string, unknown> = {}): CaptureResult => ({
  uuid: 'u',
  event: name,
  properties,
  $set_once: { $initial_current_url: 'https://console.test/dashboard/apps/a1?token=secret' },
})
const fakePostHog = () => ({ set_config: vi.fn(), opt_in_capturing: vi.fn(), opt_out_capturing: vi.fn() })

describe('Console recording', () => {
  const relay = 'https://console.test/api/analytics/organizations/o1/posthog'
  afterEach(() => stopConsoleRecording(fakePostHog() as unknown as PostHog, 'https://us.posthog.com'))

  it('reduces page URLs to the route template', () => {
    expect(templateUrl('https://console.test/dashboard/apps/a1?token=secret#x')).toBe(
      'https://console.test/dashboard/apps/:appId',
    )
    expect(templateUrl('https://console.test/somewhere/else?q=1')).toBe('https://console.test')
    const mask = recordingOptions.session_recording?.maskCapturedNetworkRequestFn
    expect(mask?.({ name: 'https://console.test/dashboard/apps/a1?token=secret' } as never)).toEqual({
      name: 'https://console.test/dashboard/apps/:appId',
    })
  })

  it('pins masking that project settings cannot relax', () => {
    expect(recordingOptions).toMatchObject({
      disable_session_recording: true,
      enable_recording_console_log: false,
      session_recording: { maskAllInputs: true, maskTextSelector: '*', recordHeaders: false, recordBody: false },
    })
    expect(recordingOptions.session_recording?.blockSelector).toContain('.xterm')
  })

  it('drops every event until a grant starts recording', () => {
    expect(beforeSend(event('$snapshot'))).toBeNull()
    expect(beforeSend(event('$exception'))).toBeNull()
  })

  it('passes only recordings and scrubbed exceptions while granted', () => {
    startConsoleRecording(fakePostHog() as unknown as PostHog, relay, 'token')
    for (const name of ['$pageview', '$identify', '$groupidentify', '$feature_flag_called', '$opt_in'])
      expect(beforeSend(event(name))).toBeNull()
    expect(beforeSend(event('$snapshot', { $snapshot_data: [1] }))?.properties).toEqual({ $snapshot_data: [1] })
    const sent = beforeSend(
      event('$exception', {
        $current_url: 'https://console.test/dashboard/apps/a1?token=secret',
        $pathname: '/dashboard/apps/a1',
        $referrer: 'https://mail.example/inbox',
        $exception_steps: [{ message: 'clicked' }],
        $exception_list: [{ type: 'Error', value: 'GET https://console.test/api/x?key=abc failed' }],
      }),
    )
    expect(sent).toEqual({
      uuid: 'u',
      event: '$exception',
      timestamp: undefined,
      properties: {
        $current_url: 'https://console.test/dashboard/apps/:appId',
        $pathname: '/dashboard/apps/:appId',
        $exception_list: [{ type: 'Error', value: 'GET https://console.test/api/x failed' }],
      },
    })
  })

  it('moves every posthog-js host to the relay together with the token, and back', () => {
    const posthog = fakePostHog()
    startConsoleRecording(posthog as unknown as PostHog, relay, 'token')
    expect(posthog.set_config).toHaveBeenCalledWith(
      expect.objectContaining({
        api_host: relay,
        flags_api_host: relay,
        request_headers: { Authorization: 'Bearer token' },
        disable_session_recording: false,
      }),
    )
    expect(posthog.opt_in_capturing).toHaveBeenCalledWith({ captureEventName: false })
    stopConsoleRecording(posthog as unknown as PostHog, 'https://us.posthog.com')
    expect(posthog.set_config).toHaveBeenLastCalledWith({
      api_host: 'https://us.posthog.com',
      flags_api_host: 'https://us.posthog.com',
      request_headers: {},
      disable_session_recording: true,
      capture_exceptions: false,
    })
    expect(posthog.opt_out_capturing).toHaveBeenCalled()
    expect(beforeSend(event('$snapshot'))).toBeNull()
  })

  it('never attaches the token while PostHog is the host', () => {
    const posthog = fakePostHog()
    refreshRecordingToken(posthog as unknown as PostHog, 'token')
    expect(posthog.set_config).not.toHaveBeenCalled()
  })
})
