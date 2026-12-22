/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { createRoot } from 'react-dom/client'
import LoadingFallback from './components/LoadingFallback'

// The public frame can paint while the authenticated application downloads.
const root = createRoot(document.getElementById('root') as HTMLElement)
root.render(<LoadingFallback />)
void import('./main').then(({ mountConsole }) => mountConsole(root))
