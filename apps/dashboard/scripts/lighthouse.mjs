/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import assert from 'node:assert/strict'
import { execFile } from 'node:child_process'
import { mkdir, readFile, writeFile } from 'node:fs/promises'
import { createRequire } from 'node:module'
import { join } from 'node:path'
import { promisify } from 'node:util'

const require = createRequire(import.meta.url)
const runs = 5
export const fleetUrl = 'http://127.0.0.1:4173/dashboard/boxes?preview=fleet'

export const budgets = {
  aggregationMethod: 'median',
  assertions: {
    'categories:accessibility': ['error', { minScore: 1 }],
    'categories:performance': ['warn', { minScore: 0.9 }],
    'largest-contentful-paint': ['error', { maxNumericValue: 4000 }],
    'cumulative-layout-shift': ['error', { maxNumericValue: 0.1 }],
    'total-byte-weight': ['error', { maxNumericValue: 800 * 1024 }],
  },
}

// LHCI discards missing numeric values when aggregating. Validate each navigation first.
export function readMetrics(report, device, url) {
  assert.ok(!report.runtimeError, 'Lighthouse navigation failed')
  assert.ok(report.finalUrl === url && report.finalDisplayedUrl === url, 'Unexpected Lighthouse destination')
  assert.equal(report.configSettings.formFactor, device)
  const metrics = {}
  for (const key of Object.keys(budgets.assertions)) {
    const value = key.startsWith('categories:')
      ? report.categories[key.split(':')[1]]?.score
      : report.audits[key]?.numericValue
    assert.ok(Number.isFinite(value), 'Invalid Lighthouse metric ' + key)
    metrics[key] = value
  }
  return metrics
}

export function liveSummary(samples) {
  assert.equal(samples.length, 3, 'Incomplete production collection')
  const medians = {}
  const warnings = []
  for (const [key, [, limit]] of Object.entries(budgets.assertions)) {
    const values = samples.map((sample) => sample[key])
    assert.ok(values.every(Number.isFinite), 'Incomplete production metric ' + key)
    const median = values.sort((a, b) => a - b)[1]
    medians[key] = median
    if (limit.minScore !== undefined ? median < limit.minScore : median > limit.maxNumericValue) warnings.push(key)
  }
  return { medians, warnings }
}

export function verifyReports(reports, device) {
  assert.equal(reports.length, runs, 'Incomplete Lighthouse collection')
  for (const report of reports) {
    readMetrics(report, device, fleetUrl)
    const timings = report.audits['user-timings'].details.items
    assert.ok(
      timings.some((item) => item.name === 'boxlite-fleet-ready' && item.timingType === 'Mark'),
      'Missing fleet',
    )
  }
}

export async function auditDevice(output, device, chromePath) {
  const cwd = join(output, device)
  await mkdir(cwd, { recursive: true })
  // The Linux runner mounts a 64 MiB /dev/shm. Use Chrome's disk-backed fallback.
  const settings = { onlyCategories: ['performance', 'accessibility'], chromeFlags: '--disable-dev-shm-usage' }
  if (device === 'desktop') settings.preset = 'desktop'
  const ci = {
    collect: { url: [fleetUrl], chromePath, numberOfRuns: runs, settings },
    assert: budgets,
    upload: { target: 'filesystem', outputDir: 'reports' },
  }
  await writeFile(join(cwd, 'lighthouserc.json'), JSON.stringify({ ci }))
  console.log('Auditing', device)
  const args = [require.resolve('@lhci/cli/src/cli.js'), 'autorun', '--failOnUploadFailure']
  const result = await promisify(execFile)(process.execPath, args, { cwd }).catch((error) => error)
  console.log(result.stdout, result.stderr)
  if (result instanceof Error) throw new Error(device + ' Lighthouse checks failed: ' + result.message)
  const read = async (path) => JSON.parse(await readFile(join(cwd, path), 'utf8'))
  const manifest = await read('reports/manifest.json')
  const reports = await Promise.all(manifest.map((entry) => readFile(entry.jsonPath, 'utf8').then(JSON.parse)))
  verifyReports(reports, device)
}
