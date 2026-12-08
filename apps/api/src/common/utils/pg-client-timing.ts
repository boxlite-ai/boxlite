/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { EventEmitter } from 'node:events'
import { context, trace, type Span } from '@opentelemetry/api'

type PgQuery = {
  callback?: (...args: any[]) => unknown
}

type PgClient = {
  _queryQueue: PgQuery[]
  _activeQuery: PgQuery | null
  readyForQuery: boolean
  connection: EventEmitter
  query: (...args: any[]) => unknown
  _pulseQueryQueue: () => void
}

type PgClientConstructor = {
  prototype: PgClient
}

type QueryRecord = {
  span?: Span
  calledAt: number
  queueLength: number
  submittedAt?: number
  firstResponseAt?: number
  firstResponseType?: string
  commandCompleteAt?: number
  readyForQueryAt?: number
}

const PG_QUERY_RECORD = Symbol('pg_query_record')
const SLOW_QUERY_MS = 10
const patchedConstructors = new WeakSet<object>()
const queryRecords = new WeakMap<PgQuery, QueryRecord>()
const connectionRecords = new WeakMap<EventEmitter, QueryRecord>()
const watchedConnections = new WeakSet<EventEmitter>()

export function attachPgQuerySpan(span: Span): void {
  const record = context.active().getValue(PG_QUERY_RECORD) as QueryRecord | undefined
  if (record) record.span = span
}

function markSubmitted(query: PgQuery, client: PgClient): void {
  const record = queryRecords.get(query)
  if (!record || record.submittedAt !== undefined) return
  record.submittedAt = performance.now()
  connectionRecords.set(client.connection, record)
  if (watchedConnections.has(client.connection)) return
  watchedConnections.add(client.connection)
  client.connection.on('message', (message: { name?: string }) => {
    const active = connectionRecords.get(client.connection)
    if (!active || active.submittedAt === undefined) return
    const now = performance.now()
    if (active.firstResponseAt === undefined) {
      active.firstResponseAt = now
      active.firstResponseType = message.name
    }
    if (message.name === 'commandComplete') active.commandCompleteAt = now
    if (message.name === 'readyForQuery') active.readyForQueryAt = now
  })
}

function finishRecord(record: QueryRecord, callbackAt: number): void {
  const totalDuration = callbackAt - record.calledAt
  if (totalDuration < SLOW_QUERY_MS || !record.span) return
  record.span.setAttributes({
    'db.client.queue_length': record.queueLength,
    ...(record.submittedAt === undefined
      ? {}
      : { 'db.client.queue_wait_duration_ms': record.submittedAt - record.calledAt }),
    ...(record.firstResponseAt === undefined || record.submittedAt === undefined
      ? {}
      : {
          'db.client.first_response_wait_duration_ms': record.firstResponseAt - record.submittedAt,
          ...(record.firstResponseType ? { 'db.client.first_response_type': record.firstResponseType } : {}),
        }),
    ...(record.commandCompleteAt === undefined || record.submittedAt === undefined
      ? {}
      : { 'db.client.command_complete_wait_duration_ms': record.commandCompleteAt - record.submittedAt }),
    ...(record.readyForQueryAt === undefined || record.commandCompleteAt === undefined
      ? {}
      : { 'db.client.ready_for_query_wait_duration_ms': record.readyForQueryAt - record.commandCompleteAt }),
    ...(record.readyForQueryAt === undefined
      ? {}
      : { 'db.client.ready_to_callback_duration_ms': callbackAt - record.readyForQueryAt }),
  })
}

export function instrumentPgClientTiming(constructor: PgClientConstructor): void {
  if (patchedConstructors.has(constructor)) return
  patchedConstructors.add(constructor)

  const query = constructor.prototype.query
  constructor.prototype.query = function (this: PgClient, ...args: any[]) {
    if (!trace.getSpan(context.active())) return query.apply(this, args)

    const previousActive = this._activeQuery
    const record: QueryRecord = {
      calledAt: performance.now(),
      queueLength: this._queryQueue.length + (previousActive ? 1 : 0),
    }
    const result = context.with(context.active().setValue(PG_QUERY_RECORD, record), () => query.apply(this, args))
    const active = this._activeQuery
    const pgQuery = active !== previousActive ? active : this._queryQueue[this._queryQueue.length - 1]
    if (!pgQuery || typeof pgQuery.callback !== 'function') return result

    queryRecords.set(pgQuery, record)
    const client = this
    if (active === pgQuery && this.readyForQuery === false) markSubmitted(pgQuery, client)

    const callback = pgQuery.callback
    pgQuery.callback = function (this: unknown, ...callbackArgs: any[]) {
      const current = queryRecords.get(pgQuery)
      if (!current) return callback.apply(this, callbackArgs)
      finishRecord(current, performance.now())
      connectionRecords.delete(client.connection)
      return callback.apply(this, callbackArgs)
    }
    return result
  }

  const pulse = constructor.prototype._pulseQueryQueue
  constructor.prototype._pulseQueryQueue = function (this: PgClient) {
    const previousActive = this._activeQuery
    const result = pulse.call(this)
    if (this._activeQuery && this._activeQuery !== previousActive) markSubmitted(this._activeQuery, this)
    return result
  }
}
