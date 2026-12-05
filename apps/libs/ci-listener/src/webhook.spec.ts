/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { createHmac, randomBytes, randomUUID } from 'node:crypto'
import { mkdtempSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { DataSource } from 'typeorm'
import { ListenerState } from './state/store'
import { StateDatabase, StateConflict, StateCorrupt } from './state/database'
import { SqliteStateDatabase } from './state/sqlite'
import { PostgresStateDatabase, postgresStateTable } from './state/postgres'
import { ciWakeHint, ListenerInbox, verifyWebhook } from './webhook'

const secret = randomBytes(32)
const payload = () => ({
  action: 'queued',
  installation: { id: 9 },
  repository: { id: 21, owner: { id: 7 } },
  workflow_job: { id: 55, run_id: 33, status: 'queued', labels: ['boxlite'], name: '中文 Unicode' },
})
const signed = (value: unknown = payload(), delivery: string = randomUUID(), event = 'workflow_job') => {
  const raw = Buffer.from(JSON.stringify(value, null, 2))
  return { raw, signature: 'sha256=' + createHmac('sha256', secret).update(raw).digest('hex'), delivery, event }
}
describe('CI shared webhook verification', () => {
  it.each([-1, 1.5, '91'])('rejects a signed invalid runner identity %j', (runner_id) => {
    expect(() =>
      verifyWebhook(
        signed({
          ...payload(),
          workflow_job: { ...payload().workflow_job, runner_id },
        }),
        secret,
      ),
    ).toThrow('Invalid workflow runner identity')
  })
  it.each([undefined, null, 0, 91])('normalizes signed runner identity %j', (runner_id) => {
    expect(
      verifyWebhook(
        signed({
          ...payload(),
          workflow_job: { ...payload().workflow_job, runner_id },
        }),
        secret,
      )?.observation?.runner,
    ).toBe(runner_id || null)
  })
  it('recognizes signed custom resources and rejects conflicting or invalid requests', () => {
    const body = payload()
    body.workflow_job.labels = ['boxlite-2vcpu-4gbmem-10gbdisk']
    expect(verifyWebhook(signed(body), secret)?.hint.job).toEqual({ id: 55, runId: 33 })
    for (const labels of [['boxlite', ...body.workflow_job.labels], ['boxlite-17vcpu-4gbmem-10gbdisk']]) {
      body.workflow_job.labels = labels
      expect(() => verifyWebhook(signed(body), secret)).toThrow('Invalid CI resource labels')
    }
  })
  it.each([[], ['signed body'], '{}', { length: 1 }, null])('rejects a non-Buffer request body %j', (raw) => {
    expect(() => verifyWebhook({ ...signed(), raw: raw as Buffer }, secret)).toThrow('Raw webhook body required')
  })
  it('accepts receipts but omits usage evidence for unassigned, external or malformed job activity', () => {
    const created_at = '2026-11-24T10:30:00Z'
    const completed_at = '2026-11-24T10:31:00Z'
    const parse = (status: string, fields: Record<string, unknown>) =>
      verifyWebhook(
        signed({
          ...payload(),
          action: status,
          workflow_job: {
            ...payload().workflow_job,
            status,
            created_at,
            completed_at,
            runner_name: 'ci-jit-' + 'f'.repeat(32),
            runner_id: 42,
            ...fields,
          },
        }),
        secret,
      )
    for (const fields of [
      { runner_id: null },
      { runner_name: 'other-runner' },
      { runner_name: null },
      { labels: ['ubuntu-latest'] },
      { labels: ['boxlite', 'boxlite-2vcpu-4gbmem-10gbdisk'] },
      { created_at: null },
      { completed_at: 'bad date' },
      { completed_at: '2026-11-24T10:29:00Z' },
    ]) {
      const receipt = parse('completed', fields)
      expect(receipt?.observation?.status).toBe('completed')
      expect(receipt?.jobTiming).toBeUndefined()
    }
    expect(parse('queued', { created_at: 'bad date' })?.jobTiming).toBeUndefined()
    expect(parse('in_progress', {})?.jobTiming).toBeUndefined()
    expect(parse('completed', { labels: ['boxlite-2vcpu-4gbmem-10gbdisk'] })?.jobTiming).toEqual({
      createdAt: created_at,
      occurredAt: completed_at,
    })
  })
  it('verifies original bytes and normalizes a GitHub delivery identifier', () => {
    const notification = verifyWebhook(signed(payload(), 'A1234567-1111-2222-3333-444444444444'), secret)!
    expect(notification).toMatchObject({
      delivery: 'a1234567-1111-2222-3333-444444444444',
      hint: { installationId: 9, accountId: 7, repositoryId: 21, job: { id: 55, runId: 33 } },
    })
  })
  it.each(['different-body', 'wrong-signature', 'oversize', 'invalid-delivery', 'malformed-json'])(
    'rejects %s before generating a hint',
    (kind) => {
      const input = signed()
      if (kind === 'different-body') input.raw = Buffer.from('{}')
      if (kind === 'wrong-signature') input.signature = 'sha256=' + '0'.repeat(64)
      if (kind === 'oversize') input.raw = Buffer.alloc(1_048_577)
      if (kind === 'invalid-delivery') input.delivery = '../../record'
      if (kind === 'malformed-json') {
        input.raw = Buffer.from('{')
        input.signature = 'sha256=' + createHmac('sha256', secret).update(input.raw).digest('hex')
      }
      expect(() => verifyWebhook(input, secret)).toThrow()
    },
  )
  it('does not treat an unsigned event header as permission to reinterpret the signed body', () => {
    expect(verifyWebhook(signed(payload(), randomUUID(), 'installation'), secret)).toBeNull()
    expect(() => verifyWebhook(signed({ ...payload(), action: 'completed' }), secret)).toThrow(
      'Invalid workflow job notification',
    )
    expect(
      verifyWebhook(
        signed({ ...payload(), workflow_job: { ...payload().workflow_job, labels: ['ubuntu-latest'] } }),
        secret,
      ),
    ).toBeNull()
  })
  it('accepts installation inventory changes without turning them into executable jobs', () => {
    expect(
      ciWakeHint('installation_repositories', {
        action: 'added',
        installation: { id: 9, account: { id: 7 } },
        repositories_added: [{ id: 21 }],
        repositories_removed: [],
      }),
    ).toEqual({ installationId: 9, accountId: 7, repositoryId: 0, job: null })
    expect(() =>
      ciWakeHint('installation_repositories', {
        action: 'added',
        installation: { id: 9, account: { id: 7 } },
        repositories_added: [{ id: -1 }],
        repositories_removed: [],
      }),
    ).toThrow()
  })
})
for (const backend of ['sqlite', 'postgres'] as const) {
  const suite = backend === 'postgres' && !process.env.DB_HOST ? describe.skip : describe
  suite(`CI shared webhook inbox ${backend}`, () => {
    let db: StateDatabase,
      sqlite: SqliteStateDatabase | undefined,
      pg: DataSource | undefined,
      state: ListenerState,
      inbox: ListenerInbox,
      directory: string | undefined,
      schema: string
    beforeEach(async () => {
      if (backend === 'sqlite') {
        directory = mkdtempSync(join(tmpdir(), 'ci-inbox-'))
        sqlite = new SqliteStateDatabase(directory)
        db = sqlite
      } else {
        if (!['localhost', '127.0.0.1', '::1'].includes(process.env.DB_HOST!))
          throw new Error(`Disposable local PostgreSQL required: DB_HOST=${process.env.DB_HOST}`)
        schema = 'ci_inbox_' + randomUUID().replaceAll('-', '')
        pg = await new DataSource({
          type: 'postgres',
          host: process.env.DB_HOST,
          port: Number(process.env.DB_PORT || 5432),
          username: process.env.DB_USERNAME,
          password: process.env.DB_PASSWORD,
          database: process.env.DB_DATABASE,
          extra: { options: `-c search_path=${schema},public` },
        }).initialize()
        await pg.query(`CREATE SCHEMA "${schema}"`)
        await pg.query(postgresStateTable)
        db = new PostgresStateDatabase(pg)
      }
      state = new ListenerState(db, 'app:' + randomUUID())
      await state.initialize()
      inbox = new ListenerInbox(state)
    })
    afterEach(async () => {
      await sqlite?.close()
      sqlite = undefined
      if (directory) {
        rmSync(directory, { recursive: true, force: true })
        directory = undefined
      }
      if (pg?.isInitialized) {
        try {
          await pg.query(`DROP SCHEMA "${schema}" CASCADE`)
        } finally {
          await pg.destroy()
          pg = undefined
        }
      }
    })
    const records = async () => state.recover((await state.acquire(randomUUID(), 10000))!)
    if (backend === 'postgres') {
      it('stores a new delivery when the scheduler settles the wake read by ingress', async () => {
        await inbox.receive(verifyWebhook(signed(), secret)!)
        const lease = (await state.acquire(randomUUID(), 30000))!
        const [wake] = await state.read(['wake/9/21'])
        const transaction = db.transaction.bind(db)
        jest.spyOn(db, 'transaction').mockImplementation((namespace, work, mode) =>
          transaction(
            namespace,
            async (tx) => {
              const put = tx.put.bind(tx)
              tx.put = async (record, expected) => {
                if (record.key === wake.key && expected === wake.version) {
                  await state.commit(lease, [{ key: wake.key, expected: wake.version }])
                }
                return put(record, expected)
              }
              return work(tx)
            },
            mode,
          ),
        )
        const replacement = verifyWebhook(
          signed({ ...payload(), workflow_job: { ...payload().workflow_job, id: 56 } }),
          secret,
        )!
        expect(await inbox.receive(replacement)).toBe('stored')
        expect(await inbox.receive(replacement)).toBe('duplicate')
        const rows = await state.read([wake.key, 'notice/9/56', `receipt/${replacement.delivery}`])
        expect(rows.map((row) => row.key).sort()).toEqual(
          [wake.key, 'notice/9/56', `receipt/${replacement.delivery}`].sort(),
        )
        expect(rows.find((row) => row.key === wake.key)!.version).not.toBe(wake.version)
      })
    }
    it.each([
      [new StateConflict(), 4],
      [new StateCorrupt(), 1],
    ] as const)('limits ingress attempts for %s', async (error, attempts) => {
      const ingress = jest.spyOn(state, 'ingress').mockRejectedValue(error)
      await expect(inbox.receive(verifyWebhook(signed(), secret)!)).rejects.toBe(error)
      expect(ingress).toHaveBeenCalledTimes(attempts)
    })
    it('requires labels from a verified observation before publishing job demand', async () => {
      const { observation: _observation, ...notification } = verifyWebhook(signed(), secret)!
      await expect(inbox.receive(notification)).rejects.toMatchObject({ status: 400 })
      expect(await records()).toEqual([])
    })
    it('restores the installation inventory wake when settlement races a refresh', async () => {
      const identity = { installationId: 9, accountId: 19 }
      const lease = (await state.acquire(randomUUID(), 10000))!
      await inbox.inventory(identity)
      const [wake] = await state.read(['wake/9/0'])
      const ingest = state.ingest.bind(state)
      jest.spyOn(state, 'ingest').mockImplementationOnce(async (changes) => {
        await state.commit(lease, [{ key: wake.key, expected: wake.version }])
        return ingest(changes)
      })

      await inbox.inventory(identity)

      const rows = await state.recover(lease)
      expect(rows).toHaveLength(1)
      expect(rows[0]).toMatchObject({ key: wake.key, payload: { ...identity, repositoryId: 0 } })
      expect(rows[0].version).not.toBe(wake.version)
    })
    it('stores installation inventory without job facts, demand or executable notices', async () => {
      const notification = verifyWebhook(
        signed(
          {
            action: 'created',
            installation: { id: 9, account: { id: 7 } },
          },
          randomUUID(),
          'installation',
        ),
        secret,
      )!
      expect(await inbox.receive(notification)).toBe('stored')
      expect(await inbox.receive(notification)).toBe('duplicate')
      expect((await records()).map((row) => row.key).sort()).toEqual(
        [`receipt/${notification.delivery}`, 'wake/9/0'].sort(),
      )
    })
    it('atomically records a verified delivery, wake and job without holding execution ownership', async () => {
      const notification = verifyWebhook(signed(), secret)!
      expect(await inbox.receive(notification)).toBe('stored')
      const rows = await records()
      expect(rows.map((row) => row.key).sort()).toEqual(
        [`receipt/${notification.delivery}`, 'wake/9/21', 'notice/9/55', 'job-fact/9/55'].sort(),
      )
      expect(rows.find((row) => row.key === 'notice/9/55')!.payload).toEqual({
        ...notification.hint,
        labels: ['boxlite'],
      })
      expect(JSON.stringify(rows)).not.toContain(secret.toString('hex'))
    })
    it('persists all distinct jobs from a concurrent same-repository webhook burst', async () => {
      const notifications = Array.from(
        { length: 8 },
        (_, index) =>
          verifyWebhook(
            signed({
              ...payload(),
              workflow_job: { ...payload().workflow_job, id: 100 + index },
            }),
            secret,
          )!,
      )
      const results = await Promise.allSettled(
        notifications.map((notification) => new ListenerInbox(state).receive(notification)),
      )
      expect(results.filter((result) => result.status === 'rejected')).toHaveLength(0)
      const stored = await records()
      expect(stored.filter((row) => row.key.startsWith('notice/'))).toHaveLength(8)
      expect(stored.filter((row) => row.key.startsWith('receipt/'))).toHaveLength(8)
      expect(stored.filter((row) => row.key.startsWith('job-fact/'))).toHaveLength(8)
    })
    it('retains the queued labels when a completion omits them', async () => {
      await inbox.receive(verifyWebhook(signed(), secret)!)
      const completed = verifyWebhook(
        signed({
          ...payload(),
          action: 'completed',
          workflow_job: { ...payload().workflow_job, status: 'completed', labels: [], runner_id: 91 },
        }),
        secret,
      )!
      await inbox.receive(completed)
      expect((await state.read(['job-fact/9/55']))[0].payload).toMatchObject({
        status: 'completed',
        labels: ['boxlite'],
        runner: 91,
      })
      expect(await state.read(['notice/9/55'])).toHaveLength(0)
    })
    it.each([{ labels: [''] }, { labels: ['x'.repeat(129)] }, { labels: Array(101).fill('boxlite') }, { runner: -1 }])(
      'rejects invalid observation metadata without recording a delivery: %j',
      async (invalid) => {
        const event = verifyWebhook(signed(), secret)!
        await expect(
          inbox.receive({
            ...event,
            observation: { ...event.observation!, ...invalid },
          }),
        ).rejects.toBeInstanceOf(StateCorrupt)
        expect(await state.read(['receipt/' + event.delivery, 'job-fact/9/55', 'notice/9/55'])).toEqual([])
      },
    )
    it('preserves a corrupt job fact for investigation instead of advancing the notice', async () => {
      const event = verifyWebhook(signed(), secret)!
      const prior = await state.ingress('9/21', (tx) =>
        tx.write([{ key: 'job-fact/9/55', expected: null, payload: { hint: null } }]),
      )
      await expect(inbox.receive(event)).rejects.toBeInstanceOf(StateCorrupt)
      expect(await state.read(['job-fact/9/55'])).toEqual(prior)
      expect(await state.read(['notice/9/55', 'receipt/' + event.delivery])).toEqual([])
    })
    it('counts duplicate and out-of-order job transitions once', async () => {
      const send = (status: 'queued' | 'in_progress' | 'completed') =>
        inbox.receive(
          verifyWebhook(
            signed({
              ...payload(),
              action: status,
              workflow_job: { ...payload().workflow_job, status, runner_id: status === 'queued' ? null : 91 },
            }),
            secret,
          )!,
        )
      await send('queued')
      await send('queued')
      expect(await state.read(['notice/9/55'])).toHaveLength(1)
      await send('in_progress')
      expect(await state.read(['notice/9/55'])).toHaveLength(0)
      await send('queued')
      expect(await state.read(['notice/9/55'])).toHaveLength(0)
      await send('completed')
      await send('in_progress')
      expect((await state.read(['job-fact/9/55']))[0].payload).toMatchObject({ status: 'completed' })
    })
    it('deduplicates concurrent receiver instances and rejects a reused delivery with another body', async () => {
      const input = signed(),
        notification = verifyWebhook(input, secret)!
      const results = await Promise.all([inbox.receive(notification), new ListenerInbox(state).receive(notification)])
      expect(results.sort()).toEqual(['duplicate', 'stored'])
      await expect(
        inbox.receive(
          verifyWebhook(
            signed({ ...payload(), workflow_job: { ...payload().workflow_job, id: 56 } }, input.delivery),
            secret,
          )!,
        ),
      ).rejects.toMatchObject({ status: 409 })
      expect((await records()).filter((row) => row.key.startsWith('notice/'))).toHaveLength(1)
    })
    it('leaves all records unchanged when a new delivery conflicts with the original job run', async () => {
      await inbox.receive(verifyWebhook(signed(), secret)!)
      const before = await state.read(['notice/9/55', 'wake/9/21'])
      const conflict = verifyWebhook(
        signed({ ...payload(), workflow_job: { ...payload().workflow_job, run_id: 34 } }),
        secret,
      )!
      await expect(inbox.receive(conflict)).rejects.toMatchObject({ status: 409 })
      expect(await state.read(['notice/9/55', 'wake/9/21'])).toEqual(before)
      expect(await state.read([`receipt/${conflict.delivery}`])).toEqual([])
    })
    it.each(['repositoryId', 'accountId', 'id', 'runId'] as const)(
      'rejects changed %s in a durable job fact after its executable notice is settled',
      async (field) => {
        const completed = verifyWebhook(
          signed({
            ...payload(),
            action: 'completed',
            workflow_job: { ...payload().workflow_job, status: 'completed' },
          }),
          secret,
        )!
        await inbox.receive(completed)
        const lease = (await state.acquire(randomUUID(), 10000))!
        const [fact] = await state.read(['job-fact/9/55'])
        const changed = {
          ...completed.hint,
          job: { ...completed.hint.job! },
        }
        if (field === 'repositoryId' || field === 'accountId') changed[field]++
        else changed.job[field]++
        await state.commit(lease, [
          {
            key: fact.key,
            expected: fact.version,
            payload: { status: 'completed', labels: ['boxlite'], runner: null, hint: changed },
          },
        ])
        const before = await state.recover(lease)
        const notification = verifyWebhook(signed(), secret)!
        await expect(inbox.receive(notification)).rejects.toMatchObject({ status: 409 })
        expect(await state.recover(lease)).toEqual(before)
        expect(await state.read([`receipt/${notification.delivery}`])).toEqual([])
      },
    )
    it('rolls back a malformed observation before storing its receipt or wake', async () => {
      const notification = verifyWebhook(signed(), secret)!
      notification.observation!.runner = -1
      await expect(inbox.receive(notification)).rejects.toBeInstanceOf(StateCorrupt)
      expect(await records()).toEqual([])
    })
    it('keeps a newer notice and wake when an older captured version tries to settle', async () => {
      await inbox.receive(verifyWebhook(signed(), secret)!)
      const captured = await state.read(['notice/9/55', 'wake/9/21'])
      await inbox.receive(verifyWebhook(signed(), secret)!)
      const lease = (await state.acquire(randomUUID(), 10000))!
      await expect(
        state.commit(
          lease,
          captured.map((row) => ({ key: row.key, expected: row.version })),
        ),
      ).rejects.toBeInstanceOf(StateConflict)
      expect((await state.read(['notice/9/55', 'wake/9/21'])).map((row) => row.version)).not.toEqual(
        captured.map((row) => row.version),
      )
    })
    it('rejects an unsupported internal event before recording it', async () => {
      const notification = verifyWebhook(signed(), secret)!
      await expect(inbox.receive({ ...notification, event: 'unknown' })).rejects.toMatchObject({ status: 400 })
      expect(await records()).toEqual([])
    })
    it('captures mutable caller input before awaiting storage', async () => {
      const notification = verifyWebhook(signed(), secret)!
      const pending = inbox.receive(notification)
      notification.hint.job!.runId = 999
      await pending
      expect((await state.read(['notice/9/55']))[0].payload).toMatchObject({ job: { id: 55, runId: 33 } })
    })
  })
}
