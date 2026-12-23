/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import assert from 'node:assert/strict'
import { createRequire } from 'node:module'
import test from 'node:test'
import { budgets, fleetUrl, liveSummary, readMetrics, verifyReports } from '../lighthouse.mjs'

// Exercise the same assertion engine used by the pinned CLI.
const require = createRequire(import.meta.url)
const { getAllAssertionResults } = createRequire(require.resolve('@lhci/cli/src/cli.js'))(
  '@lhci/utils/src/assertions.js',
)

function reports() {
  return Array.from({ length: 5 }, () => ({
    requestedUrl: fleetUrl,
    finalUrl: fleetUrl,
    finalDisplayedUrl: fleetUrl,
    configSettings: { formFactor: 'mobile' },
    categories: { accessibility: { score: 1 }, performance: { score: 0.9 } },
    audits: {
      'user-timings': { details: { items: [{ name: 'boxlite-fleet-ready', timingType: 'Mark' }] } },
      'total-byte-weight': { numericValue: 819200 },
      'largest-contentful-paint': { numericValue: 4000 },
      'cumulative-layout-shift': { numericValue: 0.1 },
    },
  }))
}

test('live metrics require the exact Console shell URL and device, without the mock fleet marker', () => {
  const url = 'https://app.boxlite.ai/ci/dashboard-shell'
  const [report] = reports()
  delete report.audits['user-timings']
  assert.throws(() => readMetrics(report, 'mobile', url))
  report.requestedUrl = report.finalUrl = report.finalDisplayedUrl = url
  assert.throws(() => readMetrics(report, 'desktop', url))
  const sample = readMetrics(report, 'mobile', url)
  assert.throws(() => liveSummary([sample, sample]))
  assert.throws(() => liveSummary([sample, sample, {}]))
  report.finalDisplayedUrl = 'https://auth.boxlite.ai/'
  assert.throws(() => readMetrics(report, 'mobile', url))
  report.finalDisplayedUrl = url
  report.runtimeError = { code: 'ERRORED_DOCUMENT_REQUEST' }
  assert.throws(() => readMetrics(report, 'mobile', url))
})

test('production reports warn only for failing three-run medians', () => {
  const [report] = reports()
  const boundary = readMetrics(report, 'mobile', fleetUrl)
  report.audits['total-byte-weight'].numericValue++
  report.categories.accessibility.score = 0.99
  const outside = readMetrics(report, 'mobile', fleetUrl)
  assert.deepEqual(liveSummary([boundary, outside, boundary]), { medians: boundary, warnings: [] })
  assert.deepEqual(liveSummary([outside, boundary, outside]), {
    medians: outside,
    warnings: ['categories:accessibility', 'total-byte-weight'],
  })
})

test('all five navigations must measure the requested populated device', () => {
  const batch = reports()
  verifyReports(batch, 'mobile')
  assert.throws(() => verifyReports(batch.slice(1), 'mobile'))
  assert.throws(() => verifyReports(batch, 'desktop'))
  for (const invalidate of [
    (report) => {
      report.finalDisplayedUrl = 'http://127.0.0.1:4173/login'
    },
    (report) => {
      report.runtimeError = { message: 'timed out' }
    },
    (report) => {
      report.audits['user-timings'].details.items = []
    },
    (report) => {
      report.categories.accessibility.score = null
    },
    (report) => {
      report.audits['total-byte-weight'].numericValue = NaN
    },
    (report) => {
      delete report.audits['largest-contentful-paint']
    },
  ]) {
    const incomplete = reports()
    invalidate(incomplete[4])
    assert.throws(() => verifyReports(incomplete, 'mobile'))
  }
})

for (const [key, value, level] of [
  ['largest-contentful-paint', 4001, 'error'],
  ['cumulative-layout-shift', 0.101, 'error'],
  ['total-byte-weight', 819201, 'error'],
  ['accessibility', 0.99, 'error'],
  ['performance', 0.89, 'warn'],
]) {
  test(key + ' accepts the boundary and an outlier but flags a failing median', () => {
    const batch = reports()
    assert.deepEqual(getAllAssertionResults(budgets, batch), [])
    for (const index of [3, 0, 4]) {
      const { categories, audits } = batch[index]
      if (categories[key]) categories[key].score = value
      else audits[key].numericValue = value
      const violations = getAllAssertionResults(budgets, batch)
      assert.deepEqual(
        violations.map((result) => result.level),
        index === 4 ? [level] : [],
      )
    }
  })
}
