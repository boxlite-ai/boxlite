/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { extname, join } from 'node:path'
import { readdirSync, readFileSync, statSync, writeFileSync } from 'node:fs'

const PLACEHOLDER = '%BOXLITE_BASE_API_URL%'

/**
 * Rewrites the dashboard bundle's API base URL in place.
 *
 * This is a per-instance, not a per-process, task: it runs once in the entry
 * process before the role is chosen, so a single process and a cluster primary
 * both do it exactly once and no worker ever races the rewrite. It only
 * depends on `DASHBOARD_BASE_API_URL` and the production flag, both of which
 * read straight from the environment — the entry process deliberately loads no
 * configuration module, because the primary must stay free of anything that
 * opens a connection. Idempotent: a rewritten bundle contains no placeholder.
 */
export function replaceDashboardPlaceholders(): void {
  if (process.env.NODE_ENV !== 'production') return
  const baseUrl = process.env.DASHBOARD_BASE_API_URL || ''
  const dashboardDir = join(__dirname, '..', 'dashboard')
  const dashboardTextExtensions = new Set(['.html', '.js', '.css'])
  const replaceInDirectory = (dir: string) => {
    for (const file of readdirSync(dir)) {
      const filePath = join(dir, file)
      if (statSync(filePath).isDirectory()) {
        replaceInDirectory(filePath)
        continue
      }
      if (!dashboardTextExtensions.has(extname(filePath))) {
        continue
      }
      console.log(`Replacing ${PLACEHOLDER} in ${filePath}`)
      const fileContent = readFileSync(filePath, 'utf8')
      writeFileSync(filePath, fileContent.replaceAll(PLACEHOLDER, baseUrl))
    }
  }
  replaceInDirectory(dashboardDir)
}
