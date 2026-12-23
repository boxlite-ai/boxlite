/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { NuqsTestingAdapter } from 'nuqs/adapters/testing'
import type { ReactNode } from 'react'

export function withQueryState(view: ReactNode) {
  return <NuqsTestingAdapter hasMemory>{view}</NuqsTestingAdapter>
}
