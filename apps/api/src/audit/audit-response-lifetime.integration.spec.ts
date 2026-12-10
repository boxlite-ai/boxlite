import { randomUUID } from 'node:crypto'
import { AddressInfo } from 'node:net'
import { ClientRequest, createServer, request, Server, ServerResponse } from 'node:http'
import { INestApplication } from '@nestjs/common'
import { Test } from '@nestjs/testing'
import { Reflector } from '@nestjs/core'
import { DataSource } from 'typeorm'
import { AuditLog } from './entities/audit-log.entity'
import { AuditService } from './services/audit.service'
import { AuditWriteBatcher } from './services/audit-write-batcher'
import { AuditWriteWorker } from './services/audit-write-worker'
import { AuditInterceptor } from './interceptors/audit.interceptor'
import { AuditLogSubscriber } from './subscribers/audit-log.subscriber'
import { BoxliteProxyController } from '../boxlite-rest/boxlite-proxy.controller'
import { RunnerProxyAgents } from '../boxlite-rest/runner-proxy-agents'
import { BoxService } from '../box/services/box.service'
import { OrganizationService } from '../organization/services/organization.service'
import { RunnerService } from '../box/services/runner.service'
import { BoxAutoResumeService } from '../box/services/box-auto-resume.service'
import { TunnelService } from '../box/services/tunnel.service'
import { CombinedAuthGuard } from '../auth/combined-auth.guard'
import { OrganizationResourceActionGuard } from '../organization/guards/organization-resource-action.guard'
import { AddAuditResponseLease1794300000000 } from '../migrations/pre-deploy/1794300000000-add-audit-response-lease-migration'

jest.mock('http-proxy-middleware', () =>
  process.getBuiltinModule('node:module').createRequire(__filename)('http-proxy-middleware'),
)

