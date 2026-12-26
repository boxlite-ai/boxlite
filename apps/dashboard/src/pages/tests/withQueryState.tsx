/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { NuqsTestingAdapter } from 'nuqs/adapters/testing'
import { NuqsAdapter } from 'nuqs/adapters/react-router/v6'
import { BrowserRouter } from 'react-router-dom'
import type { ReactNode } from 'react'

export function withQueryState(view: ReactNode) {
  return <NuqsTestingAdapter hasMemory>{view}</NuqsTestingAdapter>
}

export function withBrowserQueryState(view: ReactNode) {
  return (
    <BrowserRouter>
      <NuqsAdapter>{view}</NuqsAdapter>
    </BrowserRouter>
  )
}
