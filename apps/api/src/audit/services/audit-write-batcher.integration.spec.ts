import { randomUUID } from 'node:crypto'
import { DataSource } from 'typeorm'
import { AuditLog } from '../entities/audit-log.entity'
import { TypedConfigService } from '../../config/typed-config.service'
import { AuditWriteBatcher } from './audit-write-batcher'
import { AuditWriteWorker } from './audit-write-worker'
import { AuditWriteSink } from './audit-write.types'

const databaseSuite = process.env.DB_HOST ? describe : describe.skip
jest.setTimeout(15000)

databaseSuite.each([false, true])('audit write batching on PostgreSQL (worker: %s)', (worker) => {
  let db: DataSource
  let schema: string
  let writer: AuditWriteSink & { onApplicationShutdown(): Promise<void> }

  beforeEach(async () => {
    // The worker stamps its connections as `boxlite-audit-worker:${schema}`, and
    // PostgreSQL truncates application_name to 63 characters. Keep the schema
    // short enough that the pg_stat_activity filter below stays exact.
    schema = `audit_b_${randomUUID().replaceAll('-', '')}`
    db = await new DataSource({
      type: 'postgres',
      host: process.env.DB_HOST,
      port: Number(process.env.DB_PORT || 5432),
      username: process.env.DB_USERNAME,
      password: process.env.DB_PASSWORD,
      database: process.env.DB_DATABASE,
      schema,
      entities: [AuditLog],
      entitySkipConstructor: true,
      extra: { max: 1, options: `-c search_path=${schema},public` },
    }).initialize()
    await db.query(`CREATE SCHEMA "${schema}"`)
    await db.synchronize()
    const config = {
      get: (key: string) => {
        if (key === 'audit.asyncWritesEnabled' || key === 'audit.writeBatchingEnabled') return true
        if (key === 'audit.consumerThreadEnabled') return worker
        if (key === 'database') {
          return {
            host: process.env.DB_HOST,
            port: Number(process.env.DB_PORT || 5432),
            username: process.env.DB_USERNAME,
            password: process.env.DB_PASSWORD,
            database: process.env.DB_DATABASE,
            tls: { enabled: false },
            pool: { connectionTimeoutMillis: 5000 },
            schema,
          }
        }
        return false
      },
    } as unknown as TypedConfigService
    writer = worker ? new AuditWriteWorker(config) : new AuditWriteBatcher(db.getRepository(AuditLog), config)
  })

  afterEach(async () => {
    await writer?.onApplicationShutdown()
    if (db?.isInitialized) {
      await db.query(`DROP SCHEMA "${schema}" CASCADE`)
      await db.destroy()
    }
  })

  function audit(): AuditLog {
    return new AuditLog({
      actorId: 'actor',
      actorEmail: '',
      organizationId: 'org-before',
      action: 'create',
      metadata: { request: true },
    })
  }

  it('persists a folded final outcome and merges request and result metadata', async () => {
    const log = audit()
    await Promise.all([
      writer.insert(log),
      writer.completeHandler(log.id, {
        statusCode: 201,
        targetId: 'box-1',
        organizationId: 'org-after',
        metadata: { result: 'created' },
      }),
    ])

    expect(await db.query('SELECT * FROM audit_log WHERE id = $1', [log.id])).toEqual([
      expect.objectContaining({
        id: log.id,
        statusCode: 201,
        targetId: 'box-1',
        organizationId: 'org-after',
        metadata: { request: true, result: 'created' },
      }),
    ])
  })

  it('does not overwrite reconciled rows or recreate published rows', async () => {
    const reconciled = audit()
    const published = audit()
    await Promise.all([writer.insert(reconciled), writer.insert(published)])
    await db.query('UPDATE audit_log SET "statusCode" = 0 WHERE id = $1', [reconciled.id])
    await db.query('DELETE FROM audit_log WHERE id = $1', [published.id])

    await expect(writer.completeHandler(reconciled.id, { statusCode: 200 })).rejects.toThrow('not found')
    await expect(writer.completeHandler(published.id, { statusCode: 200 })).rejects.toThrow('not found')
    expect(await db.query('SELECT id, "statusCode" FROM audit_log ORDER BY id', [])).toEqual([
      { id: reconciled.id, statusCode: 0 },
    ])
  })

  it('completes a leased response and clears its lease', async () => {
    const log = audit()
    await Promise.all([
      writer.insert(log),
      writer.renewLease(log.id, true),
      writer.completeResponse(log.id, { statusCode: 204 }),
    ])

    expect(await db.query('SELECT "statusCode", "leaseExpiresAt" FROM audit_log WHERE id = $1', [log.id])).toEqual([
      { statusCode: 204, leaseExpiresAt: null },
    ])
  })

  it('rejects a late response completion after reconciliation', async () => {
    const log = audit()
    await Promise.all([writer.insert(log), writer.renewLease(log.id, true)])
    await db.query('UPDATE audit_log SET "statusCode" = 0 WHERE id = $1', [log.id])

    await expect(writer.completeResponse(log.id, { statusCode: 204 })).rejects.toThrow('not found')
    expect(await db.query('SELECT "statusCode" FROM audit_log WHERE id = $1', [log.id])).toEqual([{ statusCode: 0 }])
  })

  it('keeps a pending row when completion fails after a successful INSERT', async () => {
    const log = audit()
    await writer.insert(log)

    await expect(
      writer.completeHandler(log.id, { statusCode: 'not-an-integer' as unknown as number }),
    ).rejects.toThrow()
    expect(await db.query('SELECT "statusCode" FROM audit_log WHERE id = $1', [log.id])).toEqual([{ statusCode: null }])
  })

  it('restores connection timeouts before returning the connection to the shared pool', async () => {
    const log = audit()
    if (!worker) {
      // The batcher borrows the API pool; preset the session values it must restore.
      await db.query("SELECT set_config('statement_timeout', '30s', false), set_config('lock_timeout', '2s', false)")
    }
    await writer.insert(log)

    const expected = worker
      ? { statement_timeout: '0', lock_timeout: '0' }
      : { statement_timeout: '30s', lock_timeout: '2s' }
    expect(await db.query('SHOW statement_timeout')).toEqual([{ statement_timeout: expected.statement_timeout }])
    expect(await db.query('SHOW lock_timeout')).toEqual([{ lock_timeout: expected.lock_timeout }])
  })

  it('isolates a poisoned INSERT row instead of dropping its valid batch mates', async () => {
    const valid = audit()
    const invalid = audit()
    invalid.action = null as unknown as string
    const invalidInsert = expect(writer.insert(invalid)).rejects.toThrow()
    const validInsert = writer.insert(valid)
    const validComplete = writer.completeHandler(valid.id, { statusCode: 201 })
    const invalidComplete = expect(writer.completeHandler(invalid.id, { statusCode: 500 })).rejects.toThrow()
    await Promise.all([validInsert, validComplete, invalidInsert, invalidComplete])
    expect(await db.query('SELECT id, "statusCode" FROM audit_log')).toEqual([{ id: valid.id, statusCode: 201 }])

    const later = audit()
    await Promise.all([writer.insert(later), writer.completeHandler(later.id, { statusCode: 200 })])
    // UUID ordering is unrelated to insertion order; assert per row instead.
    expect(await db.query('SELECT id, "statusCode" FROM audit_log WHERE id = $1', [valid.id])).toEqual([
      { id: valid.id, statusCode: 201 },
    ])
    expect(await db.query('SELECT id, "statusCode" FROM audit_log WHERE id = $1', [later.id])).toEqual([
      { id: later.id, statusCode: 200 },
    ])
  })

  it('keeps persisting audits after the database kills the checked-out connection', async () => {
    if (!worker) return // the shared pool's client lifecycle belongs to the API's TypeORM pool
    await writer.insert(audit())

    const victim = audit()
    let backend: { pid: number } | undefined
    await db.query('BEGIN')
    try {
      // Hold an exclusive lock so the worker's next INSERT waits, then kill its
      // backend mid-statement instead of letting the lock timeout fire. The
      // schema-scoped application_name and the Lock wait_event pin the victim:
      // parallel suites run their own boxlite-audit-worker threads.
      await db.query('LOCK TABLE audit_log IN ACCESS EXCLUSIVE MODE')
      // Attach the assertion up front: the statement may already reject while
      // the loop below is still polling for its backend. Ruling out the deadline
      // mapping keeps the 1s lock_timeout from standing in for the disconnect;
      // the driver's own message depends on the server's lc_messages.
      const flushing = expect(writer.insert(victim)).rejects.not.toThrow('Audit database operation timed out')
      for (let attempt = 0; attempt < 300 && !backend; attempt++) {
        // pg_stat_activity is snapshotted for the whole lock-holding transaction;
        // refresh it to see a backend that started waiting after the first poll.
        await db.query('SELECT pg_stat_clear_snapshot()')
        ;[backend] = await db.query(
          "SELECT pid FROM pg_stat_activity WHERE application_name = $1 AND wait_event_type = 'Lock'",
          [`boxlite-audit-worker:${schema}`],
        )
        if (!backend) await new Promise((resolve) => setTimeout(resolve, 20))
      }
      expect(backend).toBeDefined()
      await db.query('SELECT pg_terminate_backend($1)', [backend!.pid])
      await flushing
    } finally {
      await db.query('ROLLBACK')
    }
    expect(await db.query('SELECT id FROM audit_log WHERE id = $1', [victim.id])).toEqual([])

    const next = audit()
    await Promise.all([writer.insert(next), writer.completeHandler(next.id, { statusCode: 200 })])
    expect(await db.query('SELECT id, "statusCode" FROM audit_log WHERE id = $1', [next.id])).toEqual([
      { id: next.id, statusCode: 200 },
    ])
  })

  it('maps a real PostgreSQL lock timeout to the audit deadline error and keeps serving', async () => {
    if (!worker) return
    // Warm the worker thread and its connection so the lock wait starts promptly.
    await writer.insert(audit())
    await db.query('BEGIN')
    let backend: { pid: number } | undefined
    try {
      await db.query('LOCK TABLE audit_log IN ACCESS EXCLUSIVE MODE')
      // The lock_timeout that withConnection derives from the audit deadline
      // (1s) ends the statement. Attach the assertion up front so the rejection
      // is handled while the loop below is still polling for the backend.
      const blocked = expect(writer.insert(audit())).rejects.toThrow('Audit database operation timed out')
      for (let attempt = 0; attempt < 300 && !backend; attempt++) {
        await db.query('SELECT pg_stat_clear_snapshot()')
        ;[backend] = await db.query(
          "SELECT pid FROM pg_stat_activity WHERE application_name = $1 AND wait_event_type = 'Lock'",
          [`boxlite-audit-worker:${schema}`],
        )
        if (!backend) await new Promise((resolve) => setTimeout(resolve, 20))
      }
      expect(backend).toBeDefined()
      await blocked
    } finally {
      await db.query('ROLLBACK')
    }

    const next = audit()
    await Promise.all([writer.insert(next), writer.completeHandler(next.id, { statusCode: 200 })])
    expect(await db.query('SELECT id, "statusCode" FROM audit_log WHERE id = $1', [next.id])).toEqual([
      { id: next.id, statusCode: 200 },
    ])
  })
})
