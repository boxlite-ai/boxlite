/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { randomUUID } from 'node:crypto'
import { DataSource, EntityManager, QueryFailedError } from 'typeorm'
import {
  ExecutionLease,
  LeaseLost,
  Listener,
  ListenerHost,
  ListenerState,
  PostgresStateDatabase,
  StateCorrupt,
  postgresStateTable,
} from '@boxlite-ai/ci-listener'
import { CiNativeState } from './ci-native-state'

const integration = process.env.DB_HOST ? describe : describe.skip
integration('CI native state snapshot conflicts', () => {
  const schema = 'ci_snapshot_' + randomUUID().replaceAll('-', '')
  let db: DataSource, store: CiNativeState, lease: ExecutionLease
  let snapshots: number

  beforeAll(async () => {
    if (!['localhost', '127.0.0.1', '::1'].includes(process.env.DB_HOST!))
      throw Error('Disposable local PostgreSQL required')
    db = await new DataSource({
      type: 'postgres',
      host: process.env.DB_HOST,
      port: Number(process.env.DB_PORT || 5432),
      username: process.env.DB_USERNAME,
      password: process.env.DB_PASSWORD,
      database: process.env.DB_DATABASE,
      extra: { options: `-c search_path=${schema},public` },
    }).initialize()
    await db.query(`CREATE SCHEMA "${schema}"`)
    await db.query(postgresStateTable)
  })
  afterAll(async () => {
    if (db?.isInitialized)
      try {
        await db.query(`DROP SCHEMA "${schema}" CASCADE`)
      } finally {
        await db.destroy()
      }
  })
  beforeEach(async () => {
    await db.query('TRUNCATE ci_listener_state')
    store = new CiNativeState(db, {
      get: (key: string) => (key === 'ci.githubClientId' ? 'test-app' : undefined),
    } as any)
    await store.initialize()
    lease = (await store.state.acquire('listener', 30000))!
    await store.state.ingest([{ key: 'notice/job', expected: null, payload: { job: 42 } }])
    snapshots = 0
  })
  afterEach(() => jest.restoreAllMocks())

  // Fix the snapshot before the production query takes its owner lock.
  function afterSnapshot(interleave: (attempt: number, tx: EntityManager) => Promise<void>) {
    const transaction = db.transaction.bind(db)
    jest.spyOn(db, 'transaction').mockImplementation((async (isolation: any, work: any) => {
      if (isolation !== 'REPEATABLE READ') return transaction(isolation, work)
      const attempt = ++snapshots
      return transaction(isolation, async (tx: EntityManager) => {
        await tx.query('SELECT 1')
        await interleave(attempt, tx)
        return work(tx)
      })
    }) as any)
  }

  it.each([
    ['snapshot', 8],
    ['commit', 10],
    ['borrowed', 8],
  ] as const)('bounds lease round trips for a %s transaction', async (kind, expected) => {
    const queries = jest.spyOn(db.logger, 'logQuery')
    const key = 'notice/job'
    const rows =
      kind === 'borrowed'
        ? await db.transaction('READ COMMITTED', (tx) => store.inside(tx).read([key], lease))
        : kind === 'commit'
          ? await store.state.commit(lease, [{ key: 'notice/new', expected: null, payload: { job: 43 } }])
          : await store.state.read([key], lease)
    expect(rows.map((row) => row.payload)).toEqual([{ job: kind === 'commit' ? 43 : 42 }])
    // Includes BEGIN, isolation, COMMIT and (outside a borrowed transaction) two SET LOCALs.
    const sql = queries.mock.calls.map(([statement]) => statement)
    expect(sql.filter((statement) => statement.includes('FOR SHARE'))).toHaveLength(2)
    expect(sql).toHaveLength(expected)
  })

  it.each(['@anchor', '@owner', '@lease'])('rejects guarded reads and writes without %s', async (key) => {
    await db.query('DELETE FROM ci_listener_state WHERE namespace=$1 AND record_key=$2', [store.namespace, key])
    await expect(store.state.read(['notice/job'], lease)).rejects.toBeInstanceOf(StateCorrupt)
    await expect(
      store.state.commit(lease, [{ key: 'notice/new', expected: null, payload: { job: 43 } }]),
    ).rejects.toBeInstanceOf(StateCorrupt)
  })

  it.each(['read', 'recover', 'scan'] as const)(
    'completes %s during renewal without restarting its snapshot',
    async (operation) => {
      const expected = await store.state.read(['notice/job'], lease)
      afterSnapshot(async (attempt) => {
        if (attempt === 1) await store.state.renew(lease, 30000)
      })
      const result =
        operation === 'read'
          ? store.state.read(['notice/job'], lease)
          : operation === 'recover'
            ? store.state.recover(lease, 100, ['notice/'])
            : store.state.scan(lease, { prefix: 'notice/' })
      await expect(result).resolves.toEqual(expected)
      expect(snapshots).toBe(1)
    },
  )

  it('rejects the previous scheduler after takeover', async () => {
    await db.query(
      "UPDATE ci_listener_state SET payload=jsonb_set(payload,'{until}','0'),lease_until=to_timestamp(0) WHERE namespace=$1 AND record_key='@lease'",
      [store.namespace],
    )
    expect(await store.state.acquire('successor', 30000)).toBeDefined()
    await expect(store.state.read(['notice/job'], lease)).rejects.toBeInstanceOf(LeaseLost)
    await expect(store.state.renew(lease, 30000)).rejects.toBeInstanceOf(LeaseLost)
  })

  it('allows renewal before a borrowed snapshot locks the owner', async () => {
    const expected = await store.state.read(['notice/job'], lease)
    afterSnapshot(() => store.state.renew(lease, 30000))
    await expect(
      db.transaction('REPEATABLE READ', (tx) => store.inside(tx).read(['notice/job'], lease)),
    ).resolves.toEqual(expected)
    expect(snapshots).toBe(1)
  })

  it.each(['deployment', 'replica', 'unrelated', 'fenced'])(
    'classifies %s conflicts during backend recovery',
    async (kind) => {
      const successor = new ListenerState(new PostgresStateDatabase(db), store.namespace, 2)
      const report = jest.fn()
      const abort = new AbortController()
      const signal = AbortSignal.any([abort.signal, AbortSignal.timeout(4000)])
      const expire = () =>
        db.query(
          "UPDATE ci_listener_state SET payload=jsonb_set(payload,'{until}','0'),lease_until=to_timestamp(0) WHERE namespace=$1 AND record_key='@lease'",
          [store.namespace],
        )
      await expire()
      await store.state.ingest([
        { key: 'notice/job', expected: (await store.state.read(['notice/job']))[0].version },
        {
          key: 'notice/1/42',
          expected: null,
          payload: {
            installationId: 1,
            accountId: 7,
            repositoryId: 21,
            job: { id: 42, runId: 33 },
            labels: ['boxlite'],
          },
        },
      ])
      let reading = false
      afterSnapshot(async (_attempt, tx) => {
        if (!reading) return
        reading = false
        if (kind === 'replica') {
          await expire()
          await store.state.acquire('replica', 30000)
        } else {
          await successor.activate()
          if (kind === 'unrelated') await tx.query('DO $$ BEGIN RAISE serialization_failure; END $$')
        }
      })
      let conflict: unknown
      const backend: ListenerHost['backend'] = jest.fn(async (_scope, owner) => {
        if (kind === 'fenced') await successor.activate()
        else reading = true
        try {
          await store.state.read(['notice/1/42'], owner)
        } catch (error) {
          conflict = error
          throw error
        }
        throw new Error('The obsolete snapshot must fail')
      })
      report.mockImplementation((_error, operation) => {
        if (kind === 'replica' && operation === 'listener-session') abort.abort()
      })
      const close = jest.fn(async () => {})
      const listener = new Listener({
        state: store.state,
        host: {
          backend,
          report,
          close,
          scan: jest.fn(),
          accept: jest.fn(),
          discover: async () => ({
            scopes: [
              {
                binding: 'binding',
                generation: 1,
                organization: 'tenant',
                actor: 'actor',
                installation: { id: 1, account: { id: 7, login: 'owner', type: 'User' } },
                runners: {
                  kind: 'repository',
                  allowPrivate: true,
                  allowPublic: false,
                  repository: { id: 21, owner: { id: 7, login: 'owner' }, name: 'repo', private: true },
                },
              },
            ],
            completed: [],
            pending: false,
            ready: true,
          }),
        },
        worker: { image: 'runner-test', cpus: 2, memoryMiB: 2048, labels: ['boxlite'] },
        capacity: { resolve: jest.fn() },
        timing: { tickMs: 1 },
      })
      await listener.run(signal)
      if (kind === 'fenced') expect(conflict).toBeInstanceOf(LeaseLost)
      else expect(conflict).toMatchObject({ driverError: { code: '40001' } })
      expect(backend).toHaveBeenCalledTimes(1)
      if (kind === 'replica') {
        expect(report).toHaveBeenCalledWith(conflict, 'listener-session')
        expect(close).not.toHaveBeenCalled()
      } else {
        expect(signal.aborted).toBe(false)
        expect(close).toHaveBeenCalled()
        if (kind === 'unrelated') {
          expect(report).toHaveBeenCalledWith(conflict, 'scope-backend')
          expect(report).toHaveBeenCalledTimes(1)
        } else expect(report).not.toHaveBeenCalled()
      }
    },
  )

  it('does not retry a snapshot invalidated by actual takeover', async () => {
    afterSnapshot(async () => {
      await db.query(
        "UPDATE ci_listener_state SET payload=jsonb_set(payload,'{until}','0') WHERE namespace=$1 AND record_key='@lease'",
        [store.namespace],
      )
      expect(await store.state.acquire('successor', 30000)).toBeDefined()
    })
    await expect(store.state.read(['notice/job'], lease)).rejects.toMatchObject({ driverError: { code: '40001' } })
    expect(snapshots).toBe(1)
  })

  it('does not retry other PostgreSQL errors', async () => {
    afterSnapshot(async (_attempt, tx) => {
      await tx.query('SELECT 1/0')
    })
    await expect(store.state.read(['notice/job'], lease)).rejects.toMatchObject({ driverError: { code: '22012' } })
    expect(snapshots).toBe(1)
  })

  it.each(['read', 'renew'])('does not replay a failed %s transaction', async (operation) => {
    const failure = new QueryFailedError(
      'SELECT',
      [],
      Object.assign(new Error('serialization failure'), { code: '40001' }),
    )
    const transaction = jest.spyOn(db, 'transaction').mockRejectedValue(failure)
    const pending = operation === 'read' ? store.state.read(['notice/job'], lease) : store.state.renew(lease, 30000)
    await expect(pending).rejects.toBe(failure)
    expect(transaction).toHaveBeenCalledTimes(1)
  })
})
