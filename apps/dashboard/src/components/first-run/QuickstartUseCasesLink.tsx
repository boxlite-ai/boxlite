/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { useContext, useEffect, useRef } from 'react'
import { useAuth } from 'react-oidc-context'
import { BOXLITE_USE_CASES_URL } from '@/constants/ExternalLinks'
import { ConsoleUsageEnabled, recordQuickstartUseCasesVisible } from '@/hooks/useConsoleAnalytics'
import { quickstartUseCasesGroup } from '@/lib/quickstart/use-cases'

export function QuickstartUseCasesLink() {
  const group = quickstartUseCasesGroup(useAuth().user?.profile.sub)
  const enabled = useContext(ConsoleUsageEnabled)
  const link = useRef<HTMLAnchorElement>(null)

  useEffect(() => {
    const target = link.current
    if (!enabled || !target || typeof IntersectionObserver === 'undefined') return

    // A background tab can intersect the viewport before the user returns to it.
    let active = true
    const observer = new IntersectionObserver(
      (entries) => {
        if (
          !active ||
          document.hidden ||
          !entries.some((entry) => entry.isIntersecting && entry.intersectionRatio >= 0.01)
        )
          return
        stop()
        recordQuickstartUseCasesVisible()
      },
      { threshold: 0.01 },
    )
    const refresh = () => {
      observer.disconnect()
      if (!document.hidden) observer.observe(target)
    }
    function stop() {
      active = false
      observer.disconnect()
      document.removeEventListener('visibilitychange', refresh)
    }
    document.addEventListener('visibilitychange', refresh)
    refresh()
    return stop
  }, [enabled, group])

  if (group !== 'link') return null
  return (
    <a
      ref={link}
      href={BOXLITE_USE_CASES_URL}
      target="_blank"
      rel="noopener noreferrer"
      data-console-action="quickstart_use_cases_clicked"
      className="inline-flex min-h-11 w-fit items-center gap-1 text-body font-medium text-brand underline-offset-4 hover:underline focus-visible:outline focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-brand"
    >
      Explore use cases <span aria-hidden="true">↗</span>
    </a>
  )
}
