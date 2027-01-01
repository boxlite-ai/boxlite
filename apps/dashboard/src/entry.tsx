/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { createRoot } from 'react-dom/client'
import LoadingFallback from './components/LoadingFallback'
import { configQuery } from './hooks/queries/configQuery'
import { isSignInHistoryReturn } from './lib/sign-in-history'
import { queryClient } from './providers/QueryProvider'

// The public frame can paint while the authenticated application downloads.
const root = createRoot(document.getElementById('root') as HTMLElement)
root.render(<LoadingFallback />)
// Mock builds must start their service worker before the first API request.
if (import.meta.env.VITE_ENABLE_MOCKING !== 'true' && !isSignInHistoryReturn()) {
  void queryClient.prefetchQuery(configQuery)
}
export const ready = import('./main').then(({ mountConsole }) => {
  // A query that throws to the error boundary won't retry a cached failure on mount.
  if (queryClient.getQueryState(configQuery.queryKey)?.status === 'error') {
    queryClient.removeQueries({ queryKey: configQuery.queryKey, exact: true })
  }
  return mountConsole(root)
})
