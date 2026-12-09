import { Repository } from 'typeorm'
import { Logger } from '@nestjs/common'
import { metrics } from '@opentelemetry/api'
import { AuditLog } from '../entities/audit-log.entity'
import { TypedConfigService } from '../../config/typed-config.service'
import { AuditWriteBatcher } from './audit-write-batcher'

jest.mock('@opentelemetry/api', () => ({
  metrics: {
    getMeter: jest.fn(() => ({
      createCounter: jest.fn(() => ({ add: jest.fn() })),
      createHistogram: jest.fn(() => ({ record: jest.fn() })),
      createObservableGauge: jest.fn(() => ({ addCallback: jest.fn() })),
    })),
  },
}))

function lastMeter(): any {
  return (metrics.getMeter as unknown as jest.Mock).mock.results.at(-1)!.value
}

function counterAdd(name: string): jest.Mock {
  const create = lastMeter().createCounter as jest.Mock
  const index = create.mock.calls.findIndex(([counterName]: [string]) => counterName === name)
  return create.mock.results[index]!.value.add
}

function audit(id: string): AuditLog {
  return new AuditLog({ id, actorId: 'actor', actorEmail: '', action: 'create', createdAt: new Date(0) })
}

function deferred<T = void>() {
  let resolve!: (value: T | PromiseLike<T>) => void
  let reject!: (reason?: unknown) => void
  const promise = new Promise<T>((res, rej) => {
    resolve = res
    reject = rej
  })
  return { promise, resolve, reject }
}

function setup(
  queryImplementation?: (sql: string, params?: unknown[]) => Promise<unknown>,
  configValues: Record<string, boolean> = {},
) {
  const client = { end: jest.fn().mockResolvedValue(undefined), connection: { stream: { destroy: jest.fn() } } }
  const query = jest.fn().mockImplementation(async (sql: string, params?: unknown[]) => {
    if (queryImplementation) return queryImplementation(sql, params)
    if (sql.includes('UPDATE audit_log')) return [[{ id: params?.[0] }], 1]
    return []
  })
  const runner = {
    connect: jest.fn().mockResolvedValue(client),
    query,
    release: jest.fn().mockResolvedValue(undefined),
  }
  const repository = {
    manager: { connection: { createQueryRunner: () => runner } },
  } as unknown as Repository<AuditLog>
  const defaults = { 'audit.asyncWritesEnabled': true, 'audit.writeBatchingEnabled': true }
  const config = {
    get: (key: string) => (key in configValues ? configValues[key] : (defaults as Record<string, boolean>)[key]),
  } as unknown as TypedConfigService
  return { batcher: new AuditWriteBatcher(repository, config), query, client, runner }
}

