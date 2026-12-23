import { randomUUID } from 'node:crypto'
import http from 'node:http'
import { AddressInfo } from 'node:net'
import { DataSource } from 'typeorm'
import { AddSecretCredential1794873600000 } from '../../migrations/pre-deploy/1794873600000-add-secret-credential-migration'
import { SecretCredentialService } from './secret-credential.service'
import { BoxService } from './box.service'
import { JobService } from './job.service'
import { Job } from '../entities/job.entity'
import { BoxMigration } from '../entities/box-migration.entity'
import { Runner } from '../entities/runner.entity'
import { RunnerAdapterV2 } from '../runner-adapter/runnerAdapter.v2'
import { JobType } from '../enums/job-type.enum'
import { JobStatus } from '../enums/job-status.enum'
import { ResourceType } from '../enums/resource-type.enum'
import { RunnerState } from '../enums/runner-state.enum'
import { JobConflictError } from '../errors/job-conflict.error'
import { BoxState } from '../enums/box-state.enum'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { Box } from '../entities/box.entity'
import { BoxLastActivity } from '../entities/box-last-activity.entity'
import { BoxCheckpointState } from '../entities/box-checkpoint-state.entity'
import { BoxRepository } from '../repositories/box.repository'
import { BoxConflictError } from '../errors/box-conflict.error'
import { Context } from '../../common/context/context'
import { BoxEvents } from '../constants/box-events.constants'
;(process.env.DB_HOST ? describe : describe.skip)('Credential lifecycle transactions', () => {
  let db: DataSource
  let credentials: SecretCredentialService
  let repository: BoxRepository
  let box: Box
  const schema = `credential_lifecycle_${randomUUID().replaceAll('-', '')}`
  const binding = {
    runnerId: randomUUID(),
    boxId: 'box-review',
    organizationId: randomUUID(),
    secretIds: [randomUUID()],
  }
  beforeAll(async () => {
    db = await new DataSource({
      type: 'postgres',
      host: process.env.DB_HOST,
      port: Number(process.env.DB_PORT || 5432),
      username: process.env.DB_USERNAME,
      password: process.env.DB_PASSWORD,
      database: process.env.DB_DATABASE,
      schema,
      entities: [Job, Box, BoxLastActivity, BoxCheckpointState, BoxMigration, Runner],
      entitySkipConstructor: true,
      extra: { application_name: schema, options: `-c search_path=${schema},public` },
    }).initialize()
    await db.query(`CREATE SCHEMA "${schema}"`)
    await db.synchronize()
    await db.query(
      'CREATE TABLE organization_activation_facts ("organizationId" uuid PRIMARY KEY, "lastBoxCreatedAt" timestamptz, "lastBoxModifiedAt" timestamptz)',
    )
    repository = new BoxRepository(
      db,
      { emit: jest.fn() } as any,
      {
        invalidate: jest.fn(),
        invalidateAndWait: jest.fn().mockResolvedValue(undefined),
        invalidateOrgId: jest.fn(),
        invalidateAuthToken: jest.fn(),
      } as any,
    )
    const qr = db.createQueryRunner()
    try {
      await new AddSecretCredential1794873600000().up(qr)
    } finally {
      await qr.release()
    }
    credentials = new SecretCredentialService(db)
  })
  beforeEach(async () => {
    await db.query('TRUNCATE box CASCADE')
    await db.query('TRUNCATE job')
    box = new Box('us', 'credential-test')
    Object.assign(box, {
      organizationId: binding.organizationId,
      runnerId: binding.runnerId,
      osUser: 'root',
      labels: {},
      pending: false,
      state: BoxState.STOPPED,
      desiredState: BoxDesiredState.STOPPED,
    })
    await db.getRepository(Box).save(box)
    binding.boxId = box.id
  })
  afterAll(async () => {
    if (db?.isInitialized) {
      await db.query(`DROP SCHEMA "${schema}" CASCADE`)
      await db.destroy()
    }
  })
  function lifecycleService(): BoxService {
    const boxes = Object.create(BoxService.prototype)
    Object.assign(boxes, {
      findOneByIdOrName: async () => repository.findOneBy({ id: box.id }),
      boxRepository: repository,
      eventEmitter: { emit: jest.fn() },
    })
    return boxes
  }
  it('deleted Box credential should be inactive', async () => {
    const issued = await credentials.issue(binding)
    await lifecycleService().destroy(box.id, box.organizationId, Context.user())
    expect((await db.query('SELECT "desiredState" FROM box'))[0].desiredState).toBe(BoxDesiredState.DESTROYED)
    expect(await credentials.consume(issued.token, binding.runnerId)).toEqual({ active: false })
  })
  it('keeps credentials when the conditional deletion loses a race', async () => {
    const issued = await credentials.issue(binding)
    await db.getRepository(Box).update(box.id, { pending: true })

    await expect(repository.requestDestroy(box)).rejects.toBeInstanceOf(BoxConflictError)

    expect((await repository.findOneBy({ id: box.id }))?.desiredState).toBe(BoxDesiredState.STOPPED)
    expect(await credentials.consume(issued.token, binding.runnerId)).toMatchObject({ active: true })
  })

  it('uses the Runner committed by a concurrent import for destroy reconciliation', async () => {
    const boxes = lifecycleService()
    const emit = (boxes as any).eventEmitter.emit as jest.Mock
    const importedRunnerId = randomUUID()
    const requestDestroy = repository.requestDestroy.bind(repository)
    const destroy = jest.spyOn(repository, 'requestDestroy').mockImplementation(async (staleBox) => {
      await db.getRepository(Box).update(staleBox.id, { runnerId: importedRunnerId })
      return requestDestroy(staleBox)
    })
    try {
      const destroyed = await boxes.destroy(box.id, box.organizationId, Context.user())

      expect(destroyed.runnerId).toBe(importedRunnerId)
      expect(emit).toHaveBeenCalledWith(
        BoxEvents.DESTROYED,
        expect.objectContaining({ box: expect.objectContaining({ runnerId: importedRunnerId }) }),
      )
    } finally {
      destroy.mockRestore()
    }
  })

  it('releases the Runner when deleting an archived Box', async () => {
    box.state = BoxState.ARCHIVED
    await db.getRepository(Box).save(box)

    await repository.requestDestroy(box)

    expect((await db.query('SELECT "runnerId" FROM box WHERE id = $1', [box.id]))[0].runnerId).toBeNull()
  })

  it('keeps terminal pending=false when destroy retries an already-destroyed Box', async () => {
    await db.getRepository(Box).update(box.id, {
      state: BoxState.DESTROYED,
      desiredState: BoxDesiredState.DESTROYED,
      pending: false,
      runnerId: null,
    })
    const terminal = await db.getRepository(Box).findOneByOrFail({ id: box.id })

    await repository.requestDestroy(terminal)

    expect((await db.query('SELECT pending FROM box WHERE id = $1', [box.id]))[0].pending).toBe(false)
  })

  it('duplicate rejected job should leave exactly one credential', async () => {
    const jobs = new JobService(
      db.getRepository(Job),
      { find: async () => [] } as any,
      { lpush: jest.fn() } as any,
      {} as any,
    )
    const adapter = new RunnerAdapterV2(repository, db.getRepository(Job), jobs)
    Object.assign(adapter, { config: { get: () => true }, credentials })
    await adapter.init({ id: binding.runnerId } as any)
    const box = {
      id: binding.boxId,
      organizationId: binding.organizationId,
      secrets: [{ secretId: binding.secretIds[0], name: 'review' }],
    } as any
    await adapter.createBox(box, 'base')
    await expect(adapter.createBox(box, 'base')).rejects.toBeInstanceOf(JobConflictError)
    expect(await db.getRepository(Job).count()).toBe(1)
    expect((await db.query('SELECT id FROM secret_credential')).length).toBe(1)
  })
  it('refuses issuance after deletion without inserting a credential', async () => {
    await lifecycleService().destroy(box.id, box.organizationId, Context.user())
    await expect(credentials.issue(binding)).rejects.toThrow('Could not issue secret credential')
    expect(await db.query('SELECT id FROM secret_credential')).toEqual([])
  })

  it.each(['runnerId', 'organizationId'] as const)('refuses a stale %s binding', async (field) => {
    await expect(credentials.issue({ ...binding, [field]: randomUUID() })).rejects.toThrow(
      'Could not issue secret credential',
    )
    expect(await db.query('SELECT id FROM secret_credential')).toEqual([])
  })

  it('rolls deletion back if credential revocation fails', async () => {
    const issued = await credentials.issue(binding)
    await db.query(`CREATE FUNCTION reject_revocation() RETURNS trigger LANGUAGE plpgsql AS $$
      BEGIN RAISE EXCEPTION 'test revocation failure'; END $$`)
    await db.query(
      'CREATE TRIGGER reject_revocation BEFORE DELETE ON secret_credential FOR EACH ROW EXECUTE FUNCTION reject_revocation()',
    )
    try {
      await expect(lifecycleService().destroy(box.id, box.organizationId, Context.user())).rejects.toThrow(
        'test revocation failure',
      )
      expect((await repository.findOneBy({ id: box.id })).desiredState).toBe(BoxDesiredState.STOPPED)
      expect(await credentials.consume(issued.token, binding.runnerId)).toMatchObject({ active: true })
    } finally {
      await db.query('DROP TRIGGER reject_revocation ON secret_credential')
      await db.query('DROP FUNCTION reject_revocation()')
    }
  })
  it('waits for an in-flight deletion and refuses issuance after it commits', async () => {
    const deletion = db.createQueryRunner()
    await deletion.startTransaction()
    let issuing: Promise<unknown> | undefined
    try {
      await deletion.query('SELECT id FROM box WHERE id = $1 FOR UPDATE', [box.id])
      issuing = credentials.issue(binding).catch((error) => error)
      const deadline = Date.now() + 3000
      let blocked = false
      while (Date.now() < deadline) {
        const [row] = await db.query(
          "SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE application_name = $1 AND wait_event_type = 'Lock' AND query LIKE 'SELECT id FROM box WHERE%') AS blocked",
          [schema],
        )
        if (row.blocked) {
          blocked = true
          break
        }
        await new Promise((resolve) => setTimeout(resolve, 10))
      }
      expect(blocked).toBe(true)
      await deletion.query('UPDATE box SET "desiredState" = \'destroyed\' WHERE id = $1', [box.id])
      await deletion.commitTransaction()
      expect(await issuing).toMatchObject({ message: 'Could not issue secret credential' })
      expect(await db.query('SELECT id FROM secret_credential')).toEqual([])
    } finally {
      if (deletion.isTransactionActive) await deletion.rollbackTransaction()
      await deletion.release()
      await issuing
    }
  })
  it.each([true, false])('notifies after job visibility and Box lock release with credentials=%s', async (enabled) => {
    let atNotification: { jobs: number; boxLocked: boolean } | undefined
    const jobs = new JobService(
      db.getRepository(Job),
      { find: async () => [] } as any,
      {
        lpush: async () => {
          const observer = db.createQueryRunner()
          await observer.startTransaction()
          try {
            const [{ count }] = await observer.query('SELECT count(*)::int FROM job')
            let boxLocked = false
            try {
              await observer.query('SELECT id FROM box WHERE id = $1 FOR UPDATE NOWAIT', [box.id])
            } catch (error) {
              if (error.code !== '55P03') throw error
              boxLocked = true
            }
            atNotification = { jobs: count, boxLocked }
          } finally {
            await observer.rollbackTransaction()
            await observer.release()
          }
        },
      } as any,
      {} as any,
    )
    const adapter = new RunnerAdapterV2(repository, db.getRepository(Job), jobs)
    Object.assign(adapter, { config: { get: () => enabled }, credentials })
    await adapter.init({ id: binding.runnerId } as any)
    await adapter.createBox(
      { ...box, secrets: enabled ? [{ secretId: binding.secretIds[0], name: 'test' }] : [] } as any,
      'base',
    )
    expect(await db.getRepository(Job).count()).toBe(1)
    expect(atNotification).toEqual({ jobs: 1, boxLocked: false })
  })

  it('directly dispatches a visible secret-bearing IN_PROGRESS job after releasing the Box lock', async () => {
    let atDispatch: { jobs: number; boxLocked: boolean; directDispatching: boolean; listed: number } | undefined
    let jobs: JobService
    let dispatchedJob: any
    let authorization: string | undefined
    let dispatchError: unknown
    const server = http.createServer((request, response) => {
      void (async () => {
        try {
          authorization = request.headers.authorization
          const chunks: Buffer[] = []
          for await (const chunk of request) chunks.push(Buffer.from(chunk))
          dispatchedJob = JSON.parse(Buffer.concat(chunks).toString('utf8'))
          expect(request.method).toBe('POST')
          expect(request.url).toMatch(/^\/internal\/jobs\/.+\/direct-create$/)

          const observer = db.createQueryRunner()
          await observer.startTransaction()
          try {
            const [{ count }] = await observer.query('SELECT count(*)::int FROM job')
            let boxLocked = false
            try {
              await observer.query('SELECT id FROM box WHERE id = $1 FOR UPDATE NOWAIT', [box.id])
            } catch (error) {
              if (error.code !== '55P03') throw error
              boxLocked = true
            }
            const [{ directDispatching }] = await observer.query('SELECT "directDispatching" FROM "job"')
            // The POST is still in flight: the flag must keep the row out of the
            // recovery listing, the startup replay's only data source.
            const listed = await jobs.findJobsForRunner(binding.runnerId, JobStatus.IN_PROGRESS)
            atDispatch = { jobs: count, boxLocked, directDispatching, listed: listed.total }
          } finally {
            await observer.rollbackTransaction()
            await observer.release()
          }
          response.writeHead(202).end()
        } catch (error) {
          dispatchError = error
          response.writeHead(500).end()
        }
      })()
    })
    await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve))
    try {
      const address = server.address() as AddressInfo
      const lpush = jest.fn()
      jobs = new JobService(
        db.getRepository(Job),
        {} as any,
        { lpush } as any,
        { handleJobCompletion: jest.fn().mockResolvedValue(undefined) } as any,
      )
      const adapter = new RunnerAdapterV2(repository, db.getRepository(Job), jobs)
      Object.assign(adapter, {
        config: {
          get: (key: string) => key === 'secretServer.enabled' || key === 'runnerDirectCreate.enabled',
        },
        credentials,
      })
      await adapter.init({
        id: binding.runnerId,
        state: RunnerState.READY,
        capabilities: ['direct-create-v1'],
        apiUrl: `http://127.0.0.1:${address.port}`,
        apiKey: 'runner-direct-key',
      } as any)

      await adapter.createBox({ ...box, secrets: [{ secretId: binding.secretIds[0], name: 'test' }] } as any, 'base')

      expect(dispatchError).toBeUndefined()
      expect(authorization).toBe('Bearer runner-direct-key')
      expect(atDispatch).toEqual({ jobs: 1, boxLocked: false, directDispatching: true, listed: 0 })
      expect(dispatchedJob).toEqual(
        expect.objectContaining({
          type: JobType.CREATE_BOX,
          status: JobStatus.IN_PROGRESS,
          resourceType: ResourceType.BOX,
          resourceId: box.id,
          createdAt: expect.any(String),
          updatedAt: expect.any(String),
        }),
      )
      expect(JSON.parse(dispatchedJob.payload).secretCredential).toBeDefined()
      // The intake answered 202, so the row left the direct-dispatching state:
      // a restart replays it like any other claimed IN_PROGRESS job.
      expect(await db.getRepository(Job).findOneByOrFail({ id: dispatchedJob.id })).toEqual(
        expect.objectContaining({
          status: JobStatus.IN_PROGRESS,
          startedAt: expect.any(Date),
          directDispatching: false,
        }),
      )
      // Back in the recovery listing, so a restart replays it.
      expect(await jobs.findJobsForRunner(binding.runnerId, JobStatus.IN_PROGRESS)).toEqual(
        expect.objectContaining({ total: 1 }),
      )
      expect(lpush).not.toHaveBeenCalled()
    } finally {
      await new Promise<void>((resolve, reject) => server.close((error) => (error ? reject(error) : resolve())))
    }
  })

  async function directAdapter(port: number, lpush: jest.Mock) {
    const jobs = new JobService(
      db.getRepository(Job),
      {} as any,
      { lpush } as any,
      { handleJobCompletion: jest.fn().mockResolvedValue(undefined) } as any,
    )
    const adapter = new RunnerAdapterV2(repository, db.getRepository(Job), jobs)
    Object.assign(adapter, {
      config: { get: (key: string) => key === 'runnerDirectCreate.enabled' },
      credentials,
    })
    await adapter.init({
      id: binding.runnerId,
      state: RunnerState.READY,
      capabilities: ['direct-create-v1'],
      apiUrl: `http://127.0.0.1:${port}`,
      apiKey: 'runner-direct-key',
    } as any)
    return adapter
  }

  async function withRunnerServer(
    handler: http.RequestListener,
    run: (adapter: RunnerAdapterV2, lpush: jest.Mock) => Promise<void>,
  ) {
    const server = http.createServer(handler)
    await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve))
    try {
      const lpush = jest.fn()
      await run(await directAdapter((server.address() as AddressInfo).port, lpush), lpush)
    } finally {
      await new Promise<void>((resolve, reject) => server.close((error) => (error ? reject(error) : resolve())))
    }
  }

  it('returns a direct job to PENDING for the long-poll chain when the Runner answers 503', async () => {
    await withRunnerServer(
      (_request, response) => response.writeHead(503).end(),
      async (adapter, lpush) => {
        // The Runner refuses new work without registering the job, so the create
        // resolves and the long-poll chain takes the job over. The requeue
        // clears the direct-dispatching state along with the PENDING CAS.
        await expect(adapter.createBox(box, 'base')).resolves.toBeUndefined()

        expect(await db.getRepository(Job).findOneByOrFail({ resourceId: box.id })).toEqual(
          expect.objectContaining({ status: JobStatus.PENDING, startedAt: null, directDispatching: false }),
        )
        expect(lpush).toHaveBeenCalledTimes(1)
      },
    )
  })

  it('fails a genuinely rejected direct job at once so the Box slot is released', async () => {
    await withRunnerServer(
      (_request, response) => response.writeHead(500).end(),
      async (adapter, lpush) => {
        const error = await adapter.createBox(box, 'base').catch((e: unknown) => e)
        // The error reaches the tenant-visible box error reason: no internal ids.
        expect((error as Error).message).toBe('Direct CREATE_BOX dispatch rejected by the runner')

        // The Runner answered, so it provably did not accept the job: normal completion
        // handling fails it immediately instead of leaving it to the stale-job sweep.
        expect(await db.getRepository(Job).findOneByOrFail({ resourceId: box.id })).toEqual(
          expect.objectContaining({
            status: JobStatus.FAILED,
            startedAt: expect.any(Date),
            completedAt: expect.any(Date),
            errorMessage: 'Runner returned HTTP 500',
          }),
        )
        expect(await db.getRepository(Job).count()).toBe(1)
        expect(lpush).not.toHaveBeenCalled()
      },
    )
  })

  it('keeps a direct job IN_PROGRESS when the dispatch outcome is unknown', async () => {
    // The Runner takes the request and then drops the connection: it may already be
    // executing, so the job must not be failed underneath it.
    await withRunnerServer(
      (request) => request.socket.destroy(),
      async (adapter, lpush) => {
        await expect(adapter.createBox(box, 'base')).resolves.toBeUndefined()

        // The runner may already be executing: the row stays IN_PROGRESS but
        // leaves the direct-dispatching state, so a restart replays it.
        expect(await db.getRepository(Job).findOneByOrFail({ resourceId: box.id })).toEqual(
          expect.objectContaining({
            status: JobStatus.IN_PROGRESS,
            startedAt: expect.any(Date),
            completedAt: null,
            directDispatching: false,
          }),
        )
        expect(lpush).not.toHaveBeenCalled()
      },
    )
  })

  it('revokes by box_id without scanning unrelated credentials', async () => {
    await credentials.issue(binding)
    const other = Object.assign(new Box('us', 'other'), box, {
      id: new Box('us', 'other').id,
      name: 'other',
      authToken: randomUUID(),
    })
    await db.getRepository(Box).save(other)
    await db.query(
      `INSERT INTO secret_credential(token_hash,runner_id,box_id,organization_id,grants,expires_at)
      SELECT decode(md5(i::text),'hex'),$1,$2,$3,'[]'::jsonb,now()+interval '15 minutes'
      FROM generate_series(1,10000) i`,
      [binding.runnerId, other.id, binding.organizationId],
    )
    await db.query('ANALYZE secret_credential')
    const qr = db.createQueryRunner()
    await qr.startTransaction()
    try {
      const rows = await qr.query(
        'EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON) DELETE FROM secret_credential WHERE box_id=$1',
        [box.id],
      )
      const scan = rows[0]['QUERY PLAN'][0].Plan.Plans[0]
      expect(scan['Actual Rows']).toBe(1)
      expect(scan['Node Type']).not.toBe('Seq Scan')
    } finally {
      await qr.rollbackTransaction()
      await qr.release()
    }
  })
  it('does not notify when a transaction rolls back after job insertion', async () => {
    const lpush = jest.fn()
    const jobs = new JobService(db.getRepository(Job), { find: async () => [] } as any, { lpush } as any, {} as any)
    await expect(
      db.transaction(async (manager) => {
        await jobs.createJob(manager, JobType.CREATE_BOX, binding.runnerId, ResourceType.BOX, box.id)
        throw new Error('rollback after insert')
      }),
    ).rejects.toThrow('rollback after insert')
    expect(await db.getRepository(Job).count()).toBe(0)
    expect(lpush).not.toHaveBeenCalled()
  })
  it('retains a discoverable committed job when Redis notification fails', async () => {
    const jobs = new JobService(
      db.getRepository(Job),
      { find: async () => [] } as any,
      {
        lpush: jest.fn().mockRejectedValue(new Error('Redis unavailable')),
        del: jest.fn(),
      } as any,
      {} as any,
    )
    const adapter = new RunnerAdapterV2(repository, db.getRepository(Job), jobs)
    Object.assign(adapter, { config: { get: () => true }, credentials })
    await adapter.init({ id: binding.runnerId } as any)
    await adapter.createBox({ ...box, secrets: [{ secretId: binding.secretIds[0], name: 'test' }] } as any, 'base')
    const polled = await jobs.pollJobs(binding.runnerId)
    expect(polled).toHaveLength(1)
    expect(polled[0].resourceId).toBe(box.id)
    expect(await db.getRepository(Job).count()).toBe(1)
    expect((await db.query('SELECT id FROM secret_credential')).length).toBe(1)
  })
})
