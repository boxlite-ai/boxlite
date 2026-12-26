/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { z } from 'zod'

const id = z.string().trim().min(1).max(256)
const instant = z.number().int().nonnegative()
const environment = z.enum(['prod', 'dev', 'stage', 'test'])
const base = { environment, org: id, at: instant }
const box = z.strictObject({
  ...base,
  event: z.literal('box.create'),
  activity_schema: z.literal('1'),
  correlation: id,
  outcome: z.enum(['requested', 'success', 'exception']),
  user: id.optional(),
  actor: id.optional(),
  auth: id.optional(),
})
const receipt = { ...base, id, attempt: z.uuidv4().optional() }
const card = z.strictObject({ ...receipt, kind: z.literal('card_bound') })
const trial = z.strictObject({ ...receipt, kind: z.literal('trial_started'), forced: z.boolean() })
const payment = z.strictObject({
  ...receipt,
  kind: z.literal('payment'),
  purpose: z.enum(['subscription', 'top_up', 'verification', 'other']),
  status: z.enum(['succeeded', 'failed', 'pending', 'refunded', 'disputed', 'canceled']),
  invoice: id.optional(),
  amountMinor: z.number().int(),
  providerCharged: z.boolean(),
  subscription: id.optional(),
  path: z.enum(['direct', 'trial_conversion', 'other', 'unknown']),
})
const intent = z.strictObject({
  ...base,
  tracking_version: z.literal(2),
  attempt: z.uuidv4(),
  operation: z.enum(['add_card', 'change_plan']),
})
const snapshot = z
  .strictObject({
    environment,
    from: instant,
    to: instant,
    server: z.array(box).nullish(),
    posthog: z.array(box).nullish(),
    cards: z.array(card).nullish(),
    trials: z.array(trial).nullish(),
    payments: z.array(payment).nullish(),
    intents: z.array(intent).nullish(),
    unresolvedCharges: z
      .strictObject({ inWindow: z.number().int().nonnegative(), undated: z.number().int().nonnegative() })
      .optional(),
    allPaymentHistory: z.boolean().default(false),
  })
  .refine((s) => s.from < s.to)

type Box = z.infer<typeof box>
type Snapshot = z.infer<typeof snapshot>
type Receipt = z.infer<typeof card> | z.infer<typeof trial> | z.infer<typeof payment>
const key = (org: string, value: string) => JSON.stringify([org, value])
const inWindow = (s: Snapshot, at: number) => at >= s.from && at < s.to

function boxEvidence(s: Snapshot, rows?: Box[] | null) {
  if (!rows) return null
  const requests = new Map<string, Box[]>()
  const successes = new Map<string, Box>()
  let notifications = 0
  for (const row of rows) {
    if (row.at >= s.to) continue
    const k = key(row.org, row.correlation)
    if (row.outcome === 'requested') {
      const existing = requests.get(k) ?? []
      existing.push(row)
      requests.set(k, existing)
    }
    if (row.outcome !== 'success') continue
    if (inWindow(s, row.at)) notifications++
    const first = successes.get(k)
    if (!first || row.at < first.at) successes.set(k, row)
  }
  const keys = new Set<string>()
  let missingRequest = 0,
    unattributed = 0,
    apiKey = 0
  for (const [k, success] of successes) {
    if (!inWindow(s, success.at)) continue
    keys.add(k)
    const group = requests.get(k) ?? []
    if (!group.length) missingRequest++
    const single =
      group.length && group.every((r) => r.actor === 'user' && r.user && r.user === group[0].user && r.at <= success.at)
    if (!single) unattributed++
    else if (group.every((r) => r.auth === 'api_key')) apiKey++
  }
  return {
    keys,
    summary: {
      notifications,
      unique: keys.size,
      repeats: notifications - keys.size,
      missingRequest,
      unattributed,
      apiKey,
    },
  }
}

// Conflict handling is order-independent. An invoice with competing successful charges needs review.
function unique<T extends Receipt>(rows: T[], businessId: (r: T) => string) {
  const facts = new Map<string, T>()
  const conflicts = new Set<string>()
  const seen = new Set<string>()
  let repeats = 0
  for (const row of rows) {
    const k = key(row.org, businessId(row))
    const fingerprint = JSON.stringify(row)
    if (seen.has(fingerprint)) {
      repeats++
      continue
    }
    seen.add(fingerprint)
    if (facts.has(k)) conflicts.add(k)
    else facts.set(k, row)
  }
  for (const k of conflicts) facts.delete(k)
  return { facts: [...facts.values()], repeats, conflicts: conflicts.size }
}

