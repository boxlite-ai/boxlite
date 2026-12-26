/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { reconcileServerEvents as run } from './server-reconciliation'
const scope = { environment: 'prod', from: 100, to: 200 }
const base = { environment: 'prod', org: 'org-secret', at: 120 }
const attempt = 'ee5bc2a1-2803-427b-a2eb-6958c6c019da'
const success = { ...base, event: 'box.create', activity_schema: '1', correlation: 'box-secret', outcome: 'success' }
const requested = { ...success, at: 110, outcome: 'requested', actor: 'user', auth: 'api_key', user: 'actor-secret' }
const card = { ...base, kind: 'card_bound', id: 'binding-secret' }
const trial = { ...base, kind: 'trial_started', id: 'trial-secret', forced: false }
const payment = {
  ...base,
  id: 'charge-secret',
  kind: 'payment',
  purpose: 'subscription',
  status: 'succeeded',
  invoice: 'invoice-secret',
  providerCharged: true,
  amountMinor: 500,
  path: 'direct',
}
const intent = { ...base, attempt, at: 105, tracking_version: 2, operation: 'change_plan' }

describe('server evidence reconciliation', () => {
  it('requires evidence from each source and keeps observed empty sources separate', () => {
    expect(run({ ...scope, intents: [intent] })).toMatchObject({
      cards: null,
      trials: null,
      payments: null,
      boxes: { matched: null, server: null, posthog: null },
    })
    expect(run({ ...scope, server: [], cards: [], payments: [] })).toMatchObject({
      cards: { unique: 0 },
      payments: { unique: 0, firstPaidOrganizations: null },
      boxes: { server: { unique: 0 }, matched: null },
    })
  })
  it('matches keys, not equal totals, and does not confuse a requested creation with success', () => {
    const report = run({
      ...scope,
      server: [requested, success, success, { ...success, org: 'another' }, { ...requested, correlation: 'pending' }],
      posthog: [success, { ...success, correlation: 'different' }],
    })
    expect(report.boxes).toEqual({
      server: { notifications: 3, unique: 2, repeats: 1, missingRequest: 1, unattributed: 1, apiKey: 1 },
      posthog: { notifications: 2, unique: 2, repeats: 0, missingRequest: 2, unattributed: 2, apiKey: 0 },
      matched: 1,
      serverOnly: 1,
      posthogOnly: 1,
    })
    expect(JSON.stringify(report)).not.toContain('secret')
  })
  it.each([{ user: 'other' }, { actor: 'platform' }, { at: 130 }, { user: undefined }])(
    'does not infer an operator from conflicting requests %j',
    (change) => {
      expect(run({ ...scope, server: [success, requested, { ...requested, ...change }] }).boxes.server).toMatchObject({
        unique: 1,
        unattributed: 1,
        apiKey: 0,
      })
    },
  )
  it('matches a preceding request across midnight but does not count an older success replay', () => {
    const server = [
      { ...requested, at: 90 },
      { ...success, at: 100 },
      { ...success, at: 200, correlation: 'later' },
    ]
    expect(run({ ...scope, server }).boxes.server?.apiKey).toBe(1)
    expect(run({ ...scope, server: [...server, { ...success, at: 95 }] }).boxes.server?.unique).toBe(0)
  })
  it('separates a binding, a trial and a real charge under repeated delivery', () => {
    const report = run({
      ...scope,
      cards: [card, card],
      trials: [trial, trial, { ...trial, id: 'forced', forced: true }],
      payments: [payment, payment],
    })
    for (const fact of [report.cards, report.trials, report.payments])
      expect(fact).toMatchObject({ unique: 1, repeats: 1, organizations: 1 })
    expect(report.payments?.direct).toBe(1)
    expect(JSON.stringify(report)).not.toContain('secret')
  })
  it('checks conflicting trial eligibility and card timestamps before filtering', () => {
    const result = run({ ...scope, cards: [card, { ...card, at: 90 }], trials: [trial, { ...trial, forced: true }] })
    for (const summary of [result.cards, result.trials]) expect(summary).toMatchObject({ unique: 0, conflicts: 1 })
  })
  it('only credits the matching operation at or before the receipt', () => {
    const intents = [
      { ...intent, operation: 'add_card' },
      { ...intent, at: 125 },
    ]
    const result = run({ ...scope, intents, cards: [{ ...card, attempt }], trials: [{ ...trial, attempt }] })
    expect(result.cards?.attribution).toEqual({ exact: 1, organizationOnly: 0, unmatched: 0 })
    expect(result.trials?.attribution).toEqual({ exact: 0, organizationOnly: 1, unmatched: 0 })
  })
  it('keeps unknown paths separate from direct charges and renewals', () => {
    const payments = [
      { ...payment, path: 'unknown' },
      { ...payment, id: 'renew', invoice: 'next', path: 'other' },
    ]
    expect(run({ ...scope, payments }).payments).toMatchObject({
      direct: 0,
      trialConversions: 0,
      unresolvedPath: 1,
      other: 1,
    })
  })
  it.each([
    { purpose: 'top_up' },
    { purpose: 'verification' },
    { purpose: 'other' },
    { amountMinor: 0 },
    { amountMinor: -1 },
    { providerCharged: false },
    { invoice: undefined },
    { status: 'refunded' },
    { status: 'pending' },
    { status: 'disputed' },
    { status: 'failed' },
  ])('excludes non-settlement %j', (change) => {
    expect(
      run({ ...scope, cards: [card], trials: [trial], payments: [{ ...payment, ...change }] }).payments?.unique,
    ).toBe(0)
  })
  it('quarantines two different successful charges for the same invoice or conflicting snapshots of a charge', () => {
    for (const other of [
      { ...payment, id: 'second' },
      { ...payment, status: 'refunded' },
    ]) {
      const input = { ...scope, allPaymentHistory: true, payments: [payment, other, other] }
      const result = run(input).payments
      expect(result).toMatchObject({ unique: 0, conflicts: 1, firstPaidOrganizations: null })
      expect(run({ ...input, payments: input.payments.reverse() }).payments).toEqual(result)
    }
  })
  it('quarantines competing invoices even if one successful charge also has conflicting versions', () => {
    const rows = [payment, { ...payment, amountMinor: 550 }, { ...payment, id: 'second' }, { ...payment, org: 'two' }]
    for (const payments of [rows, [...rows].reverse()]) {
      expect(run({ ...scope, allPaymentHistory: true, payments })).toMatchObject({
        payments: { unique: 1, organizations: 1, direct: 1, conflicts: 2, firstPaidOrganizations: null },
        paymentReview: { status: 'partial' },
      })
    }
  })
  it('keeps verified invoices visible when the source flags unresolved charges', () => {
    const unresolvedCharges = { inWindow: 1, undated: 2 }
    const input = { ...scope, allPaymentHistory: true, unresolvedCharges }
    expect(run({ ...input, payments: [payment] })).toMatchObject({
      payments: { unique: 1, firstPaidOrganizations: null },
      paymentReview: { status: 'partial', ...unresolvedCharges },
    })
    expect(run({ ...input, payments: [] })).toMatchObject({
      payments: null,
      paymentReview: { status: 'partial', ...unresolvedCharges },
    })
    expect(run(scope)).toMatchObject({ paymentReview: { status: 'unavailable' } })
    expect(run({ ...scope, payments: [] })).toMatchObject({ paymentReview: { status: 'complete' } })
  })
  it('requires historical coverage for first paid and deduplicates at organization grain', () => {
    const payments = [
      payment,
      { ...payment, id: 'later', invoice: 'next', at: 180, path: 'other' },
      { ...payment, org: 'two', path: 'trial_conversion' },
    ]
    expect(run({ ...scope, payments }).payments?.firstPaidOrganizations).toBeNull()
    const report = run({
      ...scope,
      allPaymentHistory: true,
      payments: [...payments, { ...payment, at: 90, id: 'prior', invoice: 'old' }],
    })
    expect(report.payments).toMatchObject({
      unique: 3,
      firstPaidOrganizations: 1,
      organizations: 2,
      trialConversions: 1,
      direct: 1,
    })
  })
  it('never assigns a payment to a nearby click, another organization or a different operation', () => {
    const payments = [
      { ...payment, attempt },
      { ...payment, org: 'two', attempt },
      { ...payment, invoice: 'next', id: 'other' },
    ]
    const report = run({ ...scope, intents: [intent, { ...intent, org: 'two', operation: 'add_card' }], payments })
    expect(report.payments?.attribution).toEqual({ exact: 1, organizationOnly: 1, unmatched: 1 })
    expect(JSON.stringify(report)).not.toContain(attempt)
  })
  it.each([
    { org: ' ' },
    { correlation: '' },
    { event: 'cloud.box.create' },
    { activity_schema: '2' },
    { environment: 'dev' },
    { url: 'private' },
  ])('rejects invalid evidence without echoing values %j', (change) => {
    expect(() => run({ ...scope, server: [{ ...success, ...change }] })).toThrow(
      /Invalid reconciliation input|Mixed environments/,
    )
  })
})
