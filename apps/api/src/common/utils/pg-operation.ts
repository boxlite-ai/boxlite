// SPDX-License-Identifier: AGPL-3.0-only

import { context, createContextKey, trace, type Context, type Span } from '@opentelemetry/api'

type PgOperation = {
  name?: `box.${string}_pg_query` | `box.${string}_pg_txn`
  participants?: readonly { ctx: Context }[]
}

const operationKey = createContextKey('boxlite.pg.operation')

// A flush timer may belong to an earlier batch. Choose a current report as
// parent, then link the other reports to the one span that owns the write.
export function withPgOperation<T>(operation: PgOperation, run: () => T): T {
  const parent = operation.participants?.[0]?.ctx ?? context.active()
  return context.with(parent.setValue(operationKey, operation), run)
}

function describe(span: Span, operation: PgOperation): void {
  if (operation.name) span.updateName(operation.name)
  const participants = operation.participants
  if (!participants || !span.isRecording()) return
  for (let i = 1; i < participants.length; i++) {
    const report = trace.getSpan(participants[i].ctx)
    if (!report?.isRecording()) continue
    span.addLink({ context: report.spanContext() })
    report.addLink({ context: span.spanContext() })
  }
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
