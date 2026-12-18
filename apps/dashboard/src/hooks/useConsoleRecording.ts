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

const loadExtensions = () =>
  Promise.all([import('posthog-js/dist/posthog-recorder'), import('posthog-js/dist/exception-autocapture')])

/** Records masked sessions and unhandled errors while `enabledFrom` reports a current grant. */
export function useConsoleRecording(organizationId: string, enabledFrom: string | null | undefined) {
  const posthog = usePostHog()
  const { apiUrl, posthog: settings } = useConfig()
  const token = useAuth().user?.access_token
  const latestToken = useRef(token)
  latestToken.current = token
  // When recording stops, posthog-js returns to the first-party proxy.
  const host = settings?.host && posthogProxy(apiUrl)
  const active = !!(posthog && host && enabledFrom)

  useEffect(() => {
    if (!active || !posthog || !host) return
    let live = true
    let started = false
    const relay = `${apiUrl}/analytics/organizations/${encodeURIComponent(organizationId)}/posthog`
    void loadExtensions()
      .then(() => {
        if (!live || !latestToken.current) return
        startConsoleRecording(posthog, relay, latestToken.current)
        started = true
      })
      .catch(() => {})
    return () => {
      live = false
      if (started) stopConsoleRecording(posthog, host)
    }
  }, [active, posthog, host, apiUrl, organizationId])

  useEffect(() => {
    if (posthog && token) refreshRecordingToken(posthog, token)
  }, [posthog, token])
}
