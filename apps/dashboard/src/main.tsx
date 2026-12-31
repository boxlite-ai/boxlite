/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { NuqsAdapter } from 'nuqs/adapters/react-router/v6'
import React, { Suspense } from 'react'
import type { Root } from 'react-dom/client'
import { ErrorBoundary } from 'react-error-boundary'
import { BrowserRouter } from 'react-router-dom'
import App from './App'
import { ErrorBoundaryFallback } from './components/ErrorBoundaryFallback'
import LoadingFallback from './components/LoadingFallback'
import { PostHogProviderWrapper } from './components/PostHogProviderWrapper'
import { ThemeProvider } from './contexts/ThemeContext'
import { ConfigProvider } from './providers/ConfigProvider'
import { QueryProvider } from './providers/QueryProvider'
import { captureSignupEntry } from './lib/signup-attribution'
import { rememberFailedLoads } from './lib/stale-build'
import { captureWebsiteVisitor } from './lib/website-visitor'

// The visitor hand-off goes first: it removes `bl_ph` and leaves `#bl_referrer` for attribution.
captureWebsiteVisitor()
captureSignupEntry()
rememberFailedLoads()

async function enableMocking() {
  if (import.meta.env.VITE_ENABLE_MOCKING !== 'true') {
    return
  }

  const { worker } = await import('./mocks/browser')
  return worker.start({ quiet: true })
}

export async function mountConsole(root: Root) {
  await enableMocking()
  root.render(
    <React.StrictMode>
      <ErrorBoundary FallbackComponent={ErrorBoundaryFallback}>
        <QueryProvider>
          <ThemeProvider>
            <Suspense fallback={<LoadingFallback />}>
              <ConfigProvider>
                <BrowserRouter>
                  <PostHogProviderWrapper>
                    <NuqsAdapter>
                      <App />
                    </NuqsAdapter>
                  </PostHogProviderWrapper>
                </BrowserRouter>
              </ConfigProvider>
            </Suspense>
          </ThemeProvider>
        </QueryProvider>
      </ErrorBoundary>
    </React.StrictMode>,
  )
}
