/*
 * SPDX-License-Identifier: AGPL-3.0-only
 * Copyright (c) 2026 BoxLite AI
 */

import { Injectable, OnModuleInit } from '@nestjs/common'
import { InjectDataSource } from '@nestjs/typeorm'
import { context, metrics, trace } from '@opentelemetry/api'
import { DataSource, EntityManager } from 'typeorm'
import { QueryResultCache } from 'typeorm/cache/QueryResultCache'
import { QueryResultCacheOptions } from 'typeorm/cache/QueryResultCacheOptions'
import { startTimedOperation } from '../decorators/otel.decorator'
import { describePgTransaction } from './pg-operation'

type PostgresPool = {
  totalCount: number
  idleCount: number
  waitingCount: number
  connect: (...args: any[]) => unknown
}

const boxIdPrefix = 'box:lookup:by-id:'

function queryCacheName(options: QueryResultCacheOptions): string {
  const key = options.identifier
  if (key?.startsWith('region:30s:')) return 'region_30s'
  if (key?.startsWith('region:60s:')) return 'region_60s'
  if (key?.startsWith('runner:lookup:')) return 'runner_lookup'
  if (key?.startsWith(boxIdPrefix) || key?.startsWith('box:lookup:by-name:')) return 'box_lookup'
  if (key?.startsWith('runner:proxy-target:')) return 'runner_proxy_target'
  return 'other'
}

// A Box lookup can try ID and then name, with different cache outcomes.
function lookupResultKey(name: string, identifier?: string): string | undefined {
  if (name === 'runner_lookup') return 'cache.result'
  if (name === 'box_lookup') return identifier?.startsWith(boxIdPrefix) ? 'cache.by_id.result' : 'cache.by_name.result'
}

@Injectable()
export class DatabaseTelemetry implements OnModuleInit {
  constructor(@InjectDataSource() private readonly dataSource: DataSource) {}

  onModuleInit(): void {
    this.instrumentPool()
    this.instrumentQueryCache()
    this.instrumentTransactions()
  }

  private instrumentTransactions(): void {
    if (this.dataSource.options.type !== 'postgres' || !this.dataSource.manager) return
    const manager = this.dataSource.manager
    const transaction = manager.transaction.bind(manager) as (...args: any[]) => Promise<unknown>
    manager.transaction = ((...args: any[]) => {
      const operation = startTimedOperation('db.transaction', { 'db.system': 'postgresql' })
      const namedContext = describePgTransaction(operation.ctx)
      return context.with(namedContext ?? operation.ctx, async () => {
        try {
          const result = await transaction(...args)
          operation.finish('success', undefined, { 'db.transaction.outcome': 'commit' })
          return result
        } catch (error) {
          operation.finish('error', namedContext ? undefined : error, {
            'db.transaction.outcome': 'rollback',
          })
          throw error
        }
      })
    }) as EntityManager['transaction']
  }

  private instrumentPool(): void {
    if (this.dataSource.options.type !== 'postgres') return
    const pool = (this.dataSource.driver as unknown as { master?: PostgresPool }).master
    if (!pool) return

    const meter = metrics.getMeter('')
    const gauge = (name: string, read: () => number) => {
      meter.createObservableGauge(name).addCallback((observation) => observation.observe(read()))
    }
    gauge('db_pool_connections_total', () => pool.totalCount)
    gauge('db_pool_connections_idle', () => pool.idleCount)
    gauge('db_pool_requests_waiting', () => pool.waitingCount)

    const waitDuration = meter.createHistogram('db_pool_connection_wait_duration', { unit: 'ms' })
    const connect = pool.connect.bind(pool)
    pool.connect = (...args: any[]) => {
      const startedAt = performance.now()
      const record = (status: 'success' | 'error') => waitDuration.record(performance.now() - startedAt, { status })
      const callback = args[0]
      if (typeof callback === 'function') {
        return connect((error: unknown, ...rest: unknown[]) => {
          record(error ? 'error' : 'success')
          callback(error, ...rest)
        })
      }
      try {
        const result = connect(...args)
        if (result && typeof (result as Promise<unknown>).then === 'function') {
          return (result as Promise<unknown>).then(
            (value) => {
              record('success')
              return value
            },
            (error) => {
              record('error')
              throw error
            },
          )
        }
        record('success')
        return result
      } catch (error) {
        record('error')
        throw error
      }
    }
  }

  private instrumentQueryCache(): void {
    const cache = this.dataSource.queryResultCache as QueryResultCache | undefined
    if (!cache) return

    const read = cache.getFromCache.bind(cache)
    cache.getFromCache = async (...args: Parameters<QueryResultCache['getFromCache']>) => {
      const name = queryCacheName(args[0])
      const resultKey = lookupResultKey(name, args[0].identifier)
      const operation = startTimedOperation('typeorm.query_cache_read', {
        'cache.system': 'typeorm',
        'cache.name': name,
      })
      try {
        const cached = await context.with(operation.ctx, () => read(...args))
        const result = cached === undefined ? 'miss' : cache.isExpired(cached) ? 'stale' : 'hit'
        if (resultKey) trace.getActiveSpan()?.setAttribute(resultKey, result)
        operation.finish('success', undefined, { 'cache.result': result })
        return cached
      } catch (error) {
        if (resultKey) trace.getActiveSpan()?.setAttribute(resultKey, 'error')
        operation.finish('error', error)
        throw error
      }
    }
  }
}
