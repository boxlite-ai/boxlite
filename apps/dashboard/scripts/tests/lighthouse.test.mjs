/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import assert from 'node:assert/strict'
import { createRequire } from 'node:module'
import test from 'node:test'
import { budgets, fleetUrl, verifyReports } from '../lighthouse.mjs'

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