describe('AuditWriteBatcher', () => {
  it('folds a handler completion into its queued pending INSERT', async () => {
    const { batcher, query } = setup()
    const log = audit('00000000-0000-4000-8000-000000000001')

    const inserted = batcher.insert(log)
    const completed = batcher.completeHandler(log.id, {
      statusCode: 201,
      targetId: 'box-1',
      metadata: { result: 'created' },
    })
    await Promise.all([inserted, completed, batcher.onApplicationShutdown()])

    const writes = query.mock.calls.filter(([sql]) => sql.includes('INSERT INTO audit_log'))
    expect(writes).toHaveLength(1)
    expect(writes[0][1]).toEqual(expect.arrayContaining([log.id, 201, 'box-1', { result: 'created' }]))
    expect(query.mock.calls.some(([sql]) => sql.includes('UPDATE audit_log'))).toBe(false)
  })

  it('uses a conditional UPDATE when the INSERT is already in flight', async () => {
    const firstInsert = deferred<unknown>()
    const insertStarted = deferred()
    const { batcher, query } = setup(async (sql, params) => {
      if (sql.includes('INSERT INTO audit_log')) {
        insertStarted.resolve()
        await firstInsert.promise
        return []
      }
      return [[{ id: params?.[0] }], 1]
    })
    const log = audit('00000000-0000-4000-8000-000000000002')
    const inserted = batcher.insert(log)
    await insertStarted.promise

    const completed = batcher.completeHandler(log.id, { statusCode: 204, metadata: { late: true } })
    firstInsert.resolve([])
    await Promise.all([inserted, completed, batcher.onApplicationShutdown()])

    const writes = query.mock.calls.filter(([sql]) => /INSERT INTO audit_log|UPDATE audit_log/.test(sql))
    expect(writes.map(([sql]) => (sql.includes('INSERT') ? 'insert' : 'update'))).toEqual(['insert', 'update'])
    expect(writes[1][0]).toContain('"statusCode" IS NULL')
    expect(writes[1][1]).toContainEqual({ late: true })
  })

  it('allows a completion to fold at queue capacity while rejecting an unrelated command', async () => {
    const firstInsert = deferred<unknown>()
    const insertStarted = deferred()
    let first = true
    const { batcher, query } = setup(async (sql, params) => {
      if (sql.includes('INSERT INTO audit_log') && first) {
        first = false
        insertStarted.resolve()
        await firstInsert.promise
      }
      if (sql.includes('UPDATE audit_log')) return [[{ id: params?.[0] }], 1]
      return []
    })
    const active = batcher.insert(audit('00000000-0000-4000-8000-000000000003'))
    await insertStarted.promise
    const target = audit('00000000-0000-4000-8000-000000000004')
    const writes = [batcher.insert(target)]
    for (let i = 5; i < 2052; i++) {
      writes.push(batcher.insert(audit(`00000000-0000-4000-8000-${String(i).padStart(12, '0')}`)))
    }

    await expect(batcher.insert(audit('00000000-0000-4000-8000-000000009999'))).rejects.toThrow('queue full')
    const completed = batcher.completeHandler(target.id, { statusCode: 200 })
    firstInsert.resolve([])
    await Promise.all([active, ...writes, completed, batcher.onApplicationShutdown()])
    expect(query.mock.calls.some(([sql, params]) => sql.includes('INSERT') && params?.includes(target.id))).toBe(true)
  })

  it('suppresses later commands after the initial INSERT fails', async () => {
    const { batcher, query } = setup(async (sql) => {
      if (sql.includes('INSERT INTO audit_log')) throw new Error('invalid row')
      return []
    })
    const log = audit('00000000-0000-4000-8000-000000000005')

    await expect(batcher.insert(log)).rejects.toThrow('invalid row')
    await expect(batcher.completeHandler(log.id, { statusCode: 500 })).rejects.toThrow('INSERT failed')
    await batcher.onApplicationShutdown()
    expect(query.mock.calls.some(([sql]) => sql.includes('UPDATE audit_log'))).toBe(false)
  })

  it('drains more than one batch before shutdown completes', async () => {
    const { batcher, query } = setup()
    const writes = Array.from({ length: 65 }, (_, i) =>
      batcher.insert(audit(`00000000-0000-4000-8000-${String(i + 100).padStart(12, '0')}`)),
    )

    await Promise.all([...writes, batcher.onApplicationShutdown()])
    expect(query.mock.calls.filter(([sql]) => sql.includes('INSERT INTO audit_log'))).toHaveLength(2)
  })

  it('drops in-flight and queued commands when the shutdown drain window expires', async () => {
    jest.useFakeTimers()
    try {
      const hanging = deferred<unknown>()
      const insertStarted = deferred()
      const { batcher, client } = setup(async (sql) => {
        if (sql.includes('INSERT INTO audit_log')) {
          insertStarted.resolve()
          return hanging.promise
        }
        return []
      })
      const active = batcher.insert(audit('00000000-0000-4000-8000-000000000007'))
      await insertStarted.promise
      const queued = batcher.insert(audit('00000000-0000-4000-8000-000000000008'))
      const activeRejection = expect(active).rejects.toThrow()
      const queuedRejection = expect(queued).rejects.toThrow()
      const shutdown = batcher.onApplicationShutdown()

      await jest.advanceTimersByTimeAsync(5000)
      await Promise.all([activeRejection, queuedRejection, shutdown])
      expect(client.end).toHaveBeenCalled()
      expect(client.connection.stream.destroy).toHaveBeenCalled()
      // Shutdown fail and the flush unwinding race on the same commands; each
      // waiter is settled and counted exactly once.
      expect(
        counterAdd('audit_write_queue_dropped_total').mock.calls.reduce((total, [count]) => total + count, 0),
      ).toBe(2)
    } finally {
      jest.useRealTimers()
    }
  })

  it('folds repeated lease renewals without removing the initial acquisition', async () => {
    const { batcher, query } = setup()
    const log = audit('00000000-0000-4000-8000-000000000006')
    const writes = [
      batcher.insert(log),
      batcher.renewLease(log.id, true),
      batcher.renewLease(log.id),
      batcher.renewLease(log.id),
    ]

    await Promise.all([...writes, batcher.onApplicationShutdown()])
    const leaseWrites = query.mock.calls.filter(([sql]) => sql.includes('SET "leaseExpiresAt"'))
    expect(leaseWrites).toHaveLength(2)
    expect(leaseWrites[0][0]).not.toContain('"leaseExpiresAt" > clock_timestamp()')
    expect(leaseWrites[1][0]).toContain('"leaseExpiresAt" > clock_timestamp()')
  })

  it('treats a duplicate shutdown as the same drain promise', async () => {
    const { batcher } = setup()
    const first = batcher.onApplicationShutdown()
    expect(batcher.onApplicationShutdown()).toBe(first)
    await first
  })

  it('rejects completions and leases once the writer is closing', async () => {
    const { batcher } = setup()
    const shutdown = batcher.onApplicationShutdown()
    await expect(batcher.completeHandler('00000000-0000-4000-8000-000000000001', { statusCode: 200 })).rejects.toThrow(
      'Audit writer is closing',
    )
    await expect(batcher.renewLease('00000000-0000-4000-8000-000000000001')).rejects.toThrow('Audit writer is closing')
    await shutdown
  })

  it('suppresses leases and completions that follow a failed initial INSERT', async () => {
    const { batcher, query } = setup(async (sql, params) => {
      if (sql.includes('INSERT INTO audit_log')) throw new Error('invalid row')
      if (sql.includes('UPDATE audit_log')) return [[{ id: params?.[0] }], 1]
      return []
    })
    const log = audit('00000000-0000-4000-8000-000000000002')
    await expect(batcher.insert(log)).rejects.toThrow('invalid row')

    await expect(batcher.renewLease(log.id)).rejects.toThrow('Audit initial INSERT failed')
    await expect(batcher.completeResponse(log.id, { statusCode: 200 })).rejects.toThrow('Audit initial INSERT failed')
    await batcher.onApplicationShutdown()
    expect(query.mock.calls.some(([sql]) => sql.includes('UPDATE audit_log'))).toBe(false)
  })

  it('writes a standalone completion when the queued command is not an INSERT', async () => {
    const { batcher, query } = setup()
    const log = audit('00000000-0000-4000-8000-000000000003')
    const leased = batcher.renewLease(log.id, true)
    const completed = batcher.completeHandler(log.id, { statusCode: 200 })

    await Promise.all([leased, completed, batcher.onApplicationShutdown()])
    expect(query.mock.calls.filter(([sql]) => sql.includes('UPDATE audit_log'))).toHaveLength(2)
  })

  it('suppresses a same-batch completion after its INSERT fails', async () => {
    const { batcher, query } = setup(async (sql) => {
      if (sql.includes('INSERT INTO audit_log')) throw new Error('invalid row')
      return []
    })
    const log = audit('00000000-0000-4000-8000-000000000004')
    const rejection = expect(batcher.completeResponse(log.id, { statusCode: 200 })).rejects.toThrow(
      'Audit initial INSERT failed',
    )

    await expect(batcher.insert(log)).rejects.toThrow('invalid row')
    await rejection
    await batcher.onApplicationShutdown()
    expect(query.mock.calls.some(([sql]) => sql.includes('UPDATE audit_log'))).toBe(false)
  })

  it('rejects a completion command that carries no update payload', async () => {
    const { batcher } = setup()
    await expect(batcher.completeResponse('00000000-0000-4000-8000-000000000005', undefined as never)).rejects.toThrow(
      'Completion command is missing its update payload',
    )
    await batcher.onApplicationShutdown()
  })

  it('logs a terminal insert to the console when console logging is enabled', async () => {
    const { batcher } = setup(undefined, { 'audit.consoleLogEnabled': true })
    const logSpy = jest.spyOn(batcher['logger'], 'log').mockImplementation(() => undefined)

    await batcher.insert(new AuditLog({ ...audit('00000000-0000-4000-8000-000000000006'), statusCode: 201 }))
    expect(logSpy).toHaveBeenCalledWith(expect.stringContaining('AUDIT_ENTRY'))
    logSpy.mockRestore()
    await batcher.onApplicationShutdown()
  })

  it('logs a completed response without leaking the lease column', async () => {
    const logged: string[] = []
    const { batcher, query } = setup(
      async (sql, params) => {
        if (sql.includes('UPDATE audit_log'))
          return [[{ id: params?.[0], leaseExpiresAt: '2026-01-01', statusCode: 200 }], 1]
        return []
      },
      { 'audit.consoleLogEnabled': true },
    )
    const logSpy = jest.spyOn(batcher['logger'], 'log').mockImplementation((message: unknown) => {
      logged.push(String(message))
      return undefined
    })

    await batcher.completeResponse('00000000-0000-4000-8000-000000000007', { statusCode: 200 })
    logSpy.mockRestore()
    const entry = JSON.parse(logged.find((line) => line.includes('AUDIT_ENTRY'))!.replace('AUDIT_ENTRY: ', ''))
    expect(entry).not.toHaveProperty('leaseExpiresAt')
    expect(entry).toMatchObject({ id: '00000000-0000-4000-8000-000000000007', statusCode: 200 })
    expect(query.mock.calls.some(([sql]) => sql.includes('UPDATE audit_log'))).toBe(true)
  })

  it('aborts the client when a flush exceeds the write deadline', async () => {
    jest.useFakeTimers()
    try {
      const hanging = deferred<unknown>()
      const insertStarted = deferred()
      const { batcher, client } = setup(async (sql) => {
        if (sql.includes('INSERT INTO audit_log')) {
          insertStarted.resolve()
          return hanging.promise
        }
        return []
      })
      const rejection = expect(batcher.insert(audit('00000000-0000-4000-8000-000000000008'))).rejects.toThrow(
        'Audit write deadline exceeded',
      )

      await insertStarted.promise
      client.end.mockRejectedValueOnce(new Error('end failed'))
      await jest.advanceTimersByTimeAsync(5000)
      await rejection
      expect(client.end).toHaveBeenCalled()
      expect(client.connection.stream.destroy).toHaveBeenCalled()

      const shutdown = batcher.onApplicationShutdown()
      await jest.advanceTimersByTimeAsync(5000)
      await shutdown
    } finally {
      jest.useRealTimers()
    }
  })

  it('maps PostgreSQL timeout and lock errors to a service unavailable failure', async () => {
    for (const code of ['57014', '55P03']) {
      const { batcher, runner } = setup()
      runner.connect.mockRejectedValue(Object.assign(new Error('statement_timeout'), { code }))

      await expect(batcher.insert(audit(`00000000-0000-4000-8000-${code}`))).rejects.toThrow(
        'Audit database operation timed out',
      )
      await batcher.onApplicationShutdown()
    }
  })

  it('rethrows connection failures that PostgreSQL does not classify', async () => {
    const { batcher, runner } = setup()
    runner.connect.mockRejectedValue(new Error('connection refused'))

    await expect(batcher.insert(audit('00000000-0000-4000-8000-000000000009'))).rejects.toThrow('connection refused')
    await batcher.onApplicationShutdown()
  })

  it('restores the prior session timeouts of a shared connection', async () => {
    const { batcher, query } = setup(async (sql, params) => {
      if (sql.includes('current_setting')) return [{ statement_timeout: '30s', lock_timeout: '2s' }]
      if (sql.includes('UPDATE audit_log')) return [[{ id: params?.[0] }], 1]
      return []
    })

    await batcher.insert(audit('00000000-0000-4000-8000-000000000010'))
    await new Promise((resolve) => setImmediate(resolve))
    const setCalls = query.mock.calls.filter(([sql]) => sql.includes('set_config'))
    expect(setCalls.at(-1)?.[1]).toEqual(['30s', '2s'])
    await batcher.onApplicationShutdown()
  })

  it('evicts the oldest failed insert once the failure latch reaches its bound', async () => {
    const { batcher } = setup(async (sql, params) => {
      if (sql.includes('INSERT INTO audit_log')) throw new Error('invalid row')
      if (sql.includes('UPDATE audit_log')) return [[{ id: params?.[0] }], 1]
      return []
    })
    const ids = Array.from({ length: 1025 }, (_, i) => `00000000-0000-4000-8000-${String(i + 1).padStart(12, '0')}`)

    await Promise.all(ids.map((id) => expect(batcher.insert(audit(id))).rejects.toThrow('invalid row')))

    await expect(batcher.completeResponse(ids[0], { statusCode: 200 })).resolves.toBeUndefined()
    await expect(batcher.completeResponse(ids[1], { statusCode: 200 })).rejects.toThrow('Audit initial INSERT failed')
    await batcher.onApplicationShutdown()
  }, 30_000)

  it('registers queue gauges only when the API thread owns the queue', async () => {
    const owned = setup()
    expect(lastMeter().createObservableGauge as jest.Mock).toHaveBeenCalledTimes(2)
    await owned.batcher.onApplicationShutdown()

    const delegated = setup(undefined, { 'audit.consumerThreadEnabled': true })
    expect(lastMeter().createObservableGauge as jest.Mock).not.toHaveBeenCalled()
    await delegated.batcher.onApplicationShutdown()
  })

  it('stays fully inert when asynchronous writes are disabled', async () => {
    const { batcher, query } = setup(undefined, { 'audit.asyncWritesEnabled': false })

    batcher.insert(audit('00000000-0000-4000-8000-000000000019'))
    await batcher.onApplicationShutdown()
    expect(query).not.toHaveBeenCalled()
  })

  it('aborts the row-by-row fallback when the connection dies mid-isolation', async () => {
    const first = audit('00000000-0000-4000-8000-000000000020')
    const second = audit('00000000-0000-4000-8000-000000000021')
    const leaseId = '00000000-0000-4000-8000-000000000022'
    const { batcher, query } = setup(async (sql, params) => {
      if (sql.includes('INSERT INTO audit_log')) {
        const list = params as unknown[]
        if (list.length > 14) throw Object.assign(new Error('invalid byte sequence'), { code: '22021' })
        if (list.includes(second.id)) {
          throw Object.assign(new Error('server closed the connection'), { code: 'ECONNRESET' })
        }
        return []
      }
      if (sql.includes('SET "leaseExpiresAt"')) return [[{ id: leaseId }], 1]
      return []
    })

    const firstInsert = batcher.insert(first)
    const secondRejection = expect(batcher.insert(second)).rejects.toThrow('server closed the connection')
    const leaseRejection = expect(batcher.renewLease(leaseId)).rejects.toThrow('server closed the connection')
    await Promise.all([firstInsert, secondRejection, leaseRejection, batcher.onApplicationShutdown()])

    const insertCalls = query.mock.calls.filter(([sql]) => sql.includes('INSERT INTO audit_log'))
    // The multi-row statement, the isolated healthy row, then the fallback stops
    // at the disconnect instead of continuing row by row.
    expect(insertCalls).toHaveLength(3)
    expect(query.mock.calls.filter(([sql]) => sql.includes('SET "leaseExpiresAt"'))).toHaveLength(0)
  })

  it('settles a timed-out group and its batch mates with the mapped deadline error', async () => {
    const { batcher, query } = setup(async (sql) => {
      if (sql.includes('INSERT INTO audit_log')) {
        throw Object.assign(new Error('canceling statement due to statement timeout'), { code: '57014' })
      }
      if (sql.includes('SET "leaseExpiresAt"')) return [[{ id: '00000000-0000-4000-8000-000000000023' }], 1]
      return []
    })

    const messages: string[] = []
    const collect = async (promise: Promise<void>) => {
      try {
        await promise
      } catch (error) {
        messages.push((error as Error).message)
      }
    }
    await Promise.all([
      collect(batcher.insert(audit('00000000-0000-4000-8000-000000000023'))),
      collect(batcher.insert(audit('00000000-0000-4000-8000-000000000024'))),
      collect(batcher.renewLease('00000000-0000-4000-8000-000000000025')),
      batcher.onApplicationShutdown(),
    ])

    expect(messages).toEqual([
      'Audit database operation timed out',
      'Audit database operation timed out',
      'Audit database operation timed out',
    ])
    expect(query.mock.calls.filter(([sql]) => sql.includes('SET "leaseExpiresAt"'))).toHaveLength(0)
  })

  it('tears the client down when the shutdown drain aborts a second batch', async () => {
    jest.useFakeTimers({ doNotFake: ['queueMicrotask', 'nextTick'] })
    try {
      const firstInsertStarted = deferred()
      const releaseFirst = deferred<unknown>()
      const secondInsertStarted = deferred()
      const hanging = deferred<unknown>()
      let inserts = 0
      const { batcher, client } = setup(async (sql) => {
        if (!sql.includes('INSERT INTO audit_log')) return []
        inserts += 1
        if (inserts > 1) {
          secondInsertStarted.resolve()
          return hanging.promise
        }
        firstInsertStarted.resolve()
        return releaseFirst.promise
      })
      const writes = Array.from({ length: 66 }, (_, i) =>
        batcher.insert(audit(`00000000-0000-4000-8000-${String(i + 200).padStart(12, '0')}`)),
      )
      // Shutdown starts while the first batch is in flight; it still completes.
      await firstInsertStarted.promise
      const shutdown = batcher.onApplicationShutdown()
      releaseFirst.resolve([])
      await Promise.all(writes.slice(0, 64))
      await secondInsertStarted.promise

      // The remaining two commands form a second batch whose INSERT hangs.
      // SHUTDOWN_DRAIN_MS (4.5s) fires before its own flush deadline (5s), so
      // the teardown here comes from the abort listener alone.
      const rejections = writes
        .slice(64)
        .map((write) => expect(write).rejects.toThrow('Audit shutdown drain deadline exceeded'))
      await jest.advanceTimersByTimeAsync(4500)
      expect(client.end).toHaveBeenCalledTimes(1)
      expect(client.connection.stream.destroy).toHaveBeenCalledTimes(1)
      await Promise.all([...rejections, shutdown])
    } finally {
      jest.useRealTimers()
    }
  })

  it('strips NUL bytes from user-controlled audit fields before writing', async () => {
    const firstInsert = deferred<unknown>()
    const insertStarted = deferred()
    const { batcher, query } = setup(async (sql, params) => {
      if (sql.includes('INSERT INTO audit_log')) {
        insertStarted.resolve()
        await firstInsert.promise
        return []
      }
      return [[{ id: params?.[0] }], 1]
    })
    const log = new AuditLog({
      ...audit('00000000-0000-4000-8000-000000000011'),
      targetId: 'box-\0poison',
      metadata: { name: 'bad\0value', 'bad\0key': 'kept' },
    })
    const inserted = batcher.insert(log)
    await insertStarted.promise

    const completed = batcher.completeHandler(log.id, { targetId: 'fix\0target', metadata: { note: 'ok\0' } })
    firstInsert.resolve([])
    await Promise.all([inserted, completed, batcher.onApplicationShutdown()])

    const insert = query.mock.calls.find(([sql]) => sql.includes('INSERT INTO audit_log'))!
    expect(insert[1]).toEqual(expect.arrayContaining(['box-poison', { name: 'badvalue', badkey: 'kept' }]))
    const update = query.mock.calls.find(([sql]) => sql.includes('UPDATE audit_log'))!
    expect(update[1]).toEqual(expect.arrayContaining(['fixtarget', { note: 'ok' }]))
  })

  it('isolates a poisoned row instead of failing its INSERT group', async () => {
    const healthy = audit('00000000-0000-4000-8000-000000000012')
    const poisoned = audit('00000000-0000-4000-8000-000000000013')
    const { batcher, query } = setup(async (sql, params) => {
      if (sql.includes('INSERT INTO audit_log') && (params as unknown[]).includes(poisoned.id)) {
        throw Object.assign(new Error('invalid byte sequence'), { code: '22021' })
      }
      return []
    })

    const poisonedRejection = expect(batcher.insert(poisoned)).rejects.toThrow('invalid byte sequence')
    await Promise.all([batcher.insert(healthy), poisonedRejection, batcher.onApplicationShutdown()])

    const inserts = query.mock.calls.filter(([sql]) => sql.includes('INSERT INTO audit_log'))
    expect(inserts).toHaveLength(3)
    expect(inserts[0]![1]).toHaveLength(28)
    // Row-by-row isolation preserves the batch order: the poisoned row is
    // retried alone and fails by itself, the healthy one persists.
    expect(inserts[1]![1]).toContain(poisoned.id)
    expect(inserts[2]![1]).not.toContain(poisoned.id)
  })

  it('counts a folded lease renewal once when it fails', async () => {
    const { batcher, query } = setup(async (sql) => {
      if (sql.includes('SET "leaseExpiresAt"')) throw new Error('deadlock detected')
      return []
    })
    const id = '00000000-0000-4000-8000-000000000014'
    const first = expect(batcher.renewLease(id)).rejects.toThrow('deadlock detected')
    const second = expect(batcher.renewLease(id)).rejects.toThrow('deadlock detected')

    await Promise.all([first, second, batcher.onApplicationShutdown()])
    const add = counterAdd('audit_write_queue_dropped_total')
    expect(add).toHaveBeenCalledTimes(1)
    expect(add.mock.calls[0]![0]).toBe(2)
    expect(query.mock.calls.filter(([sql]) => sql.includes('SET "leaseExpiresAt"'))).toHaveLength(1)
  })

  it('rejects waiters with a message-only error that drops other tenants parameters', async () => {
    const { batcher } = setup(async (sql) => {
      if (sql.includes('INSERT INTO audit_log')) {
        throw Object.assign(new Error('violates constraint'), {
          parameters: ['tenant-a@example.test', 'tenant-b@example.test'],
          query: 'INSERT INTO audit_log ...',
        })
      }
      return []
    })

    let caught: unknown
    try {
      await batcher.insert(audit('00000000-0000-4000-8000-000000000015'))
    } catch (error) {
      caught = error
    }
    expect((caught as Error).message).toBe('violates constraint')
    expect((caught as Record<string, unknown>).parameters).toBeUndefined()
    expect((caught as Record<string, unknown>).query).toBeUndefined()
    await batcher.onApplicationShutdown()
  })

  it('aborts the remaining groups after a connection-level failure', async () => {
    const { batcher, query } = setup(async (sql) => {
      if (sql.includes('INSERT INTO audit_log')) {
        throw Object.assign(new Error('server closed the connection'), { code: 'ECONNRESET' })
      }
      if (sql.includes('SET "leaseExpiresAt"')) return [[{ id: '00000000-0000-4000-8000-000000000016' }], 1]
      return []
    })
    const id = '00000000-0000-4000-8000-000000000016'
    const insertRejection = expect(batcher.insert(audit(id))).rejects.toThrow('server closed the connection')
    const leaseRejection = expect(batcher.renewLease(id)).rejects.toThrow('server closed the connection')

    await Promise.all([insertRejection, leaseRejection, batcher.onApplicationShutdown()])
    expect(query.mock.calls.filter(([sql]) => sql.includes('SET "leaseExpiresAt"'))).toHaveLength(0)
  })

  it('counts and logs the statement failure that aborts a flush', async () => {
    const errors = jest.spyOn(Logger.prototype, 'error').mockImplementation(() => undefined)
    const { batcher } = setup(async (sql) => {
      if (sql.includes('INSERT INTO audit_log')) {
        throw Object.assign(new Error('canceling statement due to lock timeout'), { code: '55P03' })
      }
      return []
    })

    const rejection = expect(batcher.insert(audit('00000000-0000-4000-8000-000000000026'))).rejects.toThrow(
      'Audit database operation timed out',
    )
    await Promise.all([rejection, batcher.onApplicationShutdown()])

    expect(counterAdd('audit_write_statement_failures_total').mock.calls).toEqual([[1, { type: 'insert' }]])
    expect(errors).toHaveBeenCalledWith(
      'Audit insert statement failed for 1 commands: canceling statement due to lock timeout',
    )
    errors.mockRestore()
  })

  it('leaves the session untouched when the audit settings never applied', async () => {
    const { batcher, client, query } = setup(async (sql) => {
      if (sql.includes('current_setting')) throw new Error('current_setting failed')
      return []
    })

    await expect(batcher.insert(audit('00000000-0000-4000-8000-000000000017'))).rejects.toThrow(
      'current_setting failed',
    )
    expect(query.mock.calls.filter(([sql]) => sql.includes('set_config'))).toHaveLength(0)
    expect(client.end).not.toHaveBeenCalled()
    expect(client.connection.stream.destroy).not.toHaveBeenCalled()
    await batcher.onApplicationShutdown()
  })

  it('discards a connection whose timeout restoration fails', async () => {
    let setConfigs = 0
    const { batcher, client, runner } = setup(async (sql) => {
      if (sql.includes('current_setting')) return [{ statement_timeout: '30s', lock_timeout: '2s' }]
      if (sql.includes('set_config')) {
        setConfigs += 1
        if (setConfigs > 1) throw new Error('restore failed')
        return []
      }
      return []
    })

    await batcher.insert(audit('00000000-0000-4000-8000-000000000018'))
    await new Promise((resolve) => setImmediate(resolve))
    expect(client.end).toHaveBeenCalled()
    expect(client.connection.stream.destroy).toHaveBeenCalled()
    expect(runner.release).toHaveBeenCalled()
    await batcher.onApplicationShutdown()
  })
})