function summarize(s: Snapshot, rows: Receipt[], operation: 'add_card' | 'change_plan') {
  const intents = s.intents?.filter((i) => i.operation === operation && i.at < s.to)
  const attempts = new Map<string, number>()
  for (const intent of intents ?? []) {
    const k = key(intent.org, intent.attempt)
    attempts.set(k, Math.min(attempts.get(k) ?? Infinity, intent.at))
  }
  const orgs = new Set(intents?.map((i) => i.org))
  let exact = 0,
    organizationOnly = 0
  for (const r of rows) {
    const at = r.attempt && attempts.get(key(r.org, r.attempt))
    if (typeof at === 'number' && at <= r.at) exact++
    else if (orgs.has(r.org)) organizationOnly++
  }
  return {
    unique: rows.length,
    organizations: new Set(rows.map((r) => r.org)).size,
    attribution: intents ? { exact, organizationOnly, unmatched: rows.length - exact - organizationOnly } : null,
  }
}

function lifecycle(
  s: Snapshot,
  rows: (z.infer<typeof card> | z.infer<typeof trial>)[] | null | undefined,
  operation: 'add_card' | 'change_plan',
) {
  if (!rows) return null
  const { facts, repeats, conflicts } = unique(
    rows.filter((r) => r.at < s.to),
    (r) => r.id,
  )
  const eligible = facts.filter((r) => inWindow(s, r.at) && (r.kind === 'card_bound' || !r.forced))
  return { ...summarize(s, eligible, operation), repeats, conflicts }
}

function isSettled(p: z.infer<typeof payment>) {
  return p.purpose === 'subscription' && p.status === 'succeeded' && p.amountMinor > 0 && p.providerCharged
}

function payments(s: Snapshot) {
  if (!s.payments) return null
  const rows = s.payments.filter((p) => p.at < s.to)
  // A conflicted payment still claims its invoice. Check every raw claim before filtering by ID.
  const claims = new Map<string, string>()
  const disputed = new Set<string>()
  for (const p of rows) {
    if (!isSettled(p) || !p.invoice) continue
    const invoice = key(p.org, p.invoice)
    if (claims.has(invoice) && claims.get(invoice) !== p.id) disputed.add(invoice)
    claims.set(invoice, p.id)
  }
  const byId = unique(rows, (p) => p.id)
  const settled = byId.facts.filter(isSettled)
  const invoices = settled.filter((p) => p.invoice && !disputed.has(key(p.org, p.invoice)))
  const paid = invoices.filter((p) => inWindow(s, p.at))
  const conflicts = byId.conflicts + disputed.size
  const missingInvoice = settled.filter((p) => !p.invoice).length
  const first = new Map<string, number>()
  for (const p of invoices) first.set(p.org, Math.min(first.get(p.org) ?? Infinity, p.at))
  return {
    ...summarize(s, paid, 'change_plan'),
    repeats: byId.repeats,
    conflicts,
    missingInvoice,
    firstPaidOrganizations:
      s.allPaymentHistory &&
      !conflicts &&
      !missingInvoice &&
      !s.unresolvedCharges?.inWindow &&
      !s.unresolvedCharges?.undated
        ? [...first.values()].filter((at) => inWindow(s, at)).length
        : null,
    direct: paid.filter((p) => p.path === 'direct').length,
    trialConversions: paid.filter((p) => p.path === 'trial_conversion').length,
    other: paid.filter((p) => p.path === 'other').length,
    unresolvedPath: paid.filter((p) => p.path === 'unknown').length,
  }
}

/** Offline evidence only. No synthetic captures and no identifiers in the report. */
export function reconcileServerEvents(input: unknown) {
  const parsed = snapshot.safeParse(input)
  if (!parsed.success) throw new Error('Invalid reconciliation input')
  const s = parsed.data
  for (const rows of [s.server, s.posthog, s.cards, s.trials, s.payments, s.intents]) {
    if (rows?.some((r) => r.environment !== s.environment)) throw new Error('Mixed environments')
  }
  const confirmed = payments(s)
  const unresolved = s.unresolvedCharges?.inWindow || s.unresolvedCharges?.undated
  const partial = unresolved || confirmed?.conflicts || confirmed?.missingInvoice
  const status = !confirmed ? 'unavailable' : partial ? 'partial' : 'complete'
  const server = boxEvidence(s, s.server)
  const posthog = boxEvidence(s, s.posthog)
  const matched = server && posthog ? [...server.keys].filter((k) => posthog.keys.has(k)).length : null
  return {
    environment: s.environment,
    from: s.from,
    to: s.to,
    boxes: {
      server: server?.summary ?? null,
      posthog: posthog?.summary ?? null,
      matched,
      serverOnly: server && matched !== null ? server.keys.size - matched : null,
      posthogOnly: posthog && matched !== null ? posthog.keys.size - matched : null,
    },
    cards: lifecycle(s, s.cards, 'add_card'),
    trials: lifecycle(s, s.trials, 'change_plan'),
    payments: unresolved && !s.payments?.length ? null : confirmed,
    paymentReview: { status, ...s.unresolvedCharges },
  }
}
