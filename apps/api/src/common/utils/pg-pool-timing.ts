/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { EventEmitter } from 'node:events'
import { context, trace, type Span } from '@opentelemetry/api'

type PendingItem = {
  callback: (...args: any[]) => unknown
}

type PgPool = {
  _idle: unknown[]
  connect: (...args: any[]) => unknown
  _pulseQueryQueue: () => void
  newClient: (pending: PendingItem) => unknown
}

type PgPoolConstructor = {
  prototype: PgPool
}

type PgClient = {
  connection: EventEmitter
  connect: (...args: any[]) => unknown
}

type PgClientConstructor = {
  prototype: PgClient
}

type PoolRecord = {
  calledAt: number
  span?: Span
  newClient: boolean
  newClientAt?: number
  physicalConnectAt?: number
  physicalCompleteAt?: number
  tcpConnectAt?: number
  sslConnectAt?: number
  readyForQueryAt?: number
  finished: boolean
}

const PG_POOL_RECORD = Symbol('pg_pool_record')
const SLOW_CONNECT_MS = 10
const patchedPools = new WeakSet<object>()
const patchedClients = new WeakSet<object>()
const clientRecords = new WeakMap<PgClient, PoolRecord>()

function finishRecord(record: PoolRecord, finishedAt: number): void {
  if (record.finished) return
  record.finished = true
  const totalDuration = finishedAt - record.calledAt
  if (totalDuration < SLOW_CONNECT_MS || !record.span) return
  record.span.setAttributes({
    'db.pool.new_client': record.newClient,
    'db.pool.wait_duration_ms': (record.newClientAt ?? finishedAt) - record.calledAt,
    ...(record.newClientAt === undefined || record.physicalCompleteAt === undefined
      ? {}
      : { 'db.pool.physical_connect_duration_ms': record.physicalCompleteAt - record.newClientAt }),
    ...(record.physicalConnectAt === undefined || record.tcpConnectAt === undefined
      ? {}
      : { 'db.client.tcp_connect_duration_ms': record.tcpConnectAt - record.physicalConnectAt }),
    ...(record.readyForQueryAt === undefined
      ? {}
      : {
          'db.client.startup_duration_ms':
            record.readyForQueryAt - (record.sslConnectAt ?? record.tcpConnectAt ?? record.physicalConnectAt ?? 0),
        }),
  })
}

export function instrumentPgPoolTiming(poolConstructor: PgPoolConstructor, clientConstructor: PgClientConstructor): void {
  if (!patchedPools.has(poolConstructor)) {
    patchedPools.add(poolConstructor)
    const connect = poolConstructor.prototype.connect
    poolConstructor.prototype.connect = function (this: PgPool, ...args: any[]) {
      if (!trace.getSpan(context.active())) return connect.apply(this, args)
      const record: PoolRecord = { calledAt: performance.now(), newClient: false, finished: false }
      return context.with(context.active().setValue(PG_POOL_RECORD, record), () => connect.apply(this, args))
    }

    const pulse = poolConstructor.prototype._pulseQueryQueue
    poolConstructor.prototype._pulseQueryQueue = function (this: PgPool) {
      const record = context.active().getValue(PG_POOL_RECORD) as PoolRecord | undefined
      if (record) {
        record.span = trace.getSpan(context.active()) ?? record.span
        if (!record.newClient && this._idle.length > 0) finishRecord(record, performance.now())
      }
      return pulse.call(this)
    }

    const newClient = poolConstructor.prototype.newClient
    poolConstructor.prototype.newClient = function (this: PgPool, pending: PendingItem) {
      const record = context.active().getValue(PG_POOL_RECORD) as PoolRecord | undefined
      if (record) {
        record.newClient = true
        record.newClientAt = performance.now()
        record.span = trace.getSpan(context.active()) ?? record.span
      }
      const client = newClient.call(this, pending) as PgClient
      if (record && client) {
        clientRecords.set(client, record)
        const callback = pending.callback
        pending.callback = function (this: unknown, ...args: any[]) {
          finishRecord(record, performance.now())
          return callback.apply(this, args)
        }
      }
      return client
    }
  }

  if (patchedClients.has(clientConstructor)) return
  patchedClients.add(clientConstructor)
  const connect = clientConstructor.prototype.connect
  clientConstructor.prototype.connect = function (this: PgClient, ...args: any[]) {
    const record = clientRecords.get(this)
    if (!record) return connect.apply(this, args)
    record.physicalConnectAt = performance.now()
    this.connection.once('connect', () => {
      record.tcpConnectAt ??= performance.now()
    })
    this.connection.once('sslconnect', () => {
      record.sslConnectAt ??= performance.now()
    })
    this.connection.once('readyForQuery', () => {
      record.readyForQueryAt ??= performance.now()
    })
    const callback = args[args.length - 1]
    if (typeof callback === 'function') {
      args[args.length - 1] = function (this: unknown, ...callbackArgs: any[]) {
        record.physicalCompleteAt ??= performance.now()
        return callback.apply(this, callbackArgs)
      }
    }
    return connect.apply(this, args)
  }
}
