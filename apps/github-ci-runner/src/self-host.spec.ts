/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { testCapacity } from '@boxlite-ai/ci-listener/testing'
import { EnvironmentCapacity } from './capacity'
import { createHmac, generateKeyPairSync, randomUUID } from 'node:crypto'
import { chmodSync, mkdtempSync, rmSync, symlinkSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import {
  WorkerPool,
  ConfirmedWorkerCreationRejected,
  Listener,
  ListenerState,
  ExecutionLease,
  ExecutionScope,
  ExecutionJournal,
  CiGitHubApp,
  StateDatabase,
  scopeKey,
  verifyWebhook,
} from '@boxlite-ai/ci-listener'
import { SqliteStateDatabase } from '@boxlite-ai/ci-listener/sqlite'
import { BoxLiteWorkers } from './boxlite-workers'
import { loadConfig, privateFile } from './config'
import { createHttp } from './http'
import { SelfHost } from './self-host'

describe('Standalone App binding and HTTP ingress', () => {
  const originalFetch = global.fetch,
    keys = generateKeyPairSync('rsa', { modulusLength: 2048 }),
    secret = Buffer.alloc(32, 7)
  let directory: string,
    db: SqliteStateDatabase,
    state: ListenerState,
    lease: ExecutionLease,
    host: SelfHost,
    listener: Listener,
    http: ReturnType<typeof createHttp> | undefined,
    base: string,
    repositories: object[],
    namespace: string,
    keyFile: string
  const signed = (repository = 21, installation = 1, account = 7) => {
    const raw = Buffer.from(
      JSON.stringify(
        {
          action: 'queued',
          installation: { id: installation },
          repository: { id: repository, owner: { id: account } },
          workflow_job: { id: 55, run_id: 33, status: 'queued', labels: ['boxlite'] },
        },
        null,
        2,
      ),
    )
    return {
      raw,
      delivery: randomUUID(),
      event: 'workflow_job',
      signature: 'sha256=' + createHmac('sha256', secret).update(raw).digest('hex'),
    }
  }
  // Poll the production directory protocol; no external work is awaited by a scheduler tick.
  async function discover(
    done: (view: { scopes: ExecutionScope[]; ready: boolean }) => boolean = (view) => view.ready,
  ): Promise<{ scopes: ExecutionScope[]; ready: boolean; pending: boolean }> {
    const signal = AbortSignal.timeout(5000)
    let refresh = true
    while (!signal.aborted) {
      const rows = await state.recover(lease, 1000, ['wake/'])
      const request = {
        refresh,
        wakes: rows.map((row) => ({
          key: row.key,
          version: row.version,
          ...(row.payload as { installationId: number; accountId: number; repositoryId: number }),
        })),
      }
      const view = await host.discover(lease, signal, request)
      refresh = false
      if (done(view)) return view
      await new Promise((resolve) => setTimeout(resolve, 1))
    }
    throw Error('Directory did not reach its observed completion condition')
  }
  beforeEach(async () => {
    directory = mkdtempSync(join(tmpdir(), 'ci-self-host-'))
    keyFile = join(directory, 'private.pem')
    writeFileSync(keyFile, keys.privateKey.export({ type: 'pkcs8', format: 'pem' }), { mode: 0o600 })
    db = new SqliteStateDatabase(join(directory, 'state'))
    namespace = 'ci-listener'
    state = new ListenerState(db, namespace)
    repositories = [21, 22].map((id) => ({ id, name: 'repo' + id, owner: { id: 7, login: 'owner' }, private: true }))
    const installation = {
      id: 1,
      account: { id: 7, login: 'owner', type: 'User' },
      suspended_at: null,
      permissions: { metadata: 'read', actions: 'read', administration: 'write' },
    }
    global.fetch = jest.fn(async (input, options) => {
      const url = new URL(String(input)),
        path = url.pathname
      if (url.hostname === '127.0.0.1') return originalFetch(input, options)
      const json = (value: unknown, status = 200) => new Response(JSON.stringify(value), { status })
      if (url.origin === 'https://box.test' && path === '/v1/me')
        return json({ sub: 'owner-a', principal_type: 'service_account', path_prefix: 'tenant-a' })
      if (path === '/app/installations') return json([installation])
      if (path === '/app/installations/1') return json(installation)
      if (path === '/app/installations/1/access_tokens') {
        const body = JSON.parse(String(options?.body))
        return json(
          {
            token: 'private-fixture-installation-token',
            expires_at: new Date(Date.now() + 3600000).toISOString(),
            permissions: { ...body.permissions, metadata: 'read' },
            ...(body.repository_ids ? { repositories: body.repository_ids.map((id: number) => ({ id })) } : {}),
          },
          201,
        )
      }
      if (path === '/installation/repositories') return json({ total_count: repositories.length, repositories })
      const repository = repositories.find((item) => 'id' in item && path === '/repositories/' + item.id)
      if (repository) return json(repository)
      if (path === '/installation/token') return new Response(null, { status: 204 })
      throw new Error('Unexpected self-host fixture request')
    }) as typeof fetch
    const config = loadConfig({
      BOXLITE_REST_URL: 'https://box.test',
      BOXLITE_API_KEY: 'private-fixture-box-key',
      CI_GITHUB_APP_CLIENT_ID: 'test-client',
      CI_GITHUB_APP_PRIVATE_KEY_FILE: keyFile,
      CI_STATE_DIR: join(directory, 'state'),
    })
    const boxes = await BoxLiteWorkers.connect(state, config.endpoint, config.apiKey(), [
      { key: 'backend/github', payload: { kind: 'app', issuer: 'test-client' } },
    ])
    host = new SelfHost(config, state, db, namespace, boxes)
    lease = (await state.acquire('test-owner', 300000))!
    expect((await discover()).scopes).toHaveLength(2)
    listener = new Listener({ state, host, worker: config.worker, capacity: new EnvironmentCapacity(config.max) })
    http = undefined
  })
  afterEach(async () => {
    await http?.close()
    await host.close()
    global.fetch = originalFetch
    await db.close()
    rmSync(directory, { recursive: true, force: true })
  })
  it.each(['admission', 'repository-read'])('recovers standalone pre-dispatch rejection: %s', async (failure) => {
    const scope = (await discover()).scopes[0],
      journal = new ExecutionJournal(state),
      key = scopeKey(scope),
      notice = { repository: 21, run: 33, job: 55 },
      capacity = testCapacity({ account: 1, tenant: 1 })
    const reserved = (await journal.reserve(lease, key, null, capacity, { labels: ['boxlite'], scaleSet: 9 }))!
    const effect = randomUUID()
    await journal.advance(lease, reserved.record.key, reserved.record.version, {
      box: { phase: 'requested', id: null },
      effect: { id: effect, kind: 'box-create' },
    })
    const backend = await host.backend(scope, lease),
      previous = global.fetch
    let creates = 0
    global.fetch = jest.fn(async (input, options) => {
      const url = new URL(String(input))
      if (url.origin === 'https://box.test' && url.pathname.endsWith('/boxes') && options?.method === 'POST') creates++
      if (url.pathname === (failure === 'admission' ? '/app/installations/1' : '/repositories/21'))
        throw new Error('Upstream read unavailable')
      return previous(input, options)
    }) as typeof fetch
    try {
      await expect(
        backend.workers.create({
          name: reserved.value.name,
          image: 'runner',
          cpus: 2,
          memoryMiB: 2048,
          entrypoint: ['bash'],
        }),
      ).rejects.toBeInstanceOf(ConfirmedWorkerCreationRejected)
      expect(creates).toBe(0)
      const pool = new WorkerPool(journal, key, async () => backend, {
        image: 'runner',
        cpus: 2,
        memoryMiB: 2048,
        labels: ['boxlite'],
      })
      await pool.balanceScaleSets(lease, [], capacity, new AbortController().signal)
      expect(await journal.allocation(lease, reserved.record.key)).toBeUndefined()
      expect(await journal.hasCapacity(lease, key, capacity)).toBe(true)
      expect(await journal.reserve(lease, key, null, capacity, { labels: ['boxlite'], scaleSet: 9 })).toBeDefined()
    } finally {
      await backend.close()
    }
  })
  it.each(['valid', 'suspended', 'owner', 'actions', 'administration'])(
    'rechecks App admission before dispatch: %s',
    async (scenario) => {
      const scope = (await discover()).scopes[0]
      const backend = await host.backend(scope, lease)
      const fetch = global.fetch
      global.fetch = jest.fn(async (input, options) => {
        if (new URL(String(input)).pathname === '/app/installations/1')
          return new Response(
            JSON.stringify({
              id: 1,
              account: { id: scenario === 'owner' ? 8 : 7, login: 'owner', type: 'User' },
              suspended_at: scenario === 'suspended' ? '2026-01-01' : null,
              permissions: {
                actions: scenario === 'actions' ? 'none' : 'read',
                administration: scenario === 'administration' ? 'read' : 'write',
              },
            }),
          )
        return fetch(input, options)
      }) as typeof global.fetch
      try {
        if (scenario === 'valid') await expect(backend.admit()).resolves.toBeUndefined()
        else await expect(backend.admit()).rejects.toThrow('admission revoked')
      } finally {
        await backend.close()
      }
    },
  )
  it.each(['valid', 'root', 'account', 'app', 'provenance'])(
    'rechecks original App scan authority before publishing recovered jobs: %s',
    async (scenario) => {
      const claim = (await state.scans().claim('app-scanner'))!
      expect(claim.scope.runners.kind).toBe('repository')
      const repository = claim.scope.runners.kind === 'repository' ? claim.scope.runners.repository : undefined
      const previous = global.fetch
      global.fetch = jest.fn(async (input, options) => {
        const url = new URL(String(input))
        if (url.pathname === '/app/installations/1/access_tokens') {
          const request = JSON.parse(String(options?.body))
          expect(request).toEqual({ permissions: { actions: 'read' }, repository_ids: [repository!.id] })
          return new Response(
            JSON.stringify({
              token: 'private-scan-token',
              expires_at: new Date(Date.now() + 3600000).toISOString(),
              permissions: request.permissions,
              repositories: [repository],
            }),
            { status: 201 },
          )
        }
        if (url.pathname === '/repositories/' + repository!.id) return new Response(JSON.stringify(repository))
        if (url.pathname.endsWith('/actions/runs'))
          return new Response(
            JSON.stringify({
              total_count: url.searchParams.get('status') === 'queued' ? 1 : 0,
              workflow_runs:
                url.searchParams.get('status') === 'queued' ? [{ id: 99, repository: { id: repository!.id } }] : [],
            }),
          )
        if (url.pathname.endsWith('/actions/runs/99/jobs'))
          return new Response(
            JSON.stringify({
              total_count: 1,
              jobs: [
                {
                  id: 55,
                  run_id: 99,
                  status: 'queued',
                  labels: ['boxlite'],
                  runner_id: null,
                  conclusion: null,
                  completed_at: null,
                },
              ],
            }),
          )
        return previous(input, options)
      }) as typeof fetch
      const scanner = await host.scan(claim, AbortSignal.timeout(3000))
      try {
        const jobs = await scanner.queued(AbortSignal.timeout(3000))
        expect(jobs).toHaveLength(1)
        if (scenario !== 'valid') {
          const key =
            scenario === 'root'
              ? 'backend/github'
              : scenario === 'provenance'
                ? 'app-scope/' + scopeKey(claim.scope).slice(6)
                : 'binding/self/current'
          const [record] = await state.read([key])
          const payload = structuredClone(record.payload) as any
          if (scenario === 'root') payload.applications = []
          if (scenario === 'account') payload.accounts[String(claim.scope.installation.id)] = 999
          if (scenario === 'app') payload.applications[String(claim.scope.installation.id)] = 'foreign-client'
          if (scenario === 'provenance') payload.application = 'foreign-client'
          await state.commit(lease, [{ key, expected: record.version, payload }])
          await expect(scanner.publish(jobs, AbortSignal.timeout(3000))).rejects.toThrow(
            'Original scan binding changed',
          )
          expect(await state.read(['notice/1/55'])).toEqual([])
        } else {
          await scanner.publish(jobs, AbortSignal.timeout(3000))
          expect((await state.read(['notice/1/55']))[0].payload).toMatchObject({ repositoryId: repository!.id })
        }
      } finally {
        await scanner.close()
      }
      expect(await state.scan(lease, { prefix: 'credential/' })).toEqual([])
    },
  )
  it('denies an old user scan when the configured App now permits organizations only', async () => {
    const claim = (await state.scans().claim('old-scan'))!
    host.applications.set(
      'test-client',
      new CiGitHubApp({ clientId: 'test-client', accountType: 'Organization', privateKey: () => keys.privateKey }),
    )
    jest.mocked(global.fetch).mockClear()
    await expect(host.scan(claim, AbortSignal.timeout(3000))).rejects.toThrow('account type denied')
    expect(global.fetch).not.toHaveBeenCalled()
  })
  const patScenarios = [
    'valid',
    'owner',
    'repository',
    'public',
    'changed',
    'cancelled notice',
    'replacement notice',
    'unconfirmed notice',
  ]
  it.each(patScenarios)(
    'discovers and fences an independent PAT repository and its job notices: %s',
    async (scenario) => {
      const patDb = new SqliteStateDatabase(join(directory, 'pat-state'))
      const patState = new ListenerState(patDb, 'pat')
      let changed = false
      let scannedEmpty = false
      let emptyPasses = 0
      let confirmJob: (() => Promise<void>) | undefined
      let jobChecks = 0
      const previousFetch = global.fetch
      global.fetch = jest.fn(async (input, options) => {
        const url = new URL(String(input))
        if (url.origin === 'https://box.test') return previousFetch(input, options)
        expect(new Headers(options?.headers).get('authorization')).toBe('Bearer private-pat')
        if (url.pathname.endsWith('/actions/jobs/55')) {
          jobChecks++
          await confirmJob?.()
          if (scenario === 'replacement notice' && jobChecks > 1)
            return Response.json({
              id: 55,
              run_id: 99,
              status: 'queued',
              conclusion: null,
              completed_at: null,
              labels: ['boxlite'],
              runner_id: null,
            })
          if (scenario === 'unconfirmed notice') return new Response(null, { status: 404 })
          return Response.json({
            id: 55,
            run_id: 99,
            status: 'completed',
            conclusion: 'cancelled',
            completed_at: '2026-01-01T00:00:00Z',
            labels: ['boxlite'],
            runner_id: null,
          })
        }
        if (scannedEmpty && url.pathname.endsWith('/actions/runs')) {
          if (url.searchParams.get('status') === 'queued') emptyPasses++
          return Response.json({ total_count: 0, workflow_runs: [] })
        }
        if (url.pathname.endsWith('/actions/runs'))
          return new Response(
            JSON.stringify({
              total_count: url.searchParams.get('status') === 'queued' ? 1 : 0,
              workflow_runs: url.searchParams.get('status') === 'queued' ? [{ id: 99, repository: { id: 21 } }] : [],
            }),
          )
        if (url.pathname.endsWith('/actions/runs/99/jobs'))
          return new Response(
            JSON.stringify({
              total_count: 1,
              jobs: [
                {
                  id: 55,
                  run_id: 99,
                  status: 'queued',
                  labels: ['boxlite'],
                  runner_id: null,
                  conclusion: null,
                  completed_at: null,
                },
              ],
            }),
          )
        return new Response(
          JSON.stringify({
            id: changed ? 22 : 21,
            name: scenario === 'repository' ? 'other' : 'repo',
            owner: { id: 7, login: scenario === 'owner' ? 'other' : 'owner', type: 'User' },
            private: scenario !== 'public',
          }),
        )
      }) as typeof fetch
      const config = loadConfig({
        BOXLITE_REST_URL: 'https://box.test',
        BOXLITE_API_KEY: 'private-box-key',
        GITHUB_TOKEN: 'private-pat',
        GITHUB_CONFIG_URL: 'https://github.com/owner/repo',
      })
      const boxes = await BoxLiteWorkers.connect(patState, config.endpoint, config.apiKey(), [
        { key: 'backend/github', payload: { kind: 'pat', owner: 'owner', repository: 'repo' } },
      ])
      const patHost = new SelfHost(config, patState, patDb, 'pat', boxes)
      try {
        const lease = (await patState.acquire('pat-owner', 300000))!
        const discovery = patHost.discover(lease, AbortSignal.timeout(5000), { refresh: true, wakes: [] })
        if (['owner', 'repository', 'public'].includes(scenario))
          await expect(discovery).rejects.toThrow('authority changed')
        else {
          const view = await discovery
          expect(view.scopes).toHaveLength(1)
          expect(view.scopes[0].installation.id).toBe(0)
          await new ExecutionJournal(patState).define(lease, view.scopes[0])
          const backend = await patHost.backend(view.scopes[0], lease)
          try {
            await expect(backend.admit()).resolves.toBeUndefined()
            changed = scenario === 'changed'
            if (changed) await expect(backend.admit()).rejects.toThrow('repository changed')
          } finally {
            await backend.close()
          }
          if (scenario === 'valid' || scenario.endsWith('notice')) {
            const claim = (await patState.scans().claim('pat-follower'))!
            const scanner = await patHost.scan(claim, AbortSignal.timeout(3000))
            try {
              const jobs = await scanner.queued(AbortSignal.timeout(3000))
              expect(jobs).toHaveLength(1)
              await scanner.publish(jobs, AbortSignal.timeout(3000))
              expect((await patState.read(['notice/0/55']))[0].payload).toMatchObject({ repositoryId: 21 })
              if (scenario.endsWith('notice')) {
                await scanner.close()
                await patState.scans().finish(claim, { success: true, intervalMs: 1 })
                scannedEmpty = true
                const [original] = await patState.read(['notice/0/55'])
                if (scenario === 'replacement notice')
                  confirmJob = async () => {
                    await patState.commit(lease, [
                      { key: original.key, expected: original.version, payload: original.payload },
                    ])
                    confirmJob = undefined
                  }
                const controller = new AbortController()
                const follower = new Listener({
                  state: patState,
                  host: patHost,
                  worker: config.worker,
                  capacity: { resolve: async () => testCapacity({ account: 0, tenant: 0 }) },
                  timing: { tickMs: 5, compensationMs: 50 },
                })
                const task = follower.run(controller.signal)
                try {
                  const deadline = Date.now() + 3000
                  while (emptyPasses < 2 && Date.now() < deadline) await new Promise((done) => setTimeout(done, 5))
                  const rows = await patState.read([original.key])
                  if (scenario === 'cancelled notice') expect(rows).toHaveLength(0)
                  else if (scenario === 'replacement notice') {
                    expect(rows).toHaveLength(1)
                    expect(rows[0].version).not.toBe(original.version)
                  } else expect(rows[0]?.version).toBe(original.version)
                  expect(jobChecks).toBeGreaterThan(0)
                } finally {
                  controller.abort()
                  await task
                }
                return
              }
              const [root] = await patState.read(['backend/github'])
              await patState.commit(lease, [
                {
                  key: root.key,
                  expected: root.version,
                  payload: { kind: 'pat', owner: 'changed', repository: 'repo' },
                },
              ])
              await expect(scanner.publish(jobs, AbortSignal.timeout(3000))).rejects.toThrow('scan repository changed')
            } finally {
              await scanner.close()
            }
          }
        }
      } finally {
        await patHost.close()
        await patDb.close()
      }
    },
  )
  it.each([null, ['test-client', 'test-client'], ['removed-client']])(
    'rejects changed persisted App registries before discovery: %p',
    async (applications) => {
      const [root] = await state.read(['backend/github'])
      await state.commit(lease, [
        { key: root.key, expected: root.version, payload: { ...(root.payload as object), applications } },
      ])
      jest.mocked(global.fetch).mockClear()
      await expect(host.discover(lease, AbortSignal.timeout(1000), { refresh: true, wakes: [] })).rejects.toThrow(
        'identities changed',
      )
      expect(global.fetch).not.toHaveBeenCalled()
      expect((await state.read(['backend/github']))[0].payload).toMatchObject({ applications })
    },
  )
  it('retains failed catalog credential retirement until a later shutdown retry succeeds', async () => {
    const previous = global.fetch
    let fail = true
    global.fetch = jest.fn(async (input, options) =>
      new URL(String(input)).pathname === '/installation/token' && fail
        ? new Response('{}', { status: 503 })
        : previous(input, options),
    ) as typeof fetch
    const report = jest.spyOn(host, 'report').mockImplementation(() => {})
    try {
      await discover(() => report.mock.calls.length > 0)
      await expect(host.close()).rejects.toThrow('retirement is incomplete')
      fail = false
      await expect(host.close()).resolves.toBeUndefined()
      expect(await state.scan(lease, { prefix: 'credential/' })).toEqual([])
    } finally {
      fail = false
      report.mockRestore()
    }
  })
  it('reports only error categories and withdraws readiness after a cycle failure', () => {
    const output = jest.spyOn(console, 'error').mockImplementation(() => {})
    try {
      host.discoveryReady = true
      host.report(Error('private detail'), 'listener-cycle')
      expect(host.discoveryReady).toBe(false)
      host.report('private detail', 'installation-index')
      expect(output.mock.calls.map(([message]) => JSON.parse(message).error)).toEqual(['Error', 'Unknown'])
      expect(output.mock.calls.some(([message]) => message.includes('private detail'))).toBe(false)
    } finally {
      output.mockRestore()
    }
  })
  const serve = async (routes: Parameters<typeof createHttp>[2] = secret) => {
    http = createHttp(listener, host, routes)
    await new Promise<void>((resolve) => http!.server.listen(0, '127.0.0.1', resolve))
    const address = http.server.address()
    if (!address || typeof address === 'string') throw new Error('Missing server address')
    base = 'http://127.0.0.1:' + address.port
  }
  function managedOrganization(beforeGroupRead?: () => Promise<void>) {
    const previous = global.fetch,
      writes: string[] = [],
      installation = {
        id: 1,
        account: { id: 7, login: 'owner', type: 'Organization' },
        suspended_at: null as string | null,
        permissions: { metadata: 'read', actions: 'read', organization_self_hosted_runners: 'write' },
      },
      group = {
        id: 5,
        name: 'boxlite-ci-runner',
        default: false,
        inherited: false,
        visibility: 'selected',
        restricted_to_workflows: false,
        allows_public_repositories: true,
      }
    repositories[1] = { ...repositories[1], private: false }
    let selected = [21, 22]
    global.fetch = jest.fn(async (input, options) => {
      const path = new URL(String(input)).pathname,
        method = options?.method || 'GET',
        body = options?.body ? JSON.parse(String(options.body)) : undefined,
        json = (value: unknown) => new Response(JSON.stringify(value))
      if (path === '/app/installations') return json([installation])
      if (path === '/app/installations/1') return json(installation)
      if (path === '/orgs/owner/actions/runner-groups') {
        const hook = beforeGroupRead
        beforeGroupRead = undefined
        await hook?.()
        return json({ total_count: 1, runner_groups: [group] })
      }
      if (path.startsWith('/orgs/') && ['PATCH', 'PUT'].includes(method)) {
        expect((await state.read(['group-sync/1']))[0]?.payload).toMatchObject({
          application: 'test-client',
          effect: { method, path, body },
        })
        writes.push(method)
        if (method === 'PATCH') {
          Object.assign(group, body)
          return json(group)
        }
        selected = body.selected_repository_ids
        return new Response(null, { status: 204 })
      }
      if (path === '/orgs/owner/actions/runner-groups/5') return json(group)
      if (path.endsWith('/5/repositories'))
        return json({
          total_count: selected.length,
          repositories: repositories.filter((repository) => selected.includes((repository as { id: number }).id)),
        })
      return previous(input, options)
    }) as typeof fetch
    return { writes, group, installation }
  }
  it('synchronizes a managed organization group with durable SQLite intents', async () => {
    const { writes, group } = managedOrganization(),
      reports = jest.spyOn(host, 'report').mockImplementation(() => {})
    try {
      const view = await discover((value) => value.ready || reports.mock.calls.length > 0)
      expect(view.scopes).toHaveLength(1)
      expect(reports).not.toHaveBeenCalled()
      expect(view.scopes[0].runners).toMatchObject({ repositories: [21], allowPrivate: true, allowPublic: false })
      expect(writes).toEqual(['PATCH', 'PUT'])
      expect(group.allows_public_repositories).toBe(false)
    } finally {
      reports.mockRestore()
    }
  })
  it.each(['root', 'root-race', 'mapping', 'suspended'])(
    'refuses managed group writes after standalone %s revocation',
    async (kind) => {
      const current = managedOrganization(async () => {
          if (kind === 'root-race') {
            const read = state.read.bind(state)
            let roots = 0
            const hook = jest.spyOn(state, 'read').mockImplementation(async (keys) => {
              const rows = await read(keys)
              if (keys.length === 1 && keys[0] === 'backend/github' && ++roots === 2) {
                hook.mockRestore()
                await state.commit(lease, [{ key: rows[0].key, expected: rows[0].version, payload: {} }])
              }
              return rows
            })
            return
          }
          if (kind === 'suspended') {
            current.installation.suspended_at = new Date().toISOString()
            return
          }
          const key = kind === 'root' ? 'backend/github' : 'binding/self/current',
            [record] = await state.read([key])
          await state.commit(lease, [{ key, expected: record.version, payload: {} }])
        }),
        reports = jest.spyOn(host, 'report').mockImplementation(() => {})
      try {
        const view = await discover((value) => value.ready || reports.mock.calls.length > 0).catch((error) => {
          if (kind !== 'root' && kind !== 'root-race') throw error
          expect(error.message).toBe('Original GitHub App identity unavailable')
          return { scopes: [] }
        })
        expect(view.scopes).toEqual([])
        expect(current.writes).toEqual([])
        expect(await state.read(['group-sync/1'])).toEqual([])
      } finally {
        reports.mockRestore()
      }
    },
  )
  it.each([0, 137])('writes a real pool exit %s as JSON with original CI identity', async (exit_code) => {
    const scope = (await discover()).scopes[0],
      journal = new ExecutionJournal(state)
    const key = await journal.define(lease, scope)
    let row = (await journal.reserve(lease, key, null, testCapacity({ account: 1, tenant: 1 }), {
      labels: ['boxlite'],
      scaleSet: 9,
    }))!
    row = await journal.advance(lease, row.record.key, row.record.version, {
      box: { phase: 'requested', id: null },
      effect: { id: randomUUID(), kind: 'box-create' },
    })
    await journal.advance(lease, row.record.key, row.record.version, {
      box: { phase: 'known', id: 'original-log-box' },
    })
    const unexpected = async (): Promise<never> => {
      throw new Error('unexpected effect')
    }
    const backend = {
      admit: unexpected,
      job: unexpected,
      runners: unexpected,
      workers: {
        create: unexpected,
        get: async () => ({ box_id: 'original-log-box', status: 'stopped', exit_code }),
        stop: unexpected,
        remove: async () => {},
        deliverJit: unexpected,
      },
    }
    const logging = jest.spyOn(console, 'error').mockImplementation(() => {})
    try {
      const pool = new WorkerPool(
        journal,
        key,
        async () => backend,
        { image: 'runner', cpus: 1, memoryMiB: 512, labels: ['boxlite'] },
        (event) => (host as any).observe(event),
      )
      await pool.balanceScaleSets(lease, [], testCapacity({ account: 1, tenant: 1 }), new AbortController().signal)
      const events = logging.mock.calls.map(([line]) => JSON.parse(String(line)))
      expect(events).toContainEqual(
        expect.objectContaining({
          event: 'ci-worker-exited',
          level: exit_code === 0 ? 'info' : 'warn',
          exitCode: exit_code,
          boxId: 'original-log-box',
          trigger: null,
          scaleSet: 9,
        }),
      )
      expect(JSON.stringify(events)).not.toMatch(/private-fixture|private-box|c2VjcmV0/)
    } finally {
      logging.mockRestore()
    }
  })
  const post = (input: ReturnType<typeof signed>, route = '/v1/ci/github/webhook') =>
    fetch(base + route, {
      method: 'POST',
      body: new Uint8Array(input.raw),
      headers: {
        'x-github-event': input.event,
        'x-github-delivery': input.delivery,
        'x-hub-signature-256': input.signature,
      },
    })
  const receipts = () => state.recover(lease, 1000, ['receipt/', 'notice/'])
  it('discovers Personal and Organization Apps in one host and denies cross-App webhook delivery', async () => {
    await host.close()
    const secret2 = Buffer.alloc(32, 8),
      file = join(directory, 'apps.json')
    writeFileSync(join(directory, 'hook1'), secret, { mode: 0o600 })
    writeFileSync(join(directory, 'hook2'), secret2, { mode: 0o600 })
    writeFileSync(
      file,
      JSON.stringify([
        {
          client_id: 'test-client',
          private_key_file: keyFile,
          webhook_secret_file: join(directory, 'hook1'),
          account_type: 'User',
        },
        {
          client_id: 'org-client',
          private_key_file: keyFile,
          webhook_secret_file: join(directory, 'hook2'),
          account_type: 'Organization',
        },
      ]),
      { mode: 0o600 },
    )
    const config = loadConfig({
      BOXLITE_REST_URL: 'https://box.test',
      BOXLITE_API_KEY: 'private-fixture-box-key',
      CI_GITHUB_APPS_FILE: file,
      CI_STATE_DIR: join(directory, 'state'),
    })
    const previous = global.fetch
    const installation = {
      id: 2,
      account: { id: 8, login: 'team', type: 'Organization' },
      suspended_at: null,
      permissions: { metadata: 'read', actions: 'read', organization_self_hosted_runners: 'write' },
    }
    const repo = { id: 31, name: 'org-repo', owner: { id: 8, login: 'team' }, private: true }
    const orgGroup = {
      id: 9,
      name: 'boxlite-ci-runner',
      default: false,
      visibility: 'selected',
      inherited: false,
      restricted_to_workflows: false,
      allows_public_repositories: false,
    }
    global.fetch = jest.fn(async (input, options) => {
      const url = new URL(String(input)),
        path = url.pathname,
        auth = (options?.headers as Record<string, string> | undefined)?.Authorization || ''
      const json = (body: unknown, status = 200) => new Response(JSON.stringify(body), { status })
      if (path === '/app/installations') {
        const issuer = JSON.parse(Buffer.from(auth.split('.')[1], 'base64url').toString()).iss
        if (issuer === 'org-client') return json([installation])
      }
      if (path === '/app/installations/2') {
        expect(JSON.parse(Buffer.from(auth.split('.')[1], 'base64url').toString()).iss).toBe('org-client')
        return json(installation)
      }
      if (path === '/app/installations/2/access_tokens')
        return json(
          {
            token: 'private-org-token',
            expires_at: new Date(Date.now() + 3600000).toISOString(),
            permissions: JSON.parse(String(options?.body)).permissions,
          },
          201,
        )
      if (path === '/installation/repositories' && auth === 'Bearer private-org-token')
        return json({ total_count: 1, repositories: [repo] })
      if (path === '/orgs/team/actions/runner-groups')
        return json({
          total_count: 1,
          runner_groups: [orgGroup],
        })
      if (path === '/orgs/team/actions/runner-groups/9') return json(orgGroup)
      if (path === '/orgs/team/actions/runner-groups/9/repositories')
        return json({ total_count: 1, repositories: [repo] })
      return previous(input, options)
    }) as typeof fetch
    const boxes = await BoxLiteWorkers.connect(state, config.endpoint, config.apiKey())
    host = new SelfHost(config, state, db, namespace, boxes)
    listener = new Listener({ state, host, worker: config.worker, capacity: new EnvironmentCapacity(config.max) })
    const view = await discover((view) => view.ready && view.scopes.length === 3)
    const orgScope = view.scopes.find((scope) => scope.installation.id === 2)!
    expect(orgScope.runners.kind).toBe('organization')
    await serve(
      new Map([
        ['/v1/ci/github/webhook', { application: 'test-client', secret }],
        ['/v1/ci/github/webhook/org-client', { application: 'org-client', secret: secret2 }],
      ]),
    )
    const event = signed(31, 2, 8)
    expect((await post(event, '/v1/ci/github/webhook/org-client')).status).toBe(401)
    expect((await post(event)).status).toBe(503)
    expect(await state.scan(lease, { prefix: 'notice/' })).toHaveLength(0)
    event.signature = 'sha256=' + createHmac('sha256', secret2).update(event.raw).digest('hex')
    expect((await post(event, '/v1/ci/github/webhook/org-client')).status).toBe(202)
    const notices = await state.scan(lease, { prefix: 'notice/' })
    expect(notices).toHaveLength(1)
    expect(notices[0].payload).toMatchObject({ installationId: 2, repositoryId: 31 })
  })
  async function enableReplay() {
    await host.close()
    writeFileSync(join(directory, 'webhook-secret'), secret, { mode: 0o600 })
    const config = loadConfig({
      BOXLITE_REST_URL: 'https://box.test',
      BOXLITE_API_KEY: 'private-fixture-box-key',
      CI_GITHUB_APP_CLIENT_ID: 'test-client',
      CI_GITHUB_APP_PRIVATE_KEY_FILE: keyFile,
      CI_GITHUB_WEBHOOK_SECRET_FILE: join(directory, 'webhook-secret'),
      CI_STATE_DIR: join(directory, 'state'),
    })
    const boxes = await BoxLiteWorkers.connect(state, config.endpoint, config.apiKey(), [
      { key: 'backend/github', payload: { kind: 'app', issuer: 'test-client' } },
    ])
    host = new SelfHost(config, state, db, namespace, boxes)
    jest.spyOn(host, 'report').mockImplementation(() => {})
    const previous = global.fetch,
      at = new Date().toISOString()
    const rows = [1, 2].map((id) => ({
      id: String(id),
      guid: `00000000-0000-4000-8000-00000000000${id}`,
      delivered_at: at,
      status_code: 503,
      event: 'workflow_job',
      action: 'queued',
      installation_id: id,
      repository_id: id + 20,
    }))
    const posts: string[] = []
    let suspendedAfter = Infinity,
      lookups = 0
    global.fetch = jest.fn(async (input, options) => {
      const address = new URL(String(input))
      if (address.pathname === '/app/hook/deliveries') return new Response(JSON.stringify(rows))
      if (address.pathname === '/app/installations/1' || address.pathname === '/app/installations/2') {
        const id = Number(address.pathname.split('/').at(-1))
        lookups++
        return new Response(
          JSON.stringify({
            id,
            account: { id: id + 6, login: id === 1 ? 'owner' : 'other', type: 'User' },
            permissions: { metadata: 'read', actions: 'read', administration: 'write' },
            suspended_at: lookups > suspendedAfter ? at : null,
          }),
        )
      }
      if (address.pathname.endsWith('/attempts')) {
        posts.push(address.pathname)
        return new Response(null, { status: 202 })
      }
      return previous(input, options)
    }) as typeof fetch
    return {
      posts,
      lookups: () => lookups,
      suspendAfter: (count: number) => {
        suspendedAfter = count
      },
    }
  }
  async function replayUntil(check: () => boolean | Promise<boolean>) {
    const signal = AbortSignal.timeout(3000)
    while (!signal.aborted) {
      host.recovery!.step(lease, signal)
      if (await check()) return
      await new Promise((resolve) => setTimeout(resolve, 1))
    }
    throw Error('Self-deployed replay did not reach boundary observation')
  }
  it('replays two App installations through the shared controller and real installation authority checks', async () => {
    const observed = await enableReplay()
    await replayUntil(() => observed.posts.length === 2)
    expect(observed.posts).toEqual(['/app/hook/deliveries/1/attempts', '/app/hook/deliveries/2/attempts'])
    expect(observed.lookups()).toBe(4)
    expect(await state.recover(lease, 100, ['notice/'])).toEqual([])
  })
  it('does not replay when an installation becomes suspended before mutation', async () => {
    const observed = await enableReplay()
    observed.suspendAfter(1)
    await replayUntil(async () => {
      const [row] = await state.read(['replay/item/00000000-0000-4000-8000-000000000001'])
      return !!row && Number((row.payload as any).nextAt) > Date.now()
    })
    expect(observed.posts).toEqual([])
    expect(observed.lookups()).toBe(2)
  })
  it.each([404, 503])('does not replay without installation authority after HTTP %s', async (status) => {
    const observed = await enableReplay()
    const previous = global.fetch
    let attempted = false
    global.fetch = jest.fn(async (input, options) => {
      if (new URL(String(input)).pathname === '/app/installations/1') {
        attempted = true
        return new Response('{}', { status })
      }
      return previous(input, options)
    }) as typeof fetch
    await replayUntil(async () => {
      if (status === 503) {
        const [progress] = await state.read(['replay/progress'])
        return attempted && !!progress && Number((progress.payload as any).notBefore) > Date.now()
      }
      const [row] = await state.read(['replay/item/00000000-0000-4000-8000-000000000001'])
      return attempted && !!row && Number((row.payload as any).nextAt) > Date.now()
    })
    expect(observed.posts).not.toContain('/app/hook/deliveries/1/attempts')
  })
  it.each(['root', 'lease'])('denies self-deployed replay at the %s boundary', async (kind) => {
    const observed = await enableReplay()
    if (kind === 'root') {
      const [row] = await state.read(['backend/github'])
      await state.commit(lease, [
        { key: row.key, expected: row.version, payload: { kind: 'app', issuer: 'another-app' } },
      ])
    } else
      await db.transaction(namespace, async (tx) => {
        const row = (await tx.get('@lease', true))!
        await tx.put({ ...row, version: randomUUID(), payload: { ...(row.payload as object), until: 0 } }, row.version)
      })
    await replayUntil(() => jest.mocked(host.report).mock.calls.length > 0)
    expect(observed.posts).toEqual([])
    expect(
      jest
        .mocked(global.fetch)
        .mock.calls.some(([address]) => new URL(String(address)).pathname === '/app/hook/deliveries'),
    ).toBe(false)
  })
  it('does not install replay when the webhook receiver is not configured', () => {
    expect(host.recovery).toBeUndefined()
    expect(
      jest
        .mocked(global.fetch)
        .mock.calls.some(([address]) => new URL(String(address)).pathname === '/app/hook/deliveries'),
    ).toBe(false)
  })
  it('publishes two personal repositories from the App catalog and stores a valid HTTP job once', async () => {
    await serve()
    const input = signed()
    expect((await post(input)).status).toBe(202)
    expect((await post(input)).status).toBe(202)
    const rows = await receipts()
    expect(rows.filter((row) => row.key.startsWith('receipt/'))).toHaveLength(1)
    expect(rows.filter((row) => row.key.startsWith('notice/'))).toHaveLength(1)
    expect(rows.find((row) => row.key === 'notice/1/55')?.payload).toMatchObject({ repositoryId: 21, accountId: 7 })
    expect(JSON.stringify(rows)).not.toContain('private-fixture')
  })
  it('stores a repository hint without granting execution outside the verified scope', async () => {
    await expect(listener.receive(verifyWebhook(signed(99), secret)!)).resolves.toBe('stored')
    const view = await discover()
    expect(
      view.scopes.flatMap((scope) =>
        scope.runners.kind === 'repository' ? [scope.runners.repository.id] : scope.runners.repositories,
      ),
    ).not.toContain(99)
    const backend = await host.backend(view.scopes[0], lease)
    try {
      expect(await backend.scaleSetAuthority(new AbortController().signal)).toEqual(
        new Set([view.scopes[0].runners.kind === 'repository' ? view.scopes[0].runners.repository.name : 'unexpected']),
      )
    } finally {
      await backend.close()
    }
    expect(await state.recover(lease, 1000, ['worker/'])).toEqual([])
  })
  it('persists a new repository job hint before an installation repository event or catalog refresh', async () => {
    await serve()
    const input = signed(99)
    expect((await post(input)).status).toBe(202)
    const rows = await receipts()
    expect(rows.filter((row) => row.key.startsWith('receipt/'))).toHaveLength(1)
    expect(rows.find((row) => row.key === 'notice/1/55')?.payload).toMatchObject({
      repositoryId: 99,
      accountId: 7,
    })
    expect((await state.recover(lease, 1000, ['worker/'])).length).toBe(0)
  })
  it('checks binding again in the write transaction after an authorized read', async () => {
    // The installation/account index, rather than a cached repository list, authorizes hints.
    const database: StateDatabase = db,
      transaction = database.transaction.bind(database)
    let revoke = true
    jest.spyOn(database, 'transaction').mockImplementation(async (namespace, work, mode) => {
      const result = await transaction(namespace, work, mode)
      if (mode === 'snapshot' && revoke) {
        revoke = false
        const upstream = global.fetch
        global.fetch = jest.fn(async (input, options) =>
          new URL(String(input)).pathname === '/app/installations' ? new Response('[]') : upstream(input, options),
        ) as typeof fetch
        await discover()
      }
      return result
    })
    await expect(listener.receive(verifyWebhook(signed(), secret)!)).rejects.toThrow('pending')
    expect(await receipts()).toEqual([])
  })
  it('requests inventory without accepting a job for an unknown installation', async () => {
    await serve()
    expect((await post(signed(31, 2, 8))).status).toBe(503)
    expect(await receipts()).toEqual([])
    expect((await state.read(['wake/2/0']))[0]?.payload).toEqual({
      installationId: 2,
      accountId: 8,
      repositoryId: 0,
    })
  })
  it('rejects a signed hint with the wrong account without enqueueing inventory', async () => {
    await serve()
    expect((await post(signed(21, 1, 8))).status).toBe(503)
    expect(await receipts()).toEqual([])
    expect(await state.read(['wake/1/0'])).toEqual([])
  })
  it.each(['signature', 'bytes', 'event'])('rejects or ignores an unauthenticated interpretation: %s', async (kind) => {
    await serve()
    const input = signed()
    if (kind === 'signature') input.signature = 'sha256=' + '0'.repeat(64)
    if (kind === 'bytes') input.raw = Buffer.from('{}')
    if (kind === 'event') input.event = 'installation'
    const response = await post(input)
    expect(response.status).toBe(kind === 'event' ? 202 : 401)
    expect(await receipts()).toEqual([])
  })
  it('limits a real HTTP body before storing a receipt', async () => {
    await serve()
    const input = signed()
    input.raw = Buffer.alloc(1048577)
    const response = await post(input)
    expect(response.status).toBe(413)
    await response.body?.cancel()
    expect(await receipts()).toEqual([])
  })
  it('exposes health without disclosing credentials or claiming a CI result', async () => {
    await serve()
    const result = await (await fetch(base + '/healthz')).json()
    expect(result).toEqual({ process: 'running', discovery: 'ready' })
    expect((await fetch(base + '/not-a-webhook')).status).toBe(404)
  })
  it('does not use a malformed current account index', async () => {
    const [current] = await state.read(['binding/self/current'])
    await state.commit(lease, [{ key: current.key, expected: current.version, payload: { accounts: [] } }])
    await expect(listener.receive(verifyWebhook(signed(), secret)!)).rejects.toThrow('pending')
    expect(await receipts()).toEqual([])
  })
  it('reads private files but rejects group/world-readable files and symlinks', () => {
    expect(privateFile(keyFile).length).toBeGreaterThan(100)
    chmodSync(keyFile, 0o644)
    expect(() => privateFile(keyFile)).toThrow('private permissions')
    chmodSync(keyFile, 0o600)
    const link = join(directory, 'link.pem')
    symlinkSync(keyFile, link)
    expect(() => privateFile(link)).toThrow('private permissions')
  })
})

describe('Standalone ENV configuration', () => {
  const base = {
    BOXLITE_REST_URL: 'https://box.test',
    BOXLITE_API_KEY: 'private-api-key',
    CI_GITHUB_APP_CLIENT_ID: 'test-client',
    CI_GITHUB_APP_PRIVATE_KEY_FILE: '/private/key.pem',
  }
  it.each(['0.0.0.0:80', '[::1]:80', 'localhost:8080'])('accepts an explicit HTTP listen port: %s', (address) => {
    expect(loadConfig({ ...base, CI_LISTEN_ADDR: address }).listen.port).toBe(Number(address.split(':').at(-1)))
  })
  it.each(['localhost', 'localhost:', 'localhost:0', '[::1]', 'localhost:80/path'])(
    'rejects a missing or invalid listen port: %s',
    (address) => {
      expect(() => loadConfig({ ...base, CI_LISTEN_ADDR: address })).toThrow()
    },
  )
  it('needs only App and BoxLite credentials, with conservative resource defaults', () => {
    const config = loadConfig(base)
    expect(config.max).toBe(1)
    expect(config.worker).toMatchObject({ cpus: 2, memoryMiB: 2048 })
    expect(config.worker.image).toBe('ghcr.io/boxlite-ai/boxlite-jitbox:latest')
    expect(loadConfig({ ...base, CI_WORKER_IMAGE: 'registry.example/worker:v2' }).worker.image).toBe(
      'registry.example/worker:v2',
    )
    expect(config.listen).toEqual({ host: '0.0.0.0', port: 8080 })
    expect(config.allowPublic).toBe(false)
    expect(JSON.stringify(config)).not.toContain('private-api-key')
  })
  it('supports the independent single-repository token path', () => {
    const config = loadConfig({
      BOXLITE_REST_URL: base.BOXLITE_REST_URL,
      BOXLITE_API_KEY: base.BOXLITE_API_KEY,
      GITHUB_TOKEN: 'private-personal-token',
      GITHUB_CONFIG_URL: 'https://github.com/owner/repo',
    })
    expect(config.github.kind).toBe('pat')
    expect(JSON.stringify(config)).not.toContain('private-personal-token')
  })
  it('does not choose ambiguously between PAT and App identities', () => {
    expect(() => loadConfig({ ...base, GITHUB_TOKEN: 'private-token' })).toThrow('Choose App credentials')
  })
  it.each(['0', 'NaN', 'Infinity', '0.124', '1.0001', '129'])('rejects invalid memory: %s', (memory) => {
    expect(() => loadConfig({ ...base, CI_WORKER_MEMORY_GB: memory })).toThrow('whole MiB')
  })
  it('converts GB exactly using 1024 MiB per GB', () => {
    expect(loadConfig({ ...base, CI_WORKER_MEMORY_GB: '0.5' }).worker.memoryMiB).toBe(512)
  })
  it.each([
    'https://example.com/owner/repo',
    'https://github.com/owner/repo?token=bad',
    'https://github.com/owner/repo/actions',
  ])('rejects an invalid token repository endpoint', (url) => {
    expect(() =>
      loadConfig({
        BOXLITE_REST_URL: base.BOXLITE_REST_URL,
        BOXLITE_API_KEY: base.BOXLITE_API_KEY,
        GITHUB_TOKEN: 'private-token',
        GITHUB_CONFIG_URL: url,
      }),
    ).toThrow()
  })
})
