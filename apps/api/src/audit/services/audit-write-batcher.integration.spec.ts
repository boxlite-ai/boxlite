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
    schema = `audit_batch_${randomUUID().replaceAll('-', '')}`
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
    await writer.insert(log)

    expect(await db.query('SHOW statement_timeout')).toEqual([{ statement_timeout: '0' }])
    expect(await db.query('SHOW lock_timeout')).toEqual([{ lock_timeout: '0' }])
  })

  it('drops the atomic folded INSERT group without suppressing later audits', async () => {
    const valid = audit()
    const invalid = audit()
    invalid.action = null as unknown as string
    const first = Promise.all([
      writer.insert(valid),
      writer.insert(invalid),
      writer.completeHandler(valid.id, { statusCode: 201 }),
      writer.completeHandler(invalid.id, { statusCode: 500 }),
    ])
    await expect(first).rejects.toThrow()
    expect(await db.query('SELECT id FROM audit_log')).toEqual([])

    const later = audit()
    await Promise.all([writer.insert(later), writer.completeHandler(later.id, { statusCode: 200 })])
    expect(await db.query('SELECT id, "statusCode" FROM audit_log')).toEqual([{ id: later.id, statusCode: 200 }])
  })
})
