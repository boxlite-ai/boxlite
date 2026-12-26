/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { useEffect, useState } from 'react'
import { LoaderCircle } from '@/components/ui/icon'

/** Let short waits finish quietly. Offer help on extended entry and initial inventory waits. */
export function LoadingStatus({ title, offerHelp = false }: { title: string; offerHelp?: boolean }) {
  const [showProgress, setShowProgress] = useState(false)
  const [showHelp, setShowHelp] = useState(false)

  useEffect(() => {
    const progress = setTimeout(() => setShowProgress(true), 900)
    const help = offerHelp ? setTimeout(() => setShowHelp(true), 5_000) : undefined
    return () => {
      clearTimeout(progress)
      clearTimeout(help)
    }
  }, [offerHelp])

  return (
    <span role="status" aria-atomic="true" className={showProgress ? 'workspace-progress' : 'sr-only'}>
      {showProgress && !showHelp && (
        <LoaderCircle aria-hidden="true" className="size-3.5 text-primary motion-safe:animate-spin" />
      )}
      {showHelp ? (
        <>
          Loading is taking longer than usual.
          <a
            href="mailto:support@boxlite.ai"
            className="inline-flex min-h-9 items-center font-bold text-primary underline underline-offset-2"
          >
            Contact support
          </a>
        </>
      ) : (
        title
      )}
    </span>
  )
}
