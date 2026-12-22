/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { useState } from 'react'
import { UserRound } from '@/components/ui/icon'
import { cn } from '@/lib/utils'

export function accountInitials(name: string) {
  return name
    .trim()
    .split(/\s+/)
    .filter(Boolean)
    .slice(0, 2)
    .map((word) => Array.from(word)[0])
    .join('')
    .toUpperCase()
}

/** Key by account and URL at the caller so old image events cannot cross identities. */
export function AccountAvatar({ src, initials }: { src?: string; initials: string }) {
  const [status, setStatus] = useState<'loading' | 'loaded' | 'failed'>('loading')

  return (
    <span
      aria-hidden="true"
      className="relative flex size-7 shrink-0 items-center justify-center overflow-hidden rounded-full bg-sidebar-accent text-meta font-semibold text-sidebar-accent-foreground"
    >
      {status !== 'loaded' && (initials || <UserRound className="size-4" />)}
      {src && status !== 'failed' && (
        <img
          src={src}
          alt=""
          className={cn('absolute inset-0 h-full w-full object-cover', status !== 'loaded' && 'invisible')}
          onLoad={() => setStatus('loaded')}
          onError={() => setStatus('failed')}
        />
      )}
    </span>
  )
}
