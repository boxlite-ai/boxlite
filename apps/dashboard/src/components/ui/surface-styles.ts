/*
 * Modified by BoxLite AI, 2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { buttonVariants } from './button'

const fade = 'motion-safe:animate-surface-in motion-safe:data-[state=closed]:animate-surface-out'

export const floatingSurface = `console-floating-surface z-50 rounded-surface border bg-popover text-popover-foreground ${fade}`
export const menuItem =
  'flex cursor-default select-none items-center rounded-control py-1.5 text-body outline-none transition-colors focus:bg-accent focus:text-accent-foreground focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-ring data-[disabled]:pointer-events-none data-[disabled]:opacity-50'

export const dialogOverlay = `fixed inset-0 z-50 bg-black/40 ${fade}`
export const dialogSurface = `console-dialog-surface fixed left-1/2 top-1/2 z-50 w-full max-w-[calc(100%-2rem)] -translate-x-1/2 -translate-y-1/2 gap-4 rounded-surface border bg-card p-5 ${fade}`
export const dialogClose = buttonVariants({ variant: 'quiet', size: 'icon-sm', className: 'absolute right-3 top-3' })
