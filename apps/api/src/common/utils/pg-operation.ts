// SPDX-License-Identifier: AGPL-3.0-only

import { context, createContextKey, trace, type Context, type Span } from '@opentelemetry/api'
import { getNumberFromEnv } from '@opentelemetry/core'

export type PgTransactionName = `box.${string}_pg_txn`
export type PgOperation = {
  name?: `box.${string}_pg_query` | PgTransactionName
  participants?: readonly { ctx: Context; jobId: string }[]
}

const operationKey = createContextKey('boxlite.pg.operation')
const linkLimit = getNumberFromEnv('OTEL_SPAN_LINK_COUNT_LIMIT') ?? 128

// A flush timer may belong to an earlier batch. Choose a current report as
// parent, then link the other reports to the one span that owns the write.
export function withPgOperation<T>(operation: PgOperation, run: () => T): T {
  const parent = operation.participants?.[0]?.ctx ?? context.active()
  return context.with(parent.setValue(operationKey, operation), run)
}

function describe(span: Span, operation: PgOperation): void {
  if (operation.name) span.updateName(operation.name)
  const participants = operation.participants
  if (!participants || participants.length < 2 || !span.isRecording()) return
  // Reports for one Job are contiguous. Only an oversized batch needs a
  // second pass: give each Job a link before filling spare slots with retries.
  const oversized = participants.length - 1 > linkLimit
  let links = 0
  for (let pass = 0; pass < (oversized ? 2 : 1); pass++) {
    let lastJob = participants[0].jobId
    for (let i = 1; i < participants.length; i++) {
      const report = trace.getSpan(participants[i].ctx)
      if (!report?.isRecording()) continue
      if (oversized) {
        const duplicate = participants[i].jobId === lastJob
        lastJob = participants[i].jobId
        if (duplicate !== (pass === 1)) continue
      }
      if (links < linkLimit) span.addLink({ context: report.spanContext() })
      links++
      report.addLink({ context: span.spanContext() })
    }
  }
  if (links > linkLimit) span.setAttribute('batch.links_omitted', links - linkLimit)
}

// Loaded before Nest and TypeORM so the PG instrumentation can patch the driver.
export function describePgQuery(span: Span): void {
  const operation = context.active().getValue(operationKey) as PgOperation | undefined
  if (operation && !operation.name?.endsWith('_pg_txn')) describe(span, operation)
}

export function describePgTransaction(ctx: Context): Context | undefined {
  const operation = ctx.getValue(operationKey) as PgOperation | undefined
  if (!operation?.name?.endsWith('_pg_txn')) return undefined
  const span = trace.getSpan(ctx)
  if (span) describe(span, operation)
  // Nested statements and transactions keep their own names.
  return ctx.deleteValue(operationKey)
}
