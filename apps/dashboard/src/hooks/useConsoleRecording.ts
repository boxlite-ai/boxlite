/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */
import { useEffect, useRef } from 'react'
import { usePostHog } from 'posthog-js/react'
import { useAuth } from 'react-oidc-context'
import {
  posthogProxy,
  refreshRecordingToken,
  startConsoleRecording,
  stopConsoleRecording,
} from '@/lib/console-recording'
import { useConfig } from './useConfig'

const loadExtensions = (reports: boolean) =>
  Promise.all([import('posthog-js/dist/posthog-recorder'), reports && import('posthog-js/dist/exception-autocapture')])

/** The scoped recording decision and explicit error grant come from the same API read. */
export function useConsoleRecording(organizationId: string, recording: boolean, reports: boolean) {
  const posthog = usePostHog()
  const { apiUrl, posthog: settings } = useConfig()
  const token = useAuth().user?.access_token
  const latestToken = useRef(token)
  // When recording stops, posthog-js returns to the first-party proxy.
  const host = settings?.host && posthogProxy()
  const active = recording && !!token

  useEffect(() => {
    latestToken.current = token
    if (posthog && token) refreshRecordingToken(posthog, token)
  }, [posthog, token])

  useEffect(() => {
    if (!active || !posthog || !host) return
    let live = true
    let started = false
    const relay = `${apiUrl}/analytics/organizations/${encodeURIComponent(organizationId)}/posthog`
    void loadExtensions(reports)
      .then(() => {
        if (!live || !latestToken.current) return
        startConsoleRecording(posthog, relay, latestToken.current, reports)
        started = true
      })
      .catch(() => {})
    return () => {
      live = false
      if (started) stopConsoleRecording(posthog, host)
    }
  }, [active, reports, posthog, host, apiUrl, organizationId])
}
