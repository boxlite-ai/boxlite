/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */
import type { CaptureResult, PostHog } from 'posthog-js'
import { afterEach, describe, expect, it, vi } from 'vitest'
import {
  allowIdentity,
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
  afterEach(() => {
    stopConsoleRecording(fakePostHog() as unknown as PostHog, 'https://us.posthog.com')
    allowIdentity(false)
  })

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

  it('drops every event until recording starts', () => {
    expect(beforeSend(event('$snapshot'))).toBeNull()
    expect(beforeSend(event('$exception'))).toBeNull()
  })

  it('passes snapshots when reports are declined', () => {
    startConsoleRecording(fakePostHog() as unknown as PostHog, relay, 'token', { recording: true, reports: false })
    expect(beforeSend(event('$snapshot', { $snapshot_data: [1] }))?.properties).toEqual({ $snapshot_data: [1] })
    expect(beforeSend(event('$exception'))).toBeNull()
  })

  it('reports error categories without leaking exception text or chained causes', () => {
    startConsoleRecording(fakePostHog() as unknown as PostHog, relay, 'token', { recording: true, reports: true })
    for (const name of ['$pageview', '$identify', '$groupidentify', '$feature_flag_called', '$opt_in'])
      expect(beforeSend(event(name))).toBeNull()
    expect(beforeSend(event('$snapshot', { $snapshot_data: [1] }))?.properties).toEqual({ $snapshot_data: [1] })
    const sent = beforeSend(
      event('$exception', {
        $current_url: 'https://console.test/dashboard/apps/a1?token=secret',
        $pathname: '/dashboard/apps/a1',
        $referrer: 'https://mail.example/inbox',
        $exception_steps: [{ message: 'clicked' }],
        token: 'project',
        distinct_id: 'user',
        $exception_message: 'secret',
        $exception_list: [
          { type: 'TypeError', value: 'private message', stacktrace: { frames: [{ filename: 'private' }] } },
          { type: 'customer name', value: 'GET https://console.test/api/x?key=abc failed' },
        ],
      }),
    )
    expect(sent).toEqual({
      uuid: 'u',
      event: '$exception',
      timestamp: undefined,
      properties: {
        $current_url: 'https://console.test/dashboard/apps/:appId',
        $pathname: '/dashboard/apps/:appId',
        token: 'project',
        distinct_id: 'user',
        $exception_list: [
          { type: 'TypeError', value: '[redacted]' },
          { type: 'Error', value: '[redacted]' },
        ],
      },
    })
  })

  it('drops the recorded SDK config and person properties from recordings', () => {
    startConsoleRecording(fakePostHog() as unknown as PostHog, relay, 'token', { recording: true, reports: false })
    const meta = { type: 4, data: { href: 'https://console.test/dashboard/apps/:appId' } }
    const config = {
      type: 5,
      data: { tag: '$posthog_config', payload: { config: { request_headers: { Authorization: 'Bearer token' } } } },
    }
    const sent = beforeSend({ ...event('$snapshot', { $snapshot_data: [meta, config] }), $set: { plan: 'x' } })
    expect(sent).toEqual({
      uuid: 'u',
      event: '$snapshot',
      timestamp: undefined,
      properties: { $snapshot_data: [meta] },
    })
    expect(JSON.stringify(sent)).not.toContain('Bearer')
  })

  it('drops session entry URLs and referrers from exceptions', () => {
    startConsoleRecording(fakePostHog() as unknown as PostHog, relay, 'token', { recording: true, reports: true })
    const sent = beforeSend(
      event('$exception', {
        $session_entry_url: 'https://console.test/dashboard/apps/a1?token=secret',
        $session_entry_referrer: 'https://mail.example/inbox',
        $session_entry_utm_source: 'mail',
      }),
    )
    expect(Object.keys(sent?.properties ?? {}).filter((key) => key.startsWith('$session_entry_'))).toEqual([])
  })

  it('moves every posthog-js host to the relay together with the token, and back', () => {
    const posthog = fakePostHog()
    startConsoleRecording(posthog as unknown as PostHog, relay, 'token', { recording: true, reports: false })
    expect(posthog.set_config).toHaveBeenCalledWith(
      expect.objectContaining({
        api_host: relay,
        flags_api_host: relay,
        request_headers: { Authorization: 'Bearer token', 'X-BoxLite-Error-Format': 'redacted-v1' },
        disable_session_recording: false,
      }),
    )
    expect(posthog.opt_in_capturing).toHaveBeenCalledWith({ captureEventName: false })
    stopConsoleRecording(posthog as unknown as PostHog, 'https://us.posthog.com')
    expect(posthog.set_config).toHaveBeenLastCalledWith({
      api_host: 'https://us.posthog.com',
      flags_api_host: 'https://us.posthog.com',
      request_headers: {},
      request_batching: false,
      disable_session_recording: true,
      capture_exceptions: false,
    })
    expect(posthog.opt_out_capturing).not.toHaveBeenCalled()
    expect(beforeSend(event('$snapshot'))).toBeNull()
  })

  it('passes identity events only while usage is on, keeping email and campaign fields', () => {
    const identify = {
      ...event('$identify', {
        $anon_distinct_id: 'a1',
        $current_url: 'https://console.test/dashboard/apps/a1?token=secret',
        $referrer: 'https://mail.example/inbox',
      }),
      $set: { email: 'ana@example.com' },
      $set_once: {
        $initial_utm_source: 'launch',
        $initial_current_url: 'https://boxlite.ai/pricing?token=secret',
      },
    }
    expect(beforeSend(identify)).toBeNull()
    allowIdentity(true)
    expect(beforeSend(identify)).toEqual({
      uuid: 'u',
      event: '$identify',
      timestamp: undefined,
      properties: {
        $anon_distinct_id: 'a1',
        $current_url: 'https://console.test/dashboard/apps/:appId',
        $pathname: '',
      },
      $set: { email: 'ana@example.com' },
      $set_once: { $initial_utm_source: 'launch' },
    })
    expect(beforeSend(event('$groupidentify'))?.event).toBe('$groupidentify')
    expect(beforeSend(event('$pageview'))).toBeNull()
    expect(beforeSend(event('$snapshot'))).toBeNull()
  })

  it('never attaches the token while PostHog is the host', () => {
    const posthog = fakePostHog()
    refreshRecordingToken(posthog as unknown as PostHog, 'token')
    expect(posthog.set_config).not.toHaveBeenCalled()
  })
})
