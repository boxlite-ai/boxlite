/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */
import { useEffect } from 'react'
import { usePostHog } from 'posthog-js/react'
import { useAuth } from 'react-oidc-context'
import { allowIdentity } from '@/lib/console-recording'

/**
 * Joins the signed-in person to their earlier boxlite.ai visits while usage analytics is on.
 * posthog-js reads the website's anonymous ID from the shared `.boxlite.ai` cookie, so the first
 * `identify` merges those visits. A saved "off" opts the client out and never identifies.
 */
export function useConsoleIdentity(usage: boolean | undefined) {
  const posthog = usePostHog()
  const profile = useAuth().user?.profile
  const sub = profile?.sub
  const email = profile?.email
  useEffect(() => {
    if (!posthog || usage === undefined) return
    allowIdentity(usage)
    if (!usage) {
      posthog.opt_out_capturing()
      return
    }
    posthog.opt_in_capturing({ captureEventName: false })
    if (sub && posthog.get_distinct_id() !== sub) posthog.identify(sub, email ? { email } : undefined)
  }, [posthog, usage, sub, email])
}