const databaseSuite = process.env.DB_HOST ? describe : describe.skip
jest.setTimeout(15000)
databaseSuite.each([
  { asyncWrites: false, writeBatching: false },
  { asyncWrites: true, writeBatching: false },
  { asyncWrites: true, writeBatching: true, writeWorker: false },
  { asyncWrites: true, writeBatching: true, writeWorker: true },
])(
  'response audit lifetime on PostgreSQL (async: $asyncWrites, batching: $writeBatching, worker: $writeWorker)',
  ({ asyncWrites, writeBatching, writeWorker = false }) => {
    let db: DataSource
    let schema: string
    let app: INestApplication
    let proxyAgents: RunnerProxyAgents
    let batcher: AuditWriteBatcher
    let writerWorker: AuditWriteWorker | undefined
    let upstream: Server
    let upstreamResponse: ServerResponse
    let client: ClientRequest
    let service: AuditService
    let publisher: { write: jest.Mock }
    let forwarded: Promise<void>
    let markForwarded: () => void
    let terminalWrite: Promise<void>
    let markTerminalWrite: () => void
    let leaseAcquired: boolean
    let latestLease: { ready: Promise<void> } | undefined
    let uploadReceived: Promise<void>

    beforeEach(async () => {
      leaseAcquired = false
      latestLease = undefined
      terminalWrite = new Promise((resolve) => (markTerminalWrite = resolve))
      schema = `audit_response_${randomUUID().replaceAll('-', '')}`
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
        extra: { options: `-c search_path=${schema},public` },
      }).initialize()
      await db.query(`CREATE SCHEMA "${schema}"`)
      await db.synchronize()
      new AuditLogSubscriber(db)
      publisher = { write: jest.fn().mockResolvedValue(undefined) }
      const config = {
        get: (key: string) => {
          if (key === 'audit.asyncWritesEnabled') return asyncWrites
          if (key === 'audit.writeBatchingEnabled') return writeBatching
          if (key === 'audit.consumerThreadEnabled') return writeWorker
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
        getOrThrow: () => 500,
      } as never
      batcher = new AuditWriteBatcher(db.getRepository(AuditLog), config)
      writerWorker = writeWorker ? new AuditWriteWorker(config) : undefined
      service = new AuditService(
        db.getRepository(AuditLog),
        config,
        {
          acquireLease: async () => ({ signal: new AbortController().signal, release: async () => undefined }),
          lock: async () => true,
          unlock: async () => undefined,
        } as never,
        {} as never,
        {} as never,
        publisher,
        batcher,
        writerWorker,
      )
      const acquire = service.leasePendingLog.bind(service)
      jest.spyOn(service, 'leasePendingLog').mockImplementation((id, timeout, pending) => {
        const lease = acquire(id, timeout, pending)
        leaseAcquired = true
        latestLease = lease
        return {
          signal: lease.signal,
          ready: lease.ready,
          complete: (result) => lease.complete(result).finally(markTerminalWrite),
        }
      })
      forwarded = new Promise((resolve) => (markForwarded = resolve))
      upstream = createServer((req, res) => {
        uploadReceived = new Promise((resolve) => req.once('end', resolve))
        req.resume()
        upstreamResponse = res
        markForwarded()
      })
      await new Promise<void>((resolve) => upstream.listen(0, '127.0.0.1', resolve))
      proxyAgents = new RunnerProxyAgents()
      const module = await Test.createTestingModule({
        controllers: [BoxliteProxyController],
        providers: [
          {
            provide: BoxService,
            useValue: {
              findStartedExecAdmissionById: async () => null,
              findOneByIdOrName: async () => ({
                id: 'box-id',
                runnerId: 'runner',
                state: 'started',
                desiredState: 'started',
              }),
              updateLastActivityAt: async () => undefined,
            },
          },
          {
            provide: RunnerService,
            useValue: {
              findOne: async () => ({ apiUrl: `http://127.0.0.1:${(upstream.address() as AddressInfo).port}` }),
            },
          },
          { provide: BoxAutoResumeService, useValue: {} },
          { provide: TunnelService, useValue: {} },
          { provide: RunnerProxyAgents, useValue: proxyAgents },
          { provide: OrganizationService, useValue: { assertOrganizationIsNotSuspended: jest.fn() } },
        ],
      })
        .overrideGuard(CombinedAuthGuard)
        .useValue({
          canActivate: (ctx) => {
            ctx.switchToHttp().getRequest().user = {
              userId: 'actor',
              email: '',
              organizationId: 'org',
              organization: { id: 'org' },
            }
            return true
          },
        })
        .overrideGuard(OrganizationResourceActionGuard)
        .useValue({ canActivate: () => true })
        .compile()
      app = module.createNestApplication()
      app.useGlobalInterceptors(new AuditInterceptor(new Reflector(), service))
      await app.listen(0, '127.0.0.1')
    })

    afterEach(async () => {
      client?.destroy()
      upstreamResponse?.destroy()
      upstream?.closeAllConnections()
      await app?.close()
      proxyAgents?.onModuleDestroy()
      await writerWorker?.onApplicationShutdown()
      await batcher?.onApplicationShutdown()
      if (leaseAcquired) await terminalWrite
      if (upstream) await new Promise<void>((resolve) => upstream.close(() => resolve()))
      if (db?.isInitialized) {
        await db.query(`DROP SCHEMA "${schema}" CASCADE`)
        await db.destroy()
      }
    })

    async function upload() {
      const completed = new Promise<number>((resolve, reject) => {
        client = request(
          `http://127.0.0.1:${(app.getHttpServer().address() as AddressInfo).port}/v1/boxes/box-id/files`,
          { method: 'PUT' },
          (res) => {
            res.resume()
            res.on('end', () => resolve(res.statusCode!))
          },
        )
        client.on('error', reject)
        client.write('upload-in-progress')
      })
      // Register rejection handling before test cleanup may destroy a pending upload.
      void completed.catch(() => undefined)
      await forwarded
      let row: { id: string } | undefined
      for (let attempt = 0; attempt < 250 && !row; attempt++) {
        ;[row] = await db.query('SELECT id FROM audit_log')
        if (!row) await new Promise((resolve) => setTimeout(resolve, 20))
      }
      expect(row).toBeDefined()
      // Age the row only once its initial lease acquisition is durable, or the
      // renewal could restore a fresh lease after the aging and break the race.
      await latestLease?.ready.catch(() => undefined)
      await db.query('UPDATE audit_log SET "createdAt" = now() - interval \'40 minutes\' WHERE id = $1', [row!.id])
      return { id: row!.id, completed }
    }

    async function finish(completed: Promise<number>) {
      client.end('last-chunk')
      await uploadReceived
      upstreamResponse.writeHead(204).end()
      expect(await completed).toBe(204)
      await terminalWrite
    }

    it('preserves the business result according to the audit write mode when INSERT fails', async () => {
      if (asyncWrites) jest.spyOn(service, 'createLogAsync').mockRejectedValueOnce(new Error('insert failed'))
      else jest.spyOn(service, 'createLog').mockRejectedValueOnce(new Error('insert failed'))
      const completed = new Promise<number>((resolve, reject) => {
        client = request(
          `http://127.0.0.1:${(app.getHttpServer().address() as AddressInfo).port}/v1/boxes/box-id/files`,
          { method: 'PUT' },
          (res) => {
            res.resume()
            res.on('end', () => resolve(res.statusCode!))
          },
        )
        client.on('error', reject)
      })
      client.end('body')
      if (asyncWrites) {
        await forwarded
        await uploadReceived
        upstreamResponse.writeHead(204).end()
      }

      expect(await completed).toBe(asyncWrites ? 204 : 500)
    })

    it('adds a nullable lease to existing rows and can roll it back', async () => {
      const runner = db.createQueryRunner()
      const migration = new AddAuditResponseLease1794300000000()
      try {
        await migration.down(runner)
        const id = randomUUID()
        await db.query('INSERT INTO audit_log (id, "actorId", action) VALUES ($1, $2, $3)', [id, 'actor', 'create'])
        await migration.up(runner)
        expect(await db.query('SELECT id, "leaseExpiresAt" FROM audit_log')).toEqual([{ id, leaseExpiresAt: null }])
        await migration.down(runner)
        expect(await db.query('SELECT id FROM audit_log')).toEqual([{ id }])
      } finally {
        await runner.release()
      }
    })

    it('keeps an active old upload pending through reconciliation and publishing', async () => {
      const { id, completed } = await upload()
      await service.resolveDanglingLogs()
      await service.publishAuditLogs()
      expect(publisher.write).not.toHaveBeenCalled()
      expect(await db.query('SELECT "statusCode" FROM audit_log WHERE id = $1', [id])).toEqual([{ statusCode: null }])
      await finish(completed)
      expect(await db.query('SELECT "statusCode" FROM audit_log WHERE id = $1', [id])).toEqual([{ statusCode: 204 }])
      await service.publishAuditLogs()
      expect(publisher.write).toHaveBeenCalledWith([expect.objectContaining({ id, statusCode: 204 })])
    })

    it.each([false, true])(
      'does not rewrite or recreate an expired audit after late finish (published: %s)',
      async (publish) => {
        const { id, completed } = await upload()
        await db.query('UPDATE audit_log SET "leaseExpiresAt" = now() - interval \'1 second\' WHERE id = $1', [id])
        await service.resolveDanglingLogs()
        expect(await db.query('SELECT "statusCode" FROM audit_log WHERE id = $1', [id])).toEqual([{ statusCode: 0 }])
        if (publish) await service.publishAuditLogs()
        await finish(completed)
        expect(await db.query('SELECT "statusCode" FROM audit_log WHERE id = $1', [id])).toEqual(
          publish ? [] : [{ statusCode: 0 }],
        )
      },
    )
  },
)
