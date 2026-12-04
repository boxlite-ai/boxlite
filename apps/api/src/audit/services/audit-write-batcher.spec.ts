import { Repository } from 'typeorm'
import { AuditLog } from '../entities/audit-log.entity'
import { TypedConfigService } from '../../config/typed-config.service'
import { AuditWriteBatcher } from './audit-write-batcher'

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

function setup(queryImplementation?: (sql: string, params?: unknown[]) => Promise<unknown>) {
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
  const config = {
    get: (key: string) => ['audit.asyncWritesEnabled', 'audit.writeBatchingEnabled'].includes(key),
  } as unknown as TypedConfigService
  return { batcher: new AuditWriteBatcher(repository, config), query, client }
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

  it('drops in-flight and queued commands when shutdown draining exceeds five seconds', async () => {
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
      expect(client.connection.stream.destroy).toHaveBeenCalled()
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
})
