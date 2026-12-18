/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */
import { useEffect } from 'react'
import { usePostHog } from 'posthog-js/react'
import { useAuth } from 'react-oidc-context'
import { allowIdentity } from '@/lib/console-recording'
import { takeWebsiteVisitor } from '@/lib/website-visitor'

/**
 * Joins the signed-in person to their earlier boxlite.ai visits while usage analytics is on:
 * `identify` names the person, then `alias` merges the anonymous ID the website handed over
 * in `#bl_ph`. A saved "off" opts the client out, never identifies and drops the hand-off.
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
      takeWebsiteVisitor()
      posthog.opt_out_capturing()
      return
    }
    posthog.opt_in_capturing({ captureEventName: false })
    if (!sub) return
    if (posthog.get_distinct_id() !== sub) posthog.identify(sub, email ? { email } : undefined)
    const visitor = takeWebsiteVisitor()
    if (visitor && visitor !== sub) posthog.alias(visitor)
  }, [posthog, usage, sub, email])
}
