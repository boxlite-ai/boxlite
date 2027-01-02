/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { ArrowLeft } from '@/components/ui/icon'
import { cn } from '@/lib/utils'
import type { ComponentProps } from 'react'
import { Link } from 'react-router-dom'

/** Returns from a resource's page to the list named by its children. */
export function BackLink({ className, children, ...props }: ComponentProps<typeof Link>) {
  return (
    <Link
      className={cn(
        'inline-flex min-h-6 w-fit flex-none items-center gap-2 text-meta text-muted-foreground transition-colors hover:text-foreground',
        className,
      )}
      {...props}
    >
      <ArrowLeft className="size-3.5" aria-hidden="true" />
      {children}
    </Link>
  )
}
