/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { DataSource } from 'typeorm'
import { PostgresStateDatabase, postgresStateTable } from './state/postgres'
import { CredentialSource } from './credentials'
import { GitHubAppSource, GitHubInstallation } from './github-app'
import { GitHubRequestError } from './github'
import { createHmac, generateKeyPairSync, randomUUID } from 'node:crypto'
import { mkdtempSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { setImmediate as nextTurn, setTimeout as delay } from 'node:timers/promises'
import { GitHubExecutionBackend } from './execution/backend'
import { WorkerPool } from './execution/pool'
import { WorkQueue } from './execution/work-queue'
import { ExecutionJournal } from './execution/journal'
import { scopeKey, decodeScope, ExecutionScope } from './execution/model'
import { Listener, ListenerHost } from './listener'
import { ScaleSetController, ScaleSetWork } from './scale-set-controller'
import { ActionsScaleSets } from './scale-set-client'
import { SqliteStateDatabase } from './state/sqlite'
import { LeaseLost, StateCorrupt } from './state/database'
import { ExecutionLease, ListenerState, StateCheck } from './state/store'
import { ListenerInbox, verifyWebhook } from './webhook'
import { ConfirmedWorkerAbsent, ConfirmedWorkerCreationRejected, WorkerExecutor, WorkerState } from './worker'

type FixtureScaleSet = { id: number; name: string; labels: unknown[]; runnerGroupId: number }

/** Public wire shapes. No external runner or installation is needed by this fixture. */
class ActionsFixture {
  readonly repository = { id: 21, name: 'repo', owner: { id: 7, login: 'owner' }, private: true }
  constructor(private readonly prefix = '') {}
  get queue() {
    return 'https://' + this.prefix + 'broker.actions.githubusercontent.com/messages'
  }
  get service() {
    return 'https://' + this.prefix + 'pipelines.actions.githubusercontent.com/tenant'
  }
  readonly sessions: string[] = []
  readonly runners = new Map<string, { id: number; name: string; runnerScaleSetId: number }>()
  readonly acknowledged: number[] = []
  readonly requests: string[] = []
  readonly acquired: number[][] = []
  discoverCustom = false
  backgroundLabel?: string
  defaultSet?: FixtureScaleSet
  labels = ['boxlite']
  rejectAcquisition = new Set<number>()
  loseRetirementReply = false
  loseBeforeAcquire = false
  interruptAcquisition?: () => void
  acquiredCount: number | undefined = 0
  initialAcquired?: number
  readonly throttledSets = new Map<number, number>()
  rejectNextPoll = false
  target = 0
  readonly registrations: FixtureScaleSet[] = []
  readonly pollCapacities: number[] = []
  private readonly sets = new Map<number, FixtureScaleSet>()
  register(set: FixtureScaleSet) {
    this.registrations.push(set)
    this.sets.set(set.id, set)
    return set
  }
  get definition() {
    return this.sets.get(9)
  }
  installation?: GitHubInstallation
  private messages: (object | null)[] = []
  idle() {
    this.messages.push(null)
    this.waiter?.()
  }
  private waiter?: () => void
  async completeIdlePoll(until: (condition: () => boolean) => Promise<void>) {
    const waiting = () => this.waiter !== undefined
    await until(waiting)
    this.idle()
    await until(waiting)
  }
  publish(id: number, assigned: number | undefined, offers: number[] = [], extra: object[] = []) {
    const events = [
      ...extra,
      ...offers.map((runnerRequestId) => ({
        messageType: 'JobAvailable',
        runnerRequestId,
        ownerName: 'owner',
        repositoryName: 'repo',
        requestLabels: this.labels,
      })),
    ]
    this.publishRaw(id, assigned, JSON.stringify(events))
  }
  publishRaw(id: number, assigned: number | undefined, body: string) {
    if (assigned !== undefined) this.target = assigned
    this.messages.push({
      messageId: id,
      messageType: 'RunnerScaleSetJobMessages',
      statistics: assigned === undefined ? undefined : { totalAssignedJobs: assigned },
      body,
    })
    this.waiter?.()
  }
  async fetch(url: string | URL | Request, options: RequestInit = {}) {
    const addr = new URL(String(url)),
      path = addr.pathname,
      method = options.method ?? 'GET'
    this.requests.push(method + ' ' + path)
    if (path === '/app/installations/1' && this.installation)
      return Response.json({ ...this.installation, suspended_at: null })
    if (path === '/app/installations/1/access_tokens') {
      const body = JSON.parse(String(options.body))
      return Response.json(
        {
          token: 'local-token',
          expires_at: new Date(Date.now() + 3600000).toISOString(),
          permissions: { ...body.permissions, metadata: 'read' },
          ...(body.repository_ids ? { repositories: body.repository_ids.map((id: number) => ({ id })) } : {}),
        },
        { status: 201 },
      )
    }
    if (path === '/installation/token') return new Response(null, { status: 204 })
    if (path === '/orgs/owner') return Response.json(this.repository.owner)
    if (path === '/orgs/owner/actions/runner-groups/5')
      return Response.json({
        id: 5,
        visibility: 'selected',
        inherited: false,
        restricted_to_workflows: false,
        allows_public_repositories: false,
      })
    if (path === '/orgs/owner/actions/runner-groups/5/repositories')
      return Response.json({ total_count: 1, repositories: [this.repository] })
    if (method === 'GET' && /\/actions\/runners\/\d+$/.test(path)) {
      const runner = [...this.runners.values()].find((runner) => path.endsWith('/' + runner.id))
      return runner
        ? Response.json({ ...runner, status: 'online', busy: !this.loseRetirementReply })
        : new Response(null, { status: 404 })
    }
    if (method === 'DELETE' && this.loseRetirementReply && /\/actions\/runners\/\d+$/.test(path)) {
      const original = [...this.runners.values()].find((runner) => path.endsWith('/' + runner.id))
      if (!original) throw Error('Missing original runner')
      this.runners.delete(original.name)
      throw Error('Lost DELETE reply after retirement')
    }
    if (path === '/repositories/21') return Response.json(this.repository)
    if (path.endsWith('/registration-token')) return Response.json({ token: 'registration' })
    if (path === '/actions/runner-registration')
      return Response.json({
        url: this.service,
        token:
          'a.' +
          Buffer.from(JSON.stringify({ exp: Math.floor(Date.now() / 1000) + 3600 })).toString('base64url') +
          '.c',
      })
    const data = options.body ? JSON.parse(String(options.body)) : undefined
    if (path.endsWith('/runnerscalesets')) {
      if (method === 'POST') {
        if (
          data.labels.some(
            (label: { name: string }) =>
              label.name === this.backgroundLabel || (this.discoverCustom && label.name === 'boxlite'),
          )
        )
          return Response.json((this.defaultSet = { ...data, id: 8 }))
        return Response.json(this.register({ ...data, id: 9 + this.registrations.length }))
      }
      const sets = [...this.sets.values(), this.defaultSet].filter(
        (value) => value && value.name === addr.searchParams.get('name'),
      )
      return Response.json({ count: sets.length, value: sets })
    }
    const setRoute = path.match(/\/runnerscalesets\/(\d+)(\/.*)?$/)
    const setId = Number(setRoute?.[1])
    const suffix = setRoute?.[2]
    if (method === 'GET' && !suffix && this.throttledSets.has(setId)) {
      this.throttledSets.set(setId, this.throttledSets.get(setId)! + 1)
      return new Response(null, { status: 429, headers: { 'retry-after': '60' } })
    }
    if (path.endsWith('/runnerscalesets/8'))
      return this.defaultSet
        ? Response.json({ ...this.defaultSet, statistics: { totalAssignedJobs: 0 } })
        : new Response(null, { status: 404 })
    if (path.endsWith('/8/sessions') && method === 'POST')
      return Response.json({
        sessionId: randomUUID(),
        messageQueueUrl: this.queue + '/default',
        messageQueueAccessToken: 'idle',
        statistics: { totalAssignedJobs: 0 },
      })
    if (path.includes('/8/sessions/') && method === 'DELETE') return new Response(null, { status: 204 })
    if (path === '/messages/default') {
      const signal = options.signal!
      await new Promise<never>((_, reject) => {
        signal.throwIfAborted()
        signal.addEventListener('abort', () => reject(signal.reason), { once: true })
      })
    }
    const set = this.sets.get(setId)
    if (setRoute && !set && !suffix) return new Response(null, { status: 404 })
    if (set && !suffix && method === 'DELETE') {
      this.sets.delete(setId)
      return new Response(null, { status: 204 })
    }
    if (set && !suffix && method === 'GET')
      return Response.json({
        ...set,
        statistics: {
          totalAssignedJobs: this.target,
          totalAcquiredJobs: this.acquiredCount,
          totalAvailableJobs: 0,
          totalRunningJobs: 0,
          totalRegisteredRunners: this.runners.size,
          totalBusyRunners: 0,
          totalIdleRunners: 0,
        },
      })
    if (set && suffix === '/sessions' && method === 'POST') {
      const sessionId = randomUUID()
      this.sessions.push(sessionId)
      return Response.json({
        sessionId,
        messageQueueUrl: this.queue,
        messageQueueAccessToken: 'session',
        statistics: { totalAssignedJobs: this.target, totalAcquiredJobs: this.initialAcquired },
      })
    }
    if (method === 'DELETE' && suffix?.startsWith('/sessions/')) return new Response(null, { status: set ? 204 : 404 })
    if (path === '/messages' && method === 'GET') {
      this.pollCapacities.push(Number(new Headers(options.headers).get('X-ScaleSetMaxCapacity')))
      if (this.rejectNextPoll) {
        this.rejectNextPoll = false
        return new Response('private response body', { status: 503 })
      }
      if (!this.messages.length)
        await new Promise<void>((resolve, reject) => {
          const signal = options.signal!
          const abort = () => {
            this.waiter = undefined
            reject(signal.reason)
          }
          signal.throwIfAborted()
          this.waiter = () => {
            this.waiter = undefined
            signal.removeEventListener('abort', abort)
            resolve()
          }
          signal.addEventListener('abort', abort, { once: true })
        })
      const message = this.messages.shift()
      return message === null ? new Response(null, { status: 202 }) : Response.json(message)
    }
    if (path.startsWith('/messages/') && method === 'DELETE') {
      this.acknowledged.push(Number(path.split('/').at(-1)))
      return new Response(null, { status: 204 })
    }
    if (path.endsWith('/acquirejobs')) {
      if (this.loseBeforeAcquire) {
        this.loseBeforeAcquire = false
        throw Error('Request did not reach Actions')
      }
      this.acquired.push(data)
      if (this.interruptAcquisition) {
        this.target += data.length
        this.interruptAcquisition()
        this.interruptAcquisition = undefined
        throw Error('Lost acquisition reply')
      }
      const accepted = data.filter((id: number) => !this.rejectAcquisition.has(id))
      return Response.json({ count: accepted.length, value: accepted })
    }
    if (path.endsWith('/generatejitconfig')) {
      const runner = { id: 100 + this.runners.size, name: data.name, runnerScaleSetId: setId }
      this.runners.set(data.name, runner)
      return Response.json({ runner, encodedJITConfig: Buffer.from(data.name).toString('base64') })
    }
    if (path.endsWith('/agents')) {
      const runner = this.runners.get(addr.searchParams.get('agentName')!)
      return Response.json({ count: runner ? 1 : 0, value: runner ? [runner] : [] })
    }
    if (path.includes('/agents/') && method === 'DELETE') {
      for (const [name, runner] of this.runners) if (path.endsWith('/' + runner.id)) this.runners.delete(name)
      return new Response(null, { status: 204 })
    }
    throw new Error('Unexpected Actions request ' + method + ' ' + path)
  }
}

function signedJob(job: number, status: 'queued' | 'completed' = 'queued', labels = ['boxlite']) {
  const secret = Buffer.alloc(32, 1)
  const raw = Buffer.from(
    JSON.stringify({
      action: status,
      installation: { id: 1 },
      repository: { id: 21, owner: { id: 7 } },
      workflow_job: { id: job, run_id: 31, status, labels },
    }),
  )
  return verifyWebhook(
    {
      raw,
      event: 'workflow_job',
      delivery: randomUUID(),
      signature: 'sha256=' + createHmac('sha256', secret).update(raw).digest('hex'),
    },
    secret,
  )!
}

function deferred<T = void>() {
  let resolve!: (value: T) => void
  const promise = new Promise<T>((done) => {
    resolve = done
  })
  return { promise, resolve }
}

const scenarios = [
  'rotates an idle set on rollover after empty polls with a first snapshot notice',
  'rotates an idle set on rollover after zero messages when a job interrupts the new drain',
  'keeps an idle set on rollover when a second job interrupts a stalled first snapshot drain',
  'keeps an idle set on rollover when statistics find a first snapshot assignment',
  'keeps an idle set on rollover when the first snapshot loses capacity during drain',
  'keeps an idle set on rollover when the first snapshot drain receives an event without a request ID',
  'wakes an idle set on rollover with a job received during discovery',
  'rechecks an idle set on rollover after worker release',
  'rechecks an idle set on rollover after zero-capacity polling starts',
  'wakes an idle set on rollover after a notice enters the first snapshot',
  'wakes an idle set on rollover after a notice interrupts the new drain',
  'leaves an idle set parked on rollover after confirmed deletion',
  'avoids GitHub on rollover when a stale scan still lists an idle set after confirmed deletion',
  'parks an idle set on rollover after the original ID disappeared',
  'leaves a session for fresh demand during paged idle recovery',
  'acknowledges a late completion when the last worker releases first on an idle set',
  'acknowledges a late completion while the last worker releases on an idle set',
  'retires on higher deployment during scale set authorization',
  'reports same deployment takeover during scale set authorization',
  'reports corrupt lease during scale set authorization',
  'keeps capacity for an idle set when the last worker releases during the quota read',
  'keeps capacity for an idle set when the last worker releases during the quota read retry',
  'retires an idle set when the last worker releases after the absent scan',
  'retires an idle set when the last worker releases during the absent scan',
  'retires an idle set when the last worker releases before the absent scan',
  'serves new demand on an idle set when the last worker releases before the absent scan',
  'retains both queued notices when one slot accepts only one offer',
  'keeps a queued job across an empty poll with spare capacity',
  'keeps a queued wake when a zero-capacity poll reports another job completed',
  'keeps a replacement job awake when the original job completes during its poll',
  'provisions an assigned job first seen on the final inspection of an idle set',
  'preserves an idle set when a queued notice commits before retirement',
  'preserves an idle set when a scanned notice commits before retirement',
  'retires an idle set when an unrelated label notice commits before retirement',
  'wakes a recovered zero-capacity poll on an idle set',
  'preserves an idle set with a notice in the first takeover snapshot',
  'preserves an idle set with a notice in the first takeover snapshot during peer recovery',
  'keeps the original name after a delayed deletion of an idle set',
  'retires an idle set once for two concurrent wakes',
  'retires an idle set and reconciles a lost reply on takeover',
  'retires an idle set and finds a replacement after its create reply is lost',
  'retires an idle set and fences a late DELETE reply after takeover',
  'retires an idle set and leaves it parked until demand returns',
  'preserves an idle set when demand interrupts its drain',
  'preserves an idle set when the drain returns a job offer',
  'parks an idle set with incomplete service statistics until its retry',
  'retries an idle set with incomplete service statistics when the deadline passes during session cleanup',
  'resumes an idle set with an available job despite incomplete statistics',
  'requeues an idle set with an available job when a label waits',
  'stops requeueing an idle set with an available job after a zero count when a label waits',
  'retires an idle set alongside another drained label in the same scope',
  'yields an idle set after its zero-capacity response when a label waits',
  'admits an unrelated repository notice during an idle set inbox check',
  'keeps an idle set when its owner stops before confirming the inbox',
  'schedules jobs assigned to an idle set during the fresh inbox read',
  'preserves an idle set when a matching notice arrives during its last GitHub read',
  'preserves an idle set when a matching notice arrives during its final journal write',
  'preserves an idle set when a matching notice arrives during its final credential exchange',
  'preserves an idle set when a new owner takes over during its final credential exchange',
  'preserves an idle set when a stale inbox snapshot misses a queued job',
  'preserves an idle set when a provider counter is missing',
  'preserves an idle set when its identity changes',
  'preserves an idle set when a worker is reserved during its last read',
  'keeps polling an idle set when a worker is reserved before its intent and statistics are incomplete',
  'retires an idle set after another label claims a slot during its journal commit',
  'retires an idle set after draining the original registration again on takeover',
  'preserves an idle set with assigned work after an uncertain DELETE',
  'preserves an idle set while its deletion outcome is unknown',
  'preserves an idle set when the admin exchange returns 404 on takeover',
  'does not retry registration after the only queued job completes during backoff',
  'replays a queued notice after takeover interrupts its first poll',
  'subtracts assigned jobs from acquired holds on an idle poll',
  'subtracts assigned jobs from acquired holds on reconnect',
  'reconciles acquired and replayed demand',
  'continues assigning workers when the event observer throws',
  'traces a failed poll with its scale set and HTTP status',
  'starts confirmed jobs when the planner first reads after the poll fails',
  'retries a confirmed create rejection after the offline target has left planning',
  'honors a newer zero before a delayed create rejection',
  'retries an offline assignment after a statless cancellation releases the other candidate',
  'refreshes stale assigned demand on the existing poll without querying idle or fresh sets',
  'keeps statistics permission denial local to the affected set',
  'honors a secondary statistics rate limit without retry headers',
  'wakes an opening session conflict when a queued job arrives',
  'caps an opening session conflict while a job waits',
  'distinguishes registration backoff for 401',
  'distinguishes registration backoff for 403',
  'distinguishes registration backoff for a provider cooldown',
  'distinguishes registration backoff for a REST secondary limit',
  'cancels disconnected reservations when GitHub confirms zero before dispatch',
  'backs off failed Box startup',
  'backs off a Box exit without a status code',
  'checks an organization runner group',
  'recovers an acknowledged JIT upload',
  'takes over after acquisition before the ledger commit',
  'retries a redelivered offer with its original charged slot',
  'rechecks a mixed offer after worker cleanup with quota open',
  'rechecks a mixed offer after worker cleanup with quota paused',
  'rechecks a mixed offer after worker cleanup with a second conflict',
  'releases an interrupted request omitted from the replacement session',
  'retains an interrupted acquisition that Actions still counts without a reoffer',
  'keeps the second hold after a delayed start confirms the first assignment',
  'releases a rejected redelivery for another offer',
  'uses the free slot after a partially accepted retry',
  'reconciles a partial acquisition after an idle poll reduces holds',
  'acquires a reoffered request excluded from a partial reply',
  'requires spare quota to reacquire one of several ambiguous requests',
  'preserves an uncertain acquisition still counted by Actions',
  'holds accepted quota through idle polls and an owner restart',
  'reuses a held slot after cancellation between statistics samples',
  'returns an undispatched reservation for a deleted set',
  'gives every queued specification a turn beyond the session limit',
  'recovers an occupied label past a full page of sleeping registrations',
  'keeps a conflicting active worker update unacknowledged',
  'accepts a late completion if cleanup wins the worker update',
  'opens a repository session with one App credential',
  'opens an organization session with one App credential',
  'credits work only to the original JIT runner',
  'rejects conflicting persisted request identities on restore',
  'opens a healthy specification while 64 sessions back off',
  'releases a confirmed request that settled while disconnected',
  'preserves a confirmed acquisition reported by the new session',
  'recovers one confirmed hold after two accepted requests settle partially offline',
  'releases remaining ambiguous holds after a second reconnect reports zero',
  'releases an accepted hold after a missed lifecycle event on the same session',
  'honors a quota pause before retrying an unknown acquisition',
  'refreshes the acquire token with quota open',
  'refreshes the acquire token with quota paused',
  'refreshes the acquire token on redelivery with quota paused',
  'recovers idle retirement after a lost DELETE reply',
  'replaces the retired runner when demand returns after a lost DELETE reply',
  'rejects a charged retry against a stale quota record',
  'rejects a charged retry when its assigned Box becomes absent',
  'rejects a charged retry when its assigned Box starts closing',
  'rejects a charged retry when its last reserved worker starts',
  'requires an original set reservation when a drained request is reoffered',
  'retries a charged slot with 98 policy checks',
  'rechecks shrinking quota after a long poll',
  'leaves the remaining quota for already assigned demand',
  'starts an organization worker with the custom resource label',
  'discovers a custom resource label from a standalone PAT repository scan',
  'consumes signed request IDs across offers and a journal restart',
] as const
for (const storage of ['sqlite', 'postgres'])
  (storage === 'postgres' && !process.env.DB_HOST ? describe.skip : describe)('scale set listener ' + storage, () => {
    it.each(
      scenarios.filter((scenario) => storage === 'postgres' || !scenario.includes('unrelated repository notice')),
    )(
      '%s through the listener',
      async (scenario) => {
        const directory = mkdtempSync(join(tmpdir(), 'ci-scale-sets-'))
        const schema = 'ci_set_' + randomUUID().replaceAll('-', '')
        const db = storage === 'sqlite' ? new SqliteStateDatabase(directory) : undefined
        let pg: DataSource | undefined
        if (!db) {
          if (!['localhost', '127.0.0.1', '::1'].includes(process.env.DB_HOST!))
            throw Error('Disposable local PostgreSQL required')
          pg = await new DataSource({
            type: 'postgres',
            host: process.env.DB_HOST,
            port: Number(process.env.DB_PORT || 5432),
            username: process.env.DB_USERNAME,
            password: process.env.DB_PASSWORD,
            database: process.env.DB_DATABASE,
            extra: { options: '-c search_path=' + schema + ',public', application_name: schema },
          }).initialize()
          await pg.query('CREATE SCHEMA ' + schema)
          await pg.query(postgresStateTable)
        }
        const idlePage = scenario.includes('paged idle recovery')
        const pagedRestore =
          idlePage ||
          scenario === 'gives every queued specification a turn beyond the session limit' ||
          scenario === 'recovers an occupied label past a full page of sleeping registrations'
        let onNoticePage: ((prefix: unknown) => Promise<void>) | undefined
        const connection = pg
        const database =
          connection && scenario.includes('unrelated repository notice')
            ? new PostgresStateDatabase({
                transaction: (isolation, run) =>
                  connection.transaction(isolation, (tx) =>
                    run({
                      query: async (sql, args) => {
                        const rows = await tx.query(sql, args)
                        if (sql.includes('ORDER BY record_key LIMIT')) await onNoticePage?.(args?.[2])
                        return rows
                      },
                    }),
                  ),
              })
            : (db ?? new PostgresStateDatabase(pg!))
        const rollover = scenario.includes('on rollover')
        const authorizing = scenario.endsWith('during scale set authorization')
        const exchangeTakeover = scenario.includes('takes over during its final credential exchange')
        const deployment = pagedRestore || rollover || authorizing || exchangeTakeover ? 1 : undefined
        let state = new ListenerState(database, 'test', deployment)
        const journal = new ExecutionJournal(state)
        const fixture = new ActionsFixture()
        const fetch = jest.spyOn(globalThis, 'fetch').mockImplementation(fixture.fetch.bind(fixture))
        const scope: ExecutionScope = {
          binding: 'personal-token',
          actor: 'actor',
          generation: 1,
          organization: 'tenant',
          installation: { id: 0, account: { ...fixture.repository.owner, type: 'User' } },
          runners: { kind: 'repository', repository: fixture.repository, allowPrivate: true, allowPublic: false },
        }
        const checksSetRetirement = scenario.includes('an idle set')
        const checkCredential = scenario.endsWith('with one App credential')
        let source: CredentialSource = { kind: 'pat', repository: 21, token: () => 'local-token' }
        if (
          scenario === 'keeps a replacement job awake when the original job completes during its poll' ||
          checksSetRetirement ||
          authorizing ||
          checkCredential ||
          scenario === 'does not retry registration after the only queued job completes during backoff' ||
          scenario === 'checks an organization runner group' ||
          scenario === 'starts an organization worker with the custom resource label'
        ) {
          scope.binding = 'binding-org'
          scope.installation = { id: 1, account: { ...fixture.repository.owner, type: 'Organization' } }
          scope.runners = {
            kind: 'organization',
            account: fixture.repository.owner,
            group: 5,
            repositories: [21],
            allowPrivate: true,
            allowPublic: false,
          }
          fixture.installation = {
            ...scope.installation,
            permissions: { metadata: 'read', actions: 'read', organization_self_hosted_runners: 'write' },
            suspended: false,
          }
          if (scenario.startsWith('opens a repository session')) {
            scope.installation = { id: 1, account: { ...fixture.repository.owner, type: 'User' } }
            scope.runners = {
              kind: 'repository',
              repository: fixture.repository,
              allowPublic: false,
              allowPrivate: true,
            }
            fixture.installation = {
              ...scope.installation,
              permissions: { metadata: 'read', administration: 'write' },
              suspended: false,
            }
          }
          const keys = generateKeyPairSync('rsa', { modulusLength: 2048 })
          source = {
            kind: 'app',
            app: new GitHubAppSource({ issuer: 'test', privateKey: () => keys.privateKey }),
            installation: fixture.installation,
          }
        }
        const scanOnly = scenario === 'discovers a custom resource label from a standalone PAT repository scan'
        if (scanOnly || scenario === 'starts an organization worker with the custom resource label') {
          fixture.labels = ['boxlite-1vcpu-1gbmem-10gbdisk']
          fixture.discoverCustom = true
        }
        const checksBackoff = scenario.startsWith('backs off')
        const checksJitRecovery = scenario === 'recovers an acknowledged JIT upload'
        const boxes = new Map<string, WorkerState>()
        const delivered = new Set<string>()
        const confirmed = new Set<string>()
        let canConfirmJit = !checksJitRecovery
        const workers: WorkerExecutor = {
          recoverJit: async (name) => {
            if (!canConfirmJit || !delivered.has(name)) return 'unknown'
            confirmed.add(name)
            return 'delivered'
          },
          create: jest.fn(async (launch) => {
            const box = { box_id: randomUUID(), status: 'running', recoverableJit: true }
            boxes.set(launch.name, box)
            return box
          }),
          get: async (name) => {
            const box = boxes.get(name)
            if (!box) throw new ConfirmedWorkerAbsent()
            return box
          },
          stop: async (name) => {
            boxes.get(name)!.status = 'stopped'
          },
          remove: async (name) => {
            boxes.delete(name)
          },
          deliverJit: jest.fn(async (name, jit) => {
            expect(Buffer.from(jit, 'base64').toString()).toBe(name)
            delivered.add(name)
            if (checksJitRecovery) throw Error('Lost Box upload reply')
          }),
        }
        const errors: string[] = []
        const observe = jest.fn()
        if (scenario === 'continues assigning workers when the event observer throws')
          observe.mockImplementation(() => {
            throw new Error('logging unavailable')
          })
        const host: ListenerHost = {
          observe,
          discover: async () => ({ scopes: [scope], completed: [], pending: false, ready: true }),
          backend: async (original, lease) =>
            new GitHubExecutionBackend(state, lease, original, source, { workers, authorize: async () => {} }, [
              'boxlite',
            ]),
          report: (error, operation) => errors.push(operation + ': ' + String(error)),
          scan: jest.fn(),
          accept: (event) => new ListenerInbox(state).receive(event),
        }
        const report = jest.spyOn(host, 'report')
        let listener: Listener | undefined
        const receive = (notice: ReturnType<typeof signedJob>) => {
          if (!listener) throw Error('Start the listener before sending a job notice')
          return listener.receive(notice)
        }
        let maximum = 2
        let policyOwner: ExecutionLease | undefined
        let policyChecks: StateCheck[] | undefined
        const seedNotice = async (job: number, label: string) => {
          await state.ingest([
            {
              key: 'notice/' + scope.installation.id + '/' + job,
              expected: null,
              payload: {
                installationId: scope.installation.id,
                accountId: 7,
                repositoryId: 21,
                job: { id: job, runId: 31 },
                labels: [label],
              },
            },
          ])
        }
        let started = false
        const start = (queued = true) => {
          const controller = new AbortController()
          const owner = new Listener({
            state,
            host,
            worker: { image: 'jitbox', cpus: 2, memoryMiB: 2048, labels: ['boxlite'] },
            capacity: {
              resolve: async ({ lease }) => {
                policyOwner = lease
                return { limits: [{ maximum, domain: 'organization' }], checks: policyChecks }
              },
            },
            timing: { tickMs: authorizing || exchangeTakeover ? 60_000 : 5 },
          })
          listener = owner
          const initial = !started
          started = true
          const task = (async () => {
            if (initial && queued && !fixture.discoverCustom) await seedNotice(99999, 'boxlite')
            if (!initial && !rollover) {
              // Expire the stored lease even if the previous owner still awaits a DELETE reply.
              await database.transaction('test', async (tx) => {
                const lease = (await tx.get('@lease', true))!
                const expired = { ...lease, version: randomUUID(), payload: { until: 0 } }
                expect(await tx.put(expired, lease.version)).toBe(true)
              })
            }
            await owner.run(controller.signal)
          })()
          return async () => {
            controller.abort()
            await task
          }
        }
        const until = async (
          predicate: () => boolean | Promise<boolean>,
          wait: () => Promise<void> = () => delay(10),
        ) => {
          const deadline = performance.now() + 4500
          while (!(await predicate())) {
            if (performance.now() > deadline)
              throw new Error(
                'Listener deadline: ' +
                  JSON.stringify({ errors: errors.slice(-4), requests: fixture.requests.slice(-8) }),
              )
            await wait()
          }
        }
        let stop: (() => Promise<void>) | undefined
        try {
          await journal.initialize()
          if (exchangeTakeover) expect(await state.activate()).toBe(true)
          if (authorizing) {
            expect(await state.activate()).toBe(true)
            const entered = deferred()
            const resume = deferred()
            let closed = 0
            host.backend = async (original, lease) => {
              const authorize = async () => {
                entered.resolve()
                await resume.promise
              }
              const backend = new GitHubExecutionBackend(state, lease, original, source, { workers, authorize }, [
                'boxlite',
              ])
              const close = backend.close.bind(backend)
              backend.close = async () => {
                await close()
                closed++
              }
              return backend
            }
            stop = start()
            try {
              await entered.promise
              await until(() => !!listener?.['wake'], nextTurn)
              const higher = scenario.startsWith('retires')
              const corrupt = scenario.includes('corrupt')
              if (!higher) {
                await database.transaction('test', async (tx) => {
                  const lease = await tx.get('@lease', true)
                  if (!lease) throw new Error('Expected an active lease')
                  const change = corrupt ? { schema: 77 } : { payload: { until: 0 } }
                  expect(await tx.put({ ...lease, version: randomUUID(), ...change }, lease.version)).toBe(true)
                })
              }
              if (!corrupt) {
                const replacement = new ListenerState(database, 'test', higher ? 2 : 1)
                expect(await replacement.activate()).toBe(true)
                expect(await replacement.acquire(randomUUID(), 30_000)).toBeDefined()
              }
              resume.resolve()
              await until(() => report.mock.calls.length > 0 || (higher && closed > 0), nextTurn)
              if (higher) expect(report).not.toHaveBeenCalled()
              else {
                expect(report).toHaveBeenCalledTimes(1)
                expect(report).toHaveBeenCalledWith(
                  expect.objectContaining({ name: corrupt ? 'StateCorrupt' : 'LeaseLost' }),
                  'scale-set-session',
                  expect.objectContaining({ stage: 'authority' }),
                )
              }
              if (!corrupt) expect(closed).toBe(1)
              expect(fixture.sessions).toHaveLength(0)
              expect(workers.create).not.toHaveBeenCalled()
              return
            } finally {
              resume.resolve()
            }
          }
          if (rollover || scenario.includes('last worker releases')) {
            if (rollover) expect(await state.activate()).toBe(true)
            const quotaRace = scenario.includes('during the quota read')
            const count = scenario.endsWith('quota read retry') ? 2 : 1
            maximum = quotaRace ? count : 10
            stop = start(false)
            const owner = listener
            if (!owner) throw new Error('Expected a running listener')
            const key = scopeKey(decodeScope(scope))
            const cycle = owner['cycle'].bind(owner)
            const paused = deferred<Parameters<Listener['cycle']>>()
            const resume = deferred()
            const releasing = deferred()
            const allowRelease = deferred()
            const released = deferred()
            // Step the real listener session while its planner and execution queues run independently.
            owner['cycle'] = async (...args) => {
              paused.resolve(args)
              await resume.promise
            }
            try {
              const [session, signal] = await paused.promise
              const tick = async () => {
                await cycle(session, signal)
                await until(() => !session.planning.revision(key), nextTurn)
              }
              await receive(signedJob(901))
              await tick()
              await until(() => fixture.pollCapacities.length === 1, nextTurn)
              fixture.publish(1, count)
              await until(() => fixture.acknowledged.includes(1), nextTurn)
              await tick()
              const runtime = session.runtimes.get(key)
              if (!runtime) throw new Error('Missing listener runtime for the assigned job')
              const { pool } = runtime
              const { rows } = await journal.workers(session.lease, key)
              const [worker] = rows
              const settled = () =>
                until(() => rows.every((row) => !session.execution.revision(row.record.key)), nextTurn)
              await settled()
              expect(pool.chargedInSet(9)).toBe(count)
              const completions = [...fixture.runners.values()].map((runner) => ({
                messageType: 'JobCompleted',
                runnerName: runner.name,
                runnerId: runner.id,
              }))
              await receive(signedJob(901, 'completed'))
              const late = scenario.startsWith('acknowledges a late completion')
              fixture.publish(2, 0, [], late ? [] : completions)
              await until(() => fixture.acknowledged.includes(2), nextTurn)
              expect(boxes.size).toBe(count)
              for (const box of boxes.values()) {
                box.status = 'stopped'
                box.exit_code = 0
              }
              await tick()
              await settled()
              expect(boxes.size).toBe(0)
              expect(await journal.used(scope.organization)).toBe(count)
              expect(pool.chargedInSet(9)).toBe(count)

              const ledger = owner['journal']
              if (quotaRace) {
                await until(() => fixture.pollCapacities.length === 3, nextTurn)
                const read = ledger.remainingCapacity.bind(ledger)
                const advance = ledger.advance.bind(ledger)
                const permits = new Map(rows.map((row) => [row.record.key, deferred()]))
                const snapshots: number[] = []
                jest.spyOn(ledger, 'advance').mockImplementation(async (...args) => {
                  if (args[3].box?.phase === 'absent') await permits.get(args[1])?.promise
                  return advance(...args)
                })
                // Commit one real release between each quota snapshot and its return to the poller.
                jest.spyOn(ledger, 'remainingCapacity').mockImplementation(async (...args) => {
                  const free = await read(...args)
                  const index = snapshots.length
                  snapshots.push(free)
                  if (!index) await tick()
                  const row = rows[index]
                  if (row) {
                    permits.get(row.record.key)?.resolve()
                    await until(() => !session.execution.revision(row.record.key), nextTurn)
                  }
                  return free
                })
                try {
                  fixture.publish(3, 0)
                  await until(() => fixture.pollCapacities.length === 4, nextTurn)
                  expect(fixture.pollCapacities.at(-1)).toBe(count)
                  expect(await journal.used(scope.organization)).toBe(0)
                  expect(pool.chargedInSet(9)).toBe(0)
                  fixture.publish(4, 0)
                  await until(() => fixture.pollCapacities.length === 5, nextTurn)
                  expect(fixture.pollCapacities.at(-1)).toBe(count)
                  expect(snapshots).toEqual(count === 1 ? [0, 1, 1] : [0, 1, 2, 2])
                  expect(workers.create).toHaveBeenCalledTimes(count)
                  expect(workers.deliverJit).toHaveBeenCalledTimes(count)
                  return
                } finally {
                  for (const permit of permits.values()) permit.resolve()
                }
              }
              if (late) {
                const cleanupFirst = scenario.includes('releases first')
                const resumeWrite = deferred()
                const advance = ledger.advance.bind(ledger)
                let pausedWrite = false
                jest.spyOn(ledger, 'advance').mockImplementation(async (...args) => {
                  const change = args[3]
                  if (!pausedWrite && (cleanupFirst ? change.runner?.worked : change.box?.phase === 'absent')) {
                    pausedWrite = true
                    await resumeWrite.promise
                  }
                  return advance(...args)
                })
                const send = () => fixture.publish(3, 0, [], completions)
                const ack = () => fixture.acknowledged.includes(3)
                try {
                  expect((await ledger.allocation(session.lease, worker.record.key))?.value).toMatchObject({
                    closing: true,
                    delivery: 'done',
                  })
                  if (cleanupFirst) {
                    send()
                    await until(() => pausedWrite || ack(), nextTurn)
                    await tick()
                    await settled()
                    resumeWrite.resolve()
                    await until(() => ack() || report.mock.calls.length > 0, nextTurn)
                  } else {
                    await tick()
                    await until(() => pausedWrite, nextTurn)
                    send()
                    await until(ack, nextTurn)
                    resumeWrite.resolve()
                    await settled()
                  }
                  expect(report).not.toHaveBeenCalled()
                  expect(fixture.acknowledged).toEqual([1, 2, 3])
                  expect(fixture.sessions).toHaveLength(1)
                  expect((await journal.scope(session.lease, key)).active).toBe(0)
                  expect(await journal.used(scope.organization)).toBe(0)
                  expect(pool.chargedInSet(9)).toBe(0)
                  expect(workers.create).toHaveBeenCalledTimes(1)
                  expect(workers.deliverJit).toHaveBeenCalledTimes(1)
                  return
                } finally {
                  resumeWrite.resolve()
                }
              }
              const release = ledger.release.bind(ledger)
              jest.spyOn(ledger, 'release').mockImplementationOnce(async (...args) => {
                releasing.resolve()
                await allowRelease.promise
                await release(...args)
                released.resolve()
              })
              await tick()
              await releasing.promise
              const read = ledger.workers.bind(ledger)
              let scannedPhase: string | undefined
              jest.spyOn(ledger, 'workers').mockImplementationOnce(async (...args) => {
                const snapshot = await read(...args)
                scannedPhase = snapshot.rows[0]?.value.box.phase
                if (scenario.includes('during the absent scan')) {
                  allowRelease.resolve()
                  await released.promise
                }
                return snapshot
              })
              if (scenario.includes('before')) {
                allowRelease.resolve()
                await released.promise
              }
              await tick()
              if (rollover || scenario.includes('after')) allowRelease.resolve()
              await settled()
              expect(scannedPhase).toBe(scenario.includes('before') ? undefined : 'absent')
              expect(report).not.toHaveBeenCalled()

              for (let i = 0; i < 10; i++) await tick()
              expect((await journal.scope(session.lease, key)).active).toBe(0)
              expect(await journal.used(scope.organization)).toBe(0)
              owner['cycle'] = cycle
              resume.resolve()
              if (rollover) {
                expect(pool.chargedInSet(9)).toBe(0)
                const deleted = scenario.includes('confirmed deletion')
                const snapshot = scenario.includes('stale scan')
                  ? await ScaleSetController.recover(state, session.lease)
                  : undefined
                const missing = scenario.includes('disappeared')
                const queued = scenario.includes('first snapshot')
                const interrupt = !queued && scenario.includes('interrupts')
                const duringDiscovery = scenario.includes('during discovery')
                const path = '/tenant/_apis/runtime/runnerscalesets/9'
                const registration = 'scale-set/' + key.slice(6) + '/boxlite'
                const saved = async () => (await state.read([registration]))[0].payload as { set: number | null }
                if (scenario.includes('zero-capacity') || deleted) {
                  for (let i = 0; i < 2; i++) await fixture.completeIdlePoll(until)
                  expect(fixture.pollCapacities.at(-1)).toBe(0)
                  if (deleted) {
                    fixture.idle()
                    await until(async () => (await saved()).set === null)
                  }
                }
                expect(await saved()).toMatchObject({ set: deleted ? null : 9, held: 0, assigned: 0, pending: [] })
                const successor = new ListenerState(database, 'test', 2)
                expect(await successor.activate()).toBe(true)
                expect(await state.superseded()).toBe(true)
                await stop()
                state = successor
                if (missing) await fixture.fetch('https://local.invalid' + path, { method: 'DELETE' })
                if (queued) await new ListenerInbox(state).receive(signedJob(902))
                if (duringDiscovery) {
                  const discover = host.discover
                  host.discover = async (...args) => {
                    await new ListenerInbox(state).receive(signedJob(902))
                    return discover(...args)
                  }
                }
                const polls = fixture.pollCapacities.length
                const requests = fixture.requests.length
                const actions = () =>
                  fixture.requests.slice(requests).filter((call) => /runnerscalesets|\/messages/.test(call))
                const firstCycle = deferred<Parameters<Listener['cycle']>[0]>()
                // Replay a real scan that finished before the parking write, on a backend with no connection.
                const scan = snapshot && jest.spyOn(ScaleSetController, 'recover').mockResolvedValueOnce(snapshot)
                stop = start(false)
                if (!listener) throw Error('Expected a successor')
                const next = listener['cycle'].bind(listener)
                listener['cycle'] = async (...args) => {
                  await next(...args)
                  firstCycle.resolve(args[0])
                }
                const recovered = await firstCycle.promise.finally(() => scan?.mockRestore())
                expect(recovered.runtimes.has(key)).toBe(!deleted || !!snapshot)
                if (snapshot) {
                  const sets = recovered.runtimes.get(key)?.sets
                  if (!sets) throw Error('Expected the saved idle registration to be checked')
                  await until(() => !sets['lanes'].size, nextTurn)
                  expect(fixture.requests.slice(requests)).toEqual([])
                }
                if (duringDiscovery) {
                  expect(recovered.runtimes.get(key)?.sets?.['demand'].has('boxlite')).toBe(true)
                  expect(observe).toHaveBeenCalledWith(
                    expect.objectContaining({ event: 'ci-listener-inbox', queued: 1 }),
                  )
                }
                if (missing) {
                  await until(async () => (await saved()).set === null)
                  expect(actions()).toEqual(['GET ' + path])
                } else if (deleted) {
                  expect(actions()).toEqual([])
                } else {
                  await until(() => fixture.pollCapacities.length > polls)
                  expect(fixture.pollCapacities.slice(polls)).toEqual([10])
                  if (!queued && !duringDiscovery) {
                    await fixture.completeIdlePoll(until)
                    expect(fixture.pollCapacities.slice(polls)).toEqual([10, 0])
                    if (!interrupt) {
                      fixture.idle()
                      await until(async () => (await saved()).set === null)
                      expect(actions()).toEqual([
                        'GET ' + path,
                        'POST ' + path + '/sessions',
                        'GET /messages',
                        'GET /messages',
                        'GET ' + path,
                        'DELETE ' + path,
                      ])
                    }
                  }
                }
                expect(fixture.registrations).toHaveLength(1)
                if (!queued && !duringDiscovery) {
                  const beforeWake = fixture.pollCapacities.length
                  await receive(signedJob(902))
                  await until(() => fixture.pollCapacities.length > beforeWake)
                }
                const reuse = queued || interrupt || duringDiscovery
                expect(fixture.pollCapacities.at(-1)).toBe(10)
                expect(fixture.requests.filter((call) => call === 'DELETE ' + path)).toHaveLength(reuse ? 0 : 1)
                expect(fixture.registrations).toHaveLength(reuse ? 1 : 2)
                expect(fixture.registrations.at(-1)).toEqual({ ...fixture.registrations[0], id: reuse ? 9 : 10 })
                const rotate = scenario.startsWith('rotates')
                const keep = scenario.startsWith('keeps')
                const assignment = scenario.includes('statistics find')
                if (rotate || keep) {
                  const zeros = scenario.includes('zero messages')
                  const reply = async (id: number) => {
                    const before = fixture.pollCapacities.length
                    if (zeros) fixture.publish(id, 0)
                    else fixture.idle()
                    await until(() => fixture.pollCapacities.length > before, nextTurn)
                  }
                  await reply(3)
                  expect(fixture.pollCapacities.at(-1)).toBe(10)
                  if (assignment) fixture.target = 1
                  await reply(4)
                  if (assignment) expect(await saved()).toMatchObject({ set: 9, assigned: 1 })
                  else {
                    expect(fixture.pollCapacities.at(-1)).toBe(0)
                    if (scenario.includes('loses capacity')) {
                      maximum = 0
                      await reply(5)
                      expect(await saved()).toMatchObject({ set: 9, assigned: 0 })
                      expect(fixture.pollCapacities.at(-1)).toBe(0)
                      maximum = 10
                      await reply(6)
                      expect(fixture.pollCapacities.at(-1)).toBe(10)
                    } else if (scenario.includes('without a request ID')) {
                      fixture.publish(5, 0, [], [{ messageType: 'JobAssigned' }])
                      await until(() => fixture.acknowledged.includes(5))
                      await until(() => fixture.pollCapacities.at(-1) === 10)
                      expect(await saved()).toMatchObject({ set: 9, assigned: 0 })
                    } else if (keep) {
                      await receive(signedJob(903))
                      await until(() => fixture.pollCapacities.at(-1) === 10)
                    } else {
                      await reply(5)
                      if (zeros) expect(fixture.acknowledged.slice(-3)).toEqual([3, 4, 5])
                      expect(fixture.registrations).toEqual([
                        fixture.registrations[0],
                        { ...fixture.registrations[0], id: 10 },
                      ])
                      expect(actions().filter((call) => call === 'DELETE ' + path)).toHaveLength(1)
                      expect(await saved()).toMatchObject({ set: 10, assigned: 0, held: 0 })
                      for (let i = 0; i < 4; i++) await reply(6 + i)
                      expect(fixture.pollCapacities.slice(-5)).toEqual([10, 10, 10, 10, 10])
                    }
                    expect(workers.create).toHaveBeenCalledTimes(1)
                    expect(await journal.used(scope.organization)).toBe(0)
                  }
                  expect((await state.read(['notice/1/902']))[0]).toBeDefined()
                  if (keep) expect(actions()).not.toContain('DELETE ' + path)
                }
                if (!assignment) fixture.publish(11, 1)
                await until(() => delivered.size === 2)
                expect(fixture.sessions).toHaveLength((reuse && !rotate) || deleted || missing ? 2 : 3)
                expect(workers.create).toHaveBeenCalledTimes(2)
                expect(workers.deliverJit).toHaveBeenCalledTimes(2)
                expect(fixture.requests.filter((call) => call.endsWith('/generatejitconfig'))).toHaveLength(2)
                expect(await journal.used(scope.organization)).toBe(1)
                return
              }
              const newDemand = scenario.startsWith('serves new demand')
              for (let i = 0; i < 10 && fixture.definition; i++) {
                if (newDemand && fixture.pollCapacities.at(-1) === 0) break
                const polls = fixture.pollCapacities.length
                fixture.idle()
                await until(() => !fixture.definition || fixture.pollCapacities.length > polls, nextTurn)
              }
              expect({
                charged: pool.chargedInSet(9),
                polls: fixture.pollCapacities.slice(2),
                retired: !fixture.definition,
              }).toEqual({ charged: 0, polls: [10, 10, 0], retired: !newDemand })
              const path = '/tenant/_apis/runtime/runnerscalesets/9'
              const registrations = () => fixture.requests.filter((call) => call.endsWith('/generatejitconfig'))
              expect(workers.create).toHaveBeenCalledTimes(1)
              expect(workers.deliverJit).toHaveBeenCalledTimes(1)
              expect(registrations()).toHaveLength(1)
              if (newDemand) {
                await receive(signedJob(902))
                await until(() => fixture.pollCapacities.at(-1) === 10, nextTurn)
                fixture.publish(3, 1)
                await until(() => delivered.size === 2, nextTurn)
                expect(fixture.requests).not.toContain('DELETE ' + path)
                expect(fixture.registrations).toHaveLength(1)
                expect(pool.chargedInSet(9)).toBe(1)
                expect(await journal.used(scope.organization)).toBe(1)
                expect(workers.create).toHaveBeenCalledTimes(2)
                expect(workers.deliverJit).toHaveBeenCalledTimes(2)
                expect(registrations()).toHaveLength(2)
              } else {
                const requests = fixture.requests.filter((call) => call.endsWith(path))
                expect(requests.slice(-2)).toEqual(['GET ' + path, 'DELETE ' + path])
              }
            } finally {
              allowRelease.resolve()
              resume.resolve()
            }
            return
          }
          if (
            scenario === 'refreshes stale assigned demand on the existing poll without querying idle or fresh sets' ||
            scenario === 'keeps statistics permission denial local to the affected set' ||
            scenario === 'honors a secondary statistics rate limit without retry headers' ||
            scenario.includes('opening session conflict') ||
            scenario.startsWith('distinguishes registration backoff')
          ) {
            const denied = scenario === 'keeps statistics permission denial local to the affected set'
            const secondary = scenario === 'honors a secondary statistics rate limit without retry headers'
            if (denied || secondary)
              fetch.mockImplementation(async (input, opts = {}) => {
                if (new URL(String(input)).pathname.endsWith('/runnerscalesets/9') && fixture.throttledSets.has(9)) {
                  fixture.throttledSets.set(9, fixture.throttledSets.get(9)! + 1)
                  return Response.json(
                    {
                      message: denied
                        ? 'Resource not accessible by integration'
                        : 'You have exceeded a secondary rate limit.',
                    },
                    { status: 403 },
                  )
                }
                return fixture.fetch(input, opts)
              })
            const owner = (await state.acquire(randomUUID(), 300000))!
            await journal.define(owner, scope)
            fixture.target = 1
            const work = new ScaleSetWork()
            const controller = new ScaleSetController(
              state,
              owner,
              decodeScope(scope),
              ['boxlite'],
              journal,
              work,
              {
                service: new GitHubExecutionBackend(
                  state,
                  owner,
                  scope,
                  source,
                  { workers, authorize: async () => {} },
                  ['boxlite'],
                ).scaleSets,
                authority: async () => new Set(['repo']),
                charged: () => 1,
                releaseSupply: () => {},
                creationReady: () => true,
                policy: async () => ({ limits: [{ domain: 'organization' as const, maximum: 2 }] }),
                report: (error) => errors.push(String(error)),
                wake: () => {},
              },
              new AbortController().signal,
            )
            stop = () => controller.close()
            const now = Date.now.bind(Date)
            let elapsed = 0
            const clock = jest.spyOn(Date, 'now').mockImplementation(() => now() + elapsed)
            const calls = (path: string) => fixture.requests.filter((value) => value === 'GET ' + path).length
            const poll = () => fixture.completeIdlePoll(until)
            try {
              if (scenario.includes('opening session conflict')) {
                const queued = scenario.startsWith('caps')
                await seedNotice(901, 'boxlite')
                const [row] = await state.read(['notice/0/901'])
                const notify = () => controller.observe([{ label: 'boxlite', row }])
                let attempts = 0
                fixture.target = 0
                fetch.mockImplementation(async (input, opts = {}) => {
                  if (new URL(String(input)).pathname.endsWith('/sessions') && ++attempts <= 6)
                    return new Response(null, { status: 409 })
                  return fixture.fetch(input, opts)
                })
                const timers = jest.spyOn(globalThis, 'setTimeout')
                try {
                  if (queued) notify()
                  else controller.restoreLabel('boxlite')
                  for (let i = 1; i <= 6; i++) {
                    await until(() => errors.length === i && !controller['lanes'].size, nextTurn)
                    const timer = controller['cooling'].get('boxlite')
                    const index = timers.mock.results.findIndex((result) => result.value === timer)
                    const [retry, ms] = timers.mock.calls[index]
                    expect(attempts).toBe(i)
                    if (queued) expect(ms).toBeLessThan(5500)
                    if (!queued && i === 6) {
                      expect(ms).toBeGreaterThan(31000)
                      notify()
                      expect(controller['cooling'].has('boxlite')).toBe(false)
                    } else {
                      clearTimeout(timer)
                      elapsed += Number(ms) + 5
                      retry()
                    }
                  }
                  await until(() => calls('/messages') > 0)
                  expect(attempts).toBe(7)
                  expect(fixture.registrations).toHaveLength(1)
                  expect(fixture.sessions).toHaveLength(1)
                } finally {
                  timers.mockRestore()
                }
                return
              }
              if (scenario.startsWith('distinguishes registration backoff')) {
                const rest = scenario.endsWith('REST secondary limit')
                const limited = rest || scenario.endsWith('provider cooldown')
                const failurePath = rest
                  ? '/repos/owner/repo/actions/runners/registration-token'
                  : '/actions/runner-registration'
                const status = scenario.endsWith('401') ? 401 : 403
                fetch.mockImplementation(async (input, opts = {}) => {
                  if (new URL(String(input)).pathname !== failurePath) return fixture.fetch(input, opts)
                  if (rest) return Response.json({ message: 'You have exceeded a secondary rate limit.' }, { status })
                  return new Response(null, { status, headers: limited ? { 'retry-after': '60' } : undefined })
                })
                controller.restoreLabel('boxlite')
                await until(() => errors.length > 0)
                const peer = jest.fn(async () => 'fresh')
                expect(await work.refreshStatistics(peer, peer)).toBe(limited ? undefined : 'fresh')
                expect(peer).toHaveBeenCalledTimes(limited ? 0 : 1)
                return
              }
              controller.restoreLabel('boxlite')
              await until(() => calls('/messages') > 0)
              const stats = () => calls('/tenant/_apis/runtime/runnerscalesets/9')
              const initial = stats()
              await poll()
              expect(stats()).toBe(initial)
              elapsed += 51_000
              fixture.publish(1, 1)
              await until(() => fixture.acknowledged.includes(1))
              await poll()
              expect(stats()).toBe(initial)
              elapsed += 51_000
              await poll()
              expect(stats()).toBe(initial + 1)
              await poll()
              expect(stats()).toBe(initial + 1)
              fixture.target = 0
              elapsed += 51_000
              await poll()
              expect(controller.targets().map((target) => target.assigned)).toEqual([0])
              elapsed += 51_000
              await poll()
              expect(stats()).toBe(initial + 2)
              fixture.publish(2, 1)
              await until(() => fixture.acknowledged.includes(2))
              elapsed += 51_000
              fixture.throttledSets.set(9, 0)
              fixture.idle()
              await until(() => errors.length > 0)
              expect(fixture.throttledSets.get(9)).toBe(1)
              const anotherSet = jest.fn(async () => 'refreshed')
              if (denied) {
                expect(controller.targets()).toHaveLength(0)
                elapsed += 5100
                expect(await work.refreshStatistics(anotherSet, anotherSet)).toBe('refreshed')
                return
              }
              expect(controller.targets()).toEqual([
                expect.objectContaining({ assigned: 1, delivery: expect.objectContaining({ offline: true }) }),
              ])
              elapsed += 59_000
              expect(await work.refreshStatistics(anotherSet, anotherSet)).toBeUndefined()
              expect(anotherSet).not.toHaveBeenCalled()
              elapsed += 1100
              expect(await work.refreshStatistics(anotherSet, anotherSet)).toBe('refreshed')
            } finally {
              clock.mockRestore()
            }
            return
          }
          if (
            scenario === 'rejects a charged retry when its assigned Box becomes absent' ||
            scenario === 'rejects a charged retry when its assigned Box starts closing' ||
            scenario === 'rejects a charged retry when its last reserved worker starts'
          ) {
            const owner = (await state.acquire(randomUUID(), 30000))!
            const key = await journal.define(owner, scope)
            const peer = await journal.define(owner, { ...scope, binding: 'peer', organization: 'peer' })
            const policy = { limits: [{ domain: 'global' as const, maximum: 2 }] }
            const supply = { labels: ['boxlite'], scaleSet: 9 }
            const slot = (await journal.reserve(owner, key, null, policy, supply))!
            const dispatched = await journal.advance(owner, slot.record.key, slot.record.version, {
              effect: { id: randomUUID(), kind: 'box-create' },
              box: { phase: 'requested', id: null },
            })
            const assigned = await journal.advance(owner, slot.record.key, dispatched.record.version, {
              box: { phase: 'known', id: 'assigned-box' },
            })
            fixture.target = 1
            fixture.loseBeforeAcquire = true
            const controller = new ScaleSetController(
              state,
              owner,
              decodeScope(scope),
              ['boxlite'],
              journal,
              new ScaleSetWork(),
              {
                service: new ActionsScaleSets('https://github.com/owner/repo', async () => 'local-token'),
                authority: async () => new Set(['repo']),
                charged: () => 1,
                releaseSupply: () => {},
                creationReady: () => true,
                policy: async () => policy,
                report: (error) => errors.push(String(error)),
                wake: () => {},
              },
              new AbortController().signal,
            )
            stop = () => controller.close()
            controller.restoreLabel('boxlite')
            await until(() => fixture.requests.includes('GET /messages'))
            fixture.publish(1, 1, [123])
            await until(() => fixture.sessions.length === 2)
            expect(await journal.used('tenant')).toBe(2)
            const becomesAbsent = scenario.endsWith('becomes absent')
            const commit = state.commit.bind(state)
            let intervened = false
            jest.spyOn(state, 'commit').mockImplementation(async (...args) => {
              const [, changes, checks] = args
              if (!intervened && checks !== undefined && changes[0].key.startsWith('scale-set/')) {
                intervened = true
                if (scenario === 'rejects a charged retry when its last reserved worker starts') {
                  const { rows } = await journal.workers(owner, key)
                  const reserved = rows.find((row) => row.value.box.phase === 'none')!
                  await journal.advance(owner, reserved.record.key, reserved.record.version, {
                    effect: { id: randomUUID(), kind: 'box-create' },
                    box: { phase: 'requested', id: null },
                  })
                } else {
                  await journal.advance(
                    owner,
                    assigned.record.key,
                    assigned.record.version,
                    becomesAbsent ? { box: { phase: 'absent', id: 'assigned-box' } } : { closing: true },
                  )
                  if (becomesAbsent) await journal.reserve(owner, peer, null, policy, { ...supply, scaleSet: 8 })
                }
              }
              return commit(...args)
            })
            fixture.publish(1, 1, [123])
            await until(() => fixture.acknowledged.includes(1) || fixture.sessions.length > 2)
            expect(intervened).toBe(true)
            expect(await journal.used('peer')).toBe(becomesAbsent ? 1 : 0)
            expect(fixture.acquired).toEqual([])
            return
          }
          if (scenario === 'opens a healthy specification while 64 sessions back off') {
            const owner = (await state.acquire(randomUUID(), 600))!
            const key = await journal.define(owner, scope)
            for (let n = 1; n <= 64; n++) {
              fixture.throttledSets.set(100 + n, 0)
              await state.commit(owner, [
                {
                  key: 'scale-set/' + key.slice(6) + '/boxlite-1vcpu-1gbmem-' + n + 'gbdisk',
                  expected: null,
                  payload: {
                    name: 'boxlite-' + randomUUID().replaceAll('-', ''),
                    set: 100 + n,
                    assigned: 1,
                    held: 0,
                    pending: [],
                    message: null,
                    session: null,
                  },
                },
              ])
            }
            stop = start()
            await until(
              () =>
                fixture.sessions.length === 1 && [...fixture.throttledSets.values()].every((attempts) => attempts > 0),
            )
            expect(fixture.definition?.labels).toEqual(expect.arrayContaining([{ name: 'boxlite', type: 'System' }]))
            await delay(1550)
            expect([...fixture.throttledSets.values()]).toEqual(Array(64).fill(1))
            return
          }
          if (scenario === 'keeps a queued wake when a zero-capacity poll reports another job completed') {
            const polls = () => fixture.requests.filter((request) => request === 'GET /messages').length
            maximum = 0
            await seedNotice(903, 'boxlite')
            stop = start(false)
            await until(() => polls() === 1)
            fixture.publish(1, 0, [], [{ messageType: 'JobCompleted', runnerRequestId: 902 }])
            await until(() => polls() === 2)
            maximum = 1
            fixture.idle()
            await until(
              () =>
                polls() >= 3 ||
                fixture.requests.some((request) => request.startsWith('DELETE ') && request.includes('/sessions/')),
            )
            expect(polls()).toBe(3)
            fixture.publish(2, 0, [903])
            await until(() => fixture.acknowledged.includes(2))
            expect(fixture.acquired).toEqual([[903]])
            return
          }
          if (scenario === 'keeps a queued job across an empty poll with spare capacity') {
            await seedNotice(501, 'boxlite')
            stop = start(false)
            await until(() => fixture.requests.includes('GET /messages'))
            fixture.idle()
            await until(
              () =>
                fixture.requests.filter((request) => request === 'GET /messages').length > 1 ||
                fixture.requests.some((request) => request.startsWith('DELETE ') && request.includes('/sessions/')),
            )
            expect((await state.read(['notice/0/501'])).map((row) => row.key)).toEqual(['notice/0/501'])
            fixture.publish(1, 0, [901])
            await until(() => fixture.acknowledged.includes(1))
            expect(fixture.acquired).toEqual([[901]])
            return
          }
          if (scenario === 'retains both queued notices when one slot accepts only one offer') {
            maximum = 1
            await seedNotice(501, 'boxlite')
            await seedNotice(502, 'boxlite')
            const cycles = jest.spyOn(state, 'recover')
            stop = start(false)
            fixture.publish(1, 0, [901, 902])
            await until(() => fixture.acknowledged.includes(1))
            const observed = cycles.mock.calls.length
            await until(() => cycles.mock.calls.length >= observed + 3)
            expect(fixture.acquired).toEqual([[901]])
            expect((await state.read(['notice/0/501', 'notice/0/502'])).map((row) => row.key)).toEqual([
              'notice/0/501',
              'notice/0/502',
            ])
            return
          }
          if (scenario === 'replays a queued notice after takeover interrupts its first poll') {
            await seedNotice(903, 'boxlite')
            stop = start(false)
            await until(() => fixture.requests.includes('GET /messages'))
            await stop()
            expect(await state.read(['notice/0/903'])).toHaveLength(1)
            stop = start(false)
            await until(() => fixture.sessions.length === 2)
            fixture.publish(1, 0, [903])
            await until(() => fixture.acknowledged.includes(1))
            expect(await state.read(['notice/0/903'])).toHaveLength(1)
            expect(fixture.acquired).toEqual([[903]])
            expect(await journal.used(scope.organization)).toBe(1)
            return
          }
          if (scenario === 'does not retry registration after the only queued job completes during backoff') {
            let registrations = 0
            fetch.mockImplementation(async (input, options = {}) => {
              if (new URL(String(input)).pathname.endsWith('/registration-token')) {
                registrations++
                return new Response(null, { status: 503 })
              }
              return fixture.fetch(input, options)
            })
            stop = start(false)
            await receive(signedJob(904))
            await until(() => report.mock.calls.some(([, , context]) => context?.retryAt !== undefined))
            const deadline = report.mock.calls.find(([, , context]) => context?.retryAt !== undefined)![2]!.retryAt!
            const before = registrations
            expect(before).toBeGreaterThan(0)
            await receive(signedJob(904, 'completed'))
            expect(await state.read(['notice/1/904'])).toEqual([])
            await until(() => Date.now() >= deadline + 100)
            expect(registrations).toBe(before)
            return
          }
          if (scenario === 'keeps a replacement job awake when the original job completes during its poll') {
            const observed = jest.spyOn(ScaleSetController.prototype, 'observe')
            try {
              stop = start(false)
              await receive(signedJob(901))
              const polls = () => fixture.requests.filter((request) => request === 'GET /messages').length
              await until(() => polls() === 1)
              await receive(signedJob(901, 'completed'))
              await receive(signedJob(902))
              await until(() =>
                observed.mock.calls.some(([notices]) => notices.length === 1 && notices[0].row.key === 'notice/1/902'),
              )
              fixture.idle()
              await until(() => polls() === 2)
              expect((await state.read(['notice/1/901', 'notice/1/902'])).map((row) => row.key)).toEqual([
                'notice/1/902',
              ])
              expect(fixture.sessions).toHaveLength(1)
              fixture.publish(1, 0, [902])
              await until(() => fixture.acknowledged.includes(1))
              expect(fixture.acquired).toEqual([[902]])
            } finally {
              observed.mockRestore()
            }
            return
          }
          if (scenario.includes('alongside another drained label')) {
            const peer = new ActionsFixture('peer-')
            const inspected = new Set<number>()
            let release!: () => void
            const bothInspected = new Promise<void>((resolve) => {
              release = resolve
            })
            fetch.mockImplementation(async (input, options = {}) => {
              if (String(input) === peer.queue) return peer.fetch(input, options)
              const path = new URL(String(input)).pathname
              if (path.endsWith('/10/sessions') && options.method === 'POST') {
                const session = await fixture.fetch(input, options)
                return Response.json({ ...(await session.json()), messageQueueUrl: peer.queue })
              }
              const exact = /\/runnerscalesets\/(9|10)$/.exec(path)
              if (exact && options.method === 'GET') {
                const id = Number(exact[1])
                const broker = id === 9 ? fixture : peer
                if (broker.pollCapacities.at(-1) === 0) {
                  inspected.add(id)
                  await bothInspected
                }
              }
              return fixture.fetch(input, options)
            })
            const observed = jest.spyOn(ScaleSetController.prototype, 'observe')
            const removed = (id: number) =>
              fixture.requests.includes('DELETE /tenant/_apis/runtime/runnerscalesets/' + id)
            try {
              stop = start(false)
              const custom = ['boxlite-1vcpu-1gbmem-10gbdisk']
              await receive(signedJob(901, 'queued'))
              await until(() => fixture.pollCapacities.length === 1)
              await receive(signedJob(902, 'queued', custom))
              await until(() => peer.pollCapacities.length === 1)
              observed.mockClear()
              await receive(signedJob(901, 'completed'))
              await receive(signedJob(902, 'completed', custom))
              await until(() => observed.mock.calls.some(([rows]) => rows.length === 0))
              for (const [id, broker] of [
                [9, fixture],
                [10, peer],
              ] as const) {
                broker.idle()
                await until(() => broker.pollCapacities.at(-1) === 0)
                broker.idle()
                await until(() => inspected.has(id))
              }
              release()
              await until(
                () =>
                  (removed(9) || fixture.pollCapacities.length > 2) && (removed(10) || peer.pollCapacities.length > 2),
              )
              expect([removed(9), removed(10)]).toEqual([true, true])
              expect([fixture.pollCapacities, peer.pollCapacities]).toEqual([
                [2, 0],
                [2, 0],
              ])
            } finally {
              release()
              observed.mockRestore()
            }
            return
          }
          if (checkCredential) {
            stop = start()
            await until(() => fixture.pollCapacities.length > 0)
            expect(fixture.requests.filter((r) => r.endsWith('/access_tokens'))).toHaveLength(1)
            expect(fixture.requests.filter((r) => r.endsWith('/registration-token'))).toHaveLength(1)
            expect(fixture.requests.filter((r) => r === 'DELETE /installation/token')).toHaveLength(1)
            expect(fixture.sessions).toHaveLength(1)
            return
          }
          if (checksSetRetirement) {
            const oldPath = '/tenant/_apis/runtime/runnerscalesets/9'
            let key: string
            const registration = async () => {
              if (!policyOwner) throw Error('Expected a lease after the first capacity poll')
              key ??= (await state.scan(policyOwner, { prefix: 'scale-set/' }))[0].key
              const payload = (await state.read([key]))[0]?.payload
              if (!payload || typeof payload !== 'object' || Array.isArray(payload)) throw Error('Missing registration')
              return payload
            }
            const uncertain = scenario.includes('uncertain DELETE')
            const credential404 = scenario.includes('admin exchange returns 404')
            const unknown = credential404 || scenario.includes('outcome is unknown')
            const late = scenario.includes('late DELETE')
            const lost = scenario.includes('lost reply')
            const parked = scenario.includes('parked until')
            const slowClose = scenario.includes('deadline passes during session cleanup')
            const delayedDelete = scenario.includes('after a delayed deletion')
            const wakeRecovered = scenario.includes('recovered zero-capacity')
            const knownOnTakeover = scenario.includes('first takeover snapshot')
            const redrain = scenario.includes('draining the original') || wakeRecovered || knownOnTakeover
            const peer = new ActionsFixture('peer-')
            const reserveDuringRead = scenario.includes('reserved during its last read')
            if (lost) fixture.labels = ['boxlite-1vcpu-1gbmem-10gbdisk']
            const job = (id: number, status: 'queued' | 'completed' = 'queued') => signedJob(id, status, fixture.labels)
            let reservedSet: number | undefined
            let deleting = false
            let uncertainReads = 0
            let release!: () => void
            const reply = new Promise<void>((resolve) => {
              release = resolve
            })
            let atLastCheck = false
            const exchangeBeforeDelete = scenario.includes('during its final credential exchange')
            let readyForDelete = false
            if (scenario.includes('during its final journal write') || exchangeBeforeDelete) {
              const commit = state.commit.bind(state)
              jest.spyOn(state, 'commit').mockImplementation(async (...args) => {
                const rows = await commit(...args)
                if (
                  !atLastCheck &&
                  rows.some(
                    ({ key, payload }) =>
                      key.startsWith('scale-set/') &&
                      payload &&
                      typeof payload === 'object' &&
                      !Array.isArray(payload) &&
                      payload.retiring &&
                      !payload.checkingInbox,
                  )
                ) {
                  readyForDelete = true
                  if (!exchangeBeforeDelete) {
                    atLastCheck = true
                    await reply
                  }
                }
                return rows
              })
            }
            fetch.mockImplementation(async (input, options = {}) => {
              const path = new URL(String(input)).pathname
              if (exchangeBeforeDelete && path === '/actions/runner-registration') {
                if (readyForDelete && !atLastCheck) {
                  atLastCheck = true
                  await reply
                }
                const claims = { exp: Math.floor(Date.now() / 1000) + 45 }
                return Response.json({
                  url: fixture.service,
                  token: 'a.' + Buffer.from(JSON.stringify(claims)).toString('base64url') + '.c',
                })
              }
              if (
                scenario.includes('during its last GitHub read') &&
                path === oldPath &&
                (options.method ?? 'GET') === 'GET' &&
                fixture.pollCapacities.includes(0) &&
                !atLastCheck
              ) {
                atLastCheck = true
                await reply
              }
              if (scenario.includes('when a label waits')) {
                if (String(input) === peer.queue) return peer.fetch(input, options)
                if (path.endsWith('/sessions') && options.method === 'POST' && path !== oldPath + '/sessions') {
                  const response = await fixture.fetch(input, options)
                  const queue = path.endsWith('/10/sessions') ? peer.queue : fixture.queue + '/peer'
                  return Response.json({ ...(await response.json()), messageQueueUrl: queue })
                }
                if (path === '/messages/peer') {
                  const signal = options.signal
                  if (!signal) throw Error('Expected peer poll to be abortable')
                  await delay(60000, undefined, { signal })
                }
              }
              if (path === oldPath && options.method === 'DELETE') {
                if (deleting && redrain) return fixture.fetch(input, options)
                deleting = true
                if (uncertain) fixture.target = 1
                const response =
                  delayedDelete || uncertain || unknown || redrain ? undefined : await fixture.fetch(input, options)
                await reply
                if (lost || !response) throw Error('Lost DELETE response')
                return response
              }
              if (deleting && credential404 && path === '/actions/runner-registration') {
                uncertainReads++
                return new Response(null, { status: 404 })
              }
              if (path === oldPath && deleting && options.method !== 'DELETE') {
                if (unknown) {
                  uncertainReads++
                  return new Response(null, { status: 503 })
                }
                if (late) return Response.json(null)
              }
              const result = await fixture.fetch(input, options)
              if (slowClose && options.method === 'DELETE' && path.startsWith(oldPath + '/sessions/')) await reply
              if (
                scenario.includes('create reply is lost') &&
                path.endsWith('/runnerscalesets') &&
                options.method === 'POST' &&
                fixture.registrations.length === 2
              )
                throw Error('Lost registration response')
              if (delayedDelete && path === oldPath && deleting && result.status === 200) {
                const old = await result.json()
                old.statistics.totalAvailableJobs = 1
                return Response.json(old)
              }
              if (path === oldPath && scenario.includes('identity changes') && fixture.pollCapacities.includes(0)) {
                return Response.json({ ...(await result.json()), runnerGroupId: 88 })
              }
              if (
                scenario.includes('with an available job') &&
                path === oldPath &&
                options.method === 'GET' &&
                fixture.pollCapacities.includes(0)
              ) {
                const body = await result.json()
                const reopened = fixture.requests.some((r) => r.startsWith('DELETE ' + oldPath + '/sessions/'))
                body.statistics.totalAvailableJobs = reopened && scenario.includes('after a zero count') ? 0 : 1
                delete body.statistics.totalIdleRunners
                return Response.json(body)
              }
              if (path === oldPath && reserveDuringRead && fixture.pollCapacities.includes(0)) {
                if (!policyOwner) throw Error('Expected a lease during retirement')
                const [scopeRow] = await state.scan(policyOwner, { prefix: 'scope/' })
                const slot = await journal.reserve(
                  policyOwner,
                  scopeRow.key,
                  null,
                  { limits: [{ maximum: 2, domain: 'organization' }] },
                  { labels: fixture.labels, scaleSet: 9 },
                )
                reservedSet = slot?.value.supply?.scaleSet
              }
              return result
            })
            const peerClaimsSlot = scenario.includes('another label claims')
            const ownReservation = scenario.includes('reserved before its intent')
            if (peerClaimsSlot || ownReservation) {
              const peerLabel = 'boxlite-1vcpu-1gbmem-10gbdisk'
              fixture.backgroundLabel = peerLabel
              const commit = state.commit.bind(state)
              let interleaved = false
              jest.spyOn(state, 'commit').mockImplementation(async (...args) => {
                const intent = args[1].find(
                  ({ key, payload }) =>
                    key.startsWith('scale-set/') &&
                    payload &&
                    typeof payload === 'object' &&
                    !Array.isArray(payload) &&
                    payload.retiring === true,
                )
                if (intent && !interleaved) {
                  interleaved = true
                  const [scopeRow] = await state.scan(args[0], { prefix: 'scope/' })
                  const registration = (await state.read([intent.key]))[0]
                  const slot = await journal.reserve(
                    args[0],
                    scopeRow.key,
                    null,
                    {
                      limits: [{ maximum: 2, domain: 'organization' }],
                      checks: ownReservation ? [{ key: registration.key, version: registration.version }] : [],
                    },
                    ownReservation ? { labels: fixture.labels, scaleSet: 9 } : { labels: [peerLabel], scaleSet: 8 },
                  )
                  reservedSet = slot?.value.supply?.scaleSet
                }
                return commit(...args)
              })
            }
            const unrelatedNotice = scenario.includes('unrelated label notice')
            if (scenario.includes('notice commits before retirement')) {
              const commit = state.commit.bind(state)
              let inserted = false
              jest.spyOn(state, 'commit').mockImplementation(async (...args) => {
                const preparing = args[1].some(
                  ({ key, payload }) =>
                    key.startsWith('scale-set/') &&
                    payload &&
                    typeof payload === 'object' &&
                    !Array.isArray(payload) &&
                    payload.retiring === true,
                )
                if (preparing && !inserted) {
                  inserted = true
                  if (scenario.includes('scanned notice')) {
                    const scans = state.scans()
                    host.scan = async (claim) => ({
                      queued: async () => [
                        {
                          repository: 21,
                          run: 31,
                          job: 902,
                          status: 'queued',
                          runner: null,
                          labels: fixture.labels,
                        },
                      ],
                      publish: (jobs) => scans.publish(claim, jobs, fixture.labels),
                      close: async () => {},
                    })
                    await scans.synchronize(args[0], 'app', scope.binding, [scope])
                    await until(async () => (await state.read(['notice/1/902'])).length === 1)
                  } else if (unrelatedNotice) {
                    fixture.backgroundLabel = 'boxlite-1vcpu-1gbmem-10gbdisk'
                    expect(await receive(signedJob(902, 'queued', [fixture.backgroundLabel]))).toBe('stored')
                  } else expect(await receive(job(902))).toBe('stored')
                }
                return commit(...args)
              })
            }
            let releaseSnapshot: (() => void) | undefined
            let pauseSnapshot = false
            let firstIntent = false
            const pendingTakeover = scenario.includes('before confirming the inbox')
            const staleSnapshot = scenario.includes('stale inbox snapshot')
            const assignedDuringRead = scenario.includes('during the fresh inbox read')
            if (pendingTakeover || staleSnapshot || assignedDuringRead) {
              const recover = state.recover.bind(state)
              jest.spyOn(state, 'recover').mockImplementation(async (...args) => {
                const rows = await recover(...args)
                if (
                  (pauseSnapshot || (assignedDuringRead && firstIntent)) &&
                  !releaseSnapshot &&
                  args[2]?.includes('notice/')
                ) {
                  await new Promise<void>((resolve) => {
                    releaseSnapshot = resolve
                  })
                }
                return rows
              })
              const commit = state.commit.bind(state)
              jest.spyOn(state, 'commit').mockImplementation(async (...args) => {
                const result = await commit(...args)
                const intent = result.some(
                  ({ key, payload }) =>
                    key.startsWith('scale-set/') &&
                    payload &&
                    typeof payload === 'object' &&
                    !Array.isArray(payload) &&
                    payload.retiring === true,
                )
                if (intent && !firstIntent) {
                  firstIntent = true
                  if (pendingTakeover) await reply
                }
                return result
              })
            }
            let releasePage: (() => void) | undefined
            let pagePaused = false
            if (scenario.includes('unrelated repository notice')) {
              const commit = state.commit.bind(state)
              let preparing = false,
                prepared = false
              jest.spyOn(state, 'commit').mockImplementation(async (...args) => {
                const intent = args[1].some(
                  ({ key, payload }) =>
                    key.startsWith('scale-set/') &&
                    payload &&
                    typeof payload === 'object' &&
                    !Array.isArray(payload) &&
                    payload.retiring === true,
                )
                if (intent) preparing = true
                const result = await commit(...args)
                if (intent) prepared = true
                return result
              })
              onNoticePage = async (prefix) => {
                if (pagePaused || !((preparing && prefix === 'notice/1/') || (prepared && prefix === 'notice/'))) return
                pagePaused = true
                await new Promise<void>((resolve) => {
                  releasePage = resolve
                })
              }
            }
            let firstOwner: (() => Promise<void>) | undefined
            try {
              stop = start(false)
              const first = job(901)
              expect(await receive(first)).toBe('stored')
              expect(await receive(first)).toBe('duplicate')
              await until(() => fixture.pollCapacities.length > 0)
              await registration()
              const observed = jest.spyOn(ScaleSetController.prototype, 'observe')
              try {
                await receive(job(901, 'completed'))
                await until(() => observed.mock.calls.some(([notices]) => notices.length === 0))
              } finally {
                observed.mockRestore()
              }
              fixture.idle()
              await until(
                () => fixture.pollCapacities.length > 1 || fixture.requests.some((r) => r.includes('/sessions/')),
              )
              expect(fixture.pollCapacities).toEqual([2, 0])
              if (scenario.includes('interrupts its drain') || scenario.includes('returns a job offer')) {
                if (scenario.includes('interrupts its drain')) {
                  await receive(job(902))
                  await until(() => fixture.pollCapacities.length > 2)
                  expect(fixture.pollCapacities.at(-1)).toBe(2)
                }
                fixture.publish(1, 0, [902])
                await until(() => fixture.acknowledged.includes(1))
                expect(fixture.acquired).toEqual([[902]])
                expect(deleting).toBe(false)
                return
              }
              if (scenario.includes('notice commits before retirement')) {
                fixture.idle()
                await until(() => deleting || fixture.pollCapacities.length > 2)
                expect(deleting).toBe(unrelatedNotice)
                expect(await state.read(['notice/1/902'])).toHaveLength(1)
                if (unrelatedNotice) {
                  release()
                  await until(async () => (await registration()).set === null)
                } else expect(await registration()).toMatchObject({ set: 9 })
                return
              }
              if (scenario.includes('first seen on the final inspection')) {
                fixture.target = 1
                for (let i = 0; i < 4; i++) {
                  const polls = fixture.pollCapacities.length
                  fixture.idle()
                  await until(() => fixture.pollCapacities.length > polls)
                }
                expect((await registration()).assigned).toBe(1)
                await until(() => delivered.size === 1)
                expect(deleting).toBe(false)
                return
              }
              if (exchangeTakeover) {
                const attempt = jest.spyOn(ActionsScaleSets.prototype, 'deleteSetIfIdle')
                try {
                  fixture.idle()
                  // Hand off between inbox checks so only the final lease check can stop the DELETE.
                  await until(() => atLastCheck && !!listener?.['wake'], nextTurn)
                  const successor = new ListenerState(database, 'test', 2)
                  expect(await successor.activate()).toBe(true)
                  expect(await successor.acquire(randomUUID(), 30_000)).toBeDefined()
                  release()
                  const [outcome] = await Promise.allSettled([attempt.mock.results[0].value])
                  expect(deleting).toBe(false)
                  expect(outcome).toMatchObject({ status: 'rejected', reason: expect.any(LeaseLost) })
                  expect(await registration()).toMatchObject({ set: 9, retiring: true })
                } finally {
                  attempt.mockRestore()
                }
                return
              }
              if (scenario.includes('matching notice arrives during')) {
                const seen = jest.spyOn(ScaleSetController.prototype, 'observe')
                try {
                  fixture.idle()
                  await until(() => atLastCheck)
                  await receive(job(902))
                  await until(() =>
                    seen.mock.calls.some(([rows]) => rows.some(({ row }) => row.key === 'notice/1/902')),
                  )
                  release()
                  await until(() => deleting || fixture.pollCapacities.length > 2)
                  expect(deleting).toBe(false)
                  expect((await registration()).set).toBe(9)
                  expect(fixture.pollCapacities.at(-1)).toBe(2)
                } finally {
                  seen.mockRestore()
                }
                return
              }
              if (assignedDuringRead) {
                fixture.idle()
                await until(() => releaseSnapshot !== undefined)
                fixture.target = 1
                releaseSnapshot?.()
                await until(async () => deleting || (await registration()).assigned === 1)
                expect(deleting).toBe(false)
                expect((await registration()).assigned).toBe(1)
                await until(() => delivered.size === 1)
                return
              }
              if (pendingTakeover || staleSnapshot) {
                if (staleSnapshot) {
                  pauseSnapshot = true
                  await until(() => releaseSnapshot !== undefined)
                  // This read has already taken its snapshot. Begin retirement with a newer durable notice.
                  await receive(job(902))
                }
                fixture.idle()
                await until(() => firstIntent || deleting || fixture.pollCapacities.length > 2)
                if (pendingTakeover) {
                  await receive(job(902))
                  firstOwner = stop
                  stop = start(false)
                } else releaseSnapshot?.()
                await until(() => deleting || fixture.pollCapacities.length >= 3)
                expect(deleting).toBe(false)
                expect(fixture.pollCapacities.at(-1)).toBe(2)
                expect(fixture.registrations).toHaveLength(1)
                release()
                return
              }
              if (scenario.includes('unrelated repository notice') && pg) {
                fixture.idle()
                await until(() => pagePaused)
                const publisher = new ListenerState(
                  new PostgresStateDatabase({
                    transaction: (isolation, run) =>
                      pg.transaction(isolation, async (tx) => {
                        await tx.query("SET LOCAL lock_timeout='750ms'")
                        return run(tx)
                      }),
                  }),
                  'test',
                )
                try {
                  // Use the same label on a repository outside this scope, on another connection.
                  await publisher.ingress('1/55', (tx) =>
                    tx.write([
                      {
                        key: 'notice/1/955',
                        expected: null,
                        payload: {
                          installationId: 1,
                          accountId: 7,
                          repositoryId: 55,
                          labels: ['boxlite'],
                          job: { id: 955, runId: 31 },
                        },
                      },
                    ]),
                  )
                  expect(await publisher.read(['notice/1/955'])).toHaveLength(1)
                } finally {
                  releasePage?.()
                }
                await until(() => deleting)
                release()
                return
              }
              if (scenario.includes('when a label waits') || scenario.includes('incomplete service')) {
                const seen = jest.spyOn(ScaleSetController.prototype, 'observe')
                const timers = jest.spyOn(globalThis, 'setTimeout')
                try {
                  if (scenario.includes('when a label waits')) {
                    for (let disk = 1; disk <= 64; disk++)
                      await receive(signedJob(1500 + disk, 'queued', [`boxlite-1vcpu-1gbmem-${disk}gbdisk`]))
                    await until(() => seen.mock.calls.some(([rows]) => rows.length === 64))
                  } else fixture.acquiredCount = undefined
                  const closed = () => fixture.requests.some((r) => r.startsWith('DELETE ' + oldPath + '/sessions/'))
                  fixture.idle()
                  await until(() => closed() || fixture.pollCapacities.length > 2)
                  if (scenario.includes('with an available job')) {
                    expect(fixture.pollCapacities).toEqual([2, 0, 2])
                    fixture.idle()
                    await until(() => fixture.sessions.length === 65 && peer.pollCapacities.length === 1)
                    expect(closed()).toBe(true)
                    // Let a different label yield. No webhook wakes the original set.
                    peer.idle()
                    await until(() => fixture.pollCapacities.length > 3 || peer.pollCapacities.length > 1)
                    expect(fixture.pollCapacities).toEqual([2, 0, 2, 2])
                    if (scenario.includes('after a zero count')) {
                      fixture.idle()
                      await until(() => peer.pollCapacities.length === 2)
                      peer.idle()
                      await until(() => fixture.pollCapacities.length > 4 || peer.pollCapacities.length > 2)
                      expect(fixture.pollCapacities).toHaveLength(4)
                      expect(peer.pollCapacities).toHaveLength(3)
                      return
                    }
                    fixture.publish(1, 0, [905])
                    await until(() => fixture.acknowledged.includes(1))
                    expect(fixture.acquired).toEqual([[905]])
                    expect(deleting).toBe(false)
                    return
                  }
                  expect({ closed: closed(), capacities: fixture.pollCapacities }).toEqual({
                    closed: true,
                    capacities: [2, 0],
                  })
                  expect(deleting).toBe(false)
                  expect(await registration()).toMatchObject({ set: 9 })
                  if (scenario.includes('when a label waits')) await until(() => fixture.sessions.length === 65)
                  else {
                    const index = timers.mock.calls.findIndex(
                      ([, ms]) => typeof ms === 'number' && ms >= 49000 && ms <= 50000,
                    )
                    const retry = timers.mock.calls[index]?.[0]
                    if (!retry) throw Error('Expected the idle retry deadline to be armed')
                    clearTimeout(timers.mock.results[index].value)
                    const clock = jest.spyOn(Date, 'now').mockReturnValue(Date.now() + 51000)
                    try {
                      retry()
                    } finally {
                      clock.mockRestore()
                    }
                    if (slowClose) {
                      expect(fixture.sessions).toHaveLength(1)
                      fixture.acquiredCount = 0
                      release()
                    }
                    await until(() => fixture.pollCapacities.length === 3)
                    expect(fixture.pollCapacities.at(-1)).toBe(2)
                    expect(fixture.registrations).toHaveLength(1)
                    if (slowClose) {
                      fixture.idle()
                      await until(() => fixture.pollCapacities.at(-1) === 0)
                      fixture.idle()
                      await until(async () => (await registration()).set === null)
                      expect(fixture.sessions).toHaveLength(2)
                      expect(fixture.pollCapacities).toEqual([2, 0, 2, 0])
                    }
                  }
                } finally {
                  timers.mockRestore()
                  seen.mockRestore()
                }
                return
              }
              if (ownReservation) {
                fixture.acquiredCount = undefined
                fixture.idle()
                const closed = () =>
                  fixture.requests.some((request) => request.startsWith('DELETE ' + oldPath + '/sessions/'))
                await until(() => closed() || fixture.pollCapacities.length > 2)
                expect(reservedSet).toBe(9)
                expect(closed()).toBe(false)
                expect(fixture.pollCapacities[2]).toBeGreaterThan(0)
                return
              }
              if (scenario.includes('with an available job')) {
                fixture.idle()
                const closed = () =>
                  fixture.requests.some((request) => request.startsWith('DELETE ' + oldPath + '/sessions/'))
                await until(() => closed() || fixture.pollCapacities.length > 2)
                expect(fixture.pollCapacities).toEqual([2, 0, 2])
                expect(closed()).toBe(false)
                expect((await registration()).assigned).toBe(0)
                fixture.publish(1, 0, [905])
                await until(() => fixture.acknowledged.includes(1))
                expect(fixture.acquired).toEqual([[905]])
                return
              }
              if (scenario.includes('counter is missing')) {
                fixture.acquiredCount = undefined
                fixture.idle()
                await until(() => fixture.requests.some((r) => r.startsWith('DELETE ' + oldPath + '/sessions/')))
                expect(deleting).toBe(false)
                expect(fixture.definition?.id).toBe(9)
                await receive(job(902))
                await until(() => fixture.pollCapacities.length === 3)
                expect(fixture.pollCapacities).toEqual([2, 0, 2])
                expect(fixture.registrations).toHaveLength(1)
                return
              }
              fixture.idle()
              if (scenario.includes('identity changes') || reserveDuringRead) {
                await until(() => fixture.pollCapacities.length > 2 || errors.length > 0)
                expect(deleting).toBe(false)
                expect(fixture.definition?.id).toBe(9)
                if (reserveDuringRead) expect(reservedSet).toBe(9)
                return
              }
              if (peerClaimsSlot) {
                await until(() => deleting || errors.length > 0)
                expect(errors).toEqual([])
                expect(deleting).toBe(true)
                expect(reservedSet).toBe(8)
                release()
                await until(async () => (await registration()).set === null)
                await receive(job(902))
                await until(() => fixture.sessions.length === 2)
                expect(fixture.registrations[1]).toEqual({ ...fixture.registrations[0], id: 10 })
                return
              }
              await until(() => deleting)
              expect(await registration()).toMatchObject({ set: 9, retiring: true })
              if (parked) {
                release()
                await until(async () => (await registration())?.set === null)
                expect(fixture.registrations).toHaveLength(1)
              }
              if (knownOnTakeover) {
                const recoveringPeer = scenario.includes('during peer recovery')
                if (recoveringPeer) {
                  if (!policyOwner) throw Error('Expected the retiring owner')
                  const [scopeRow] = await state.scan(policyOwner, { prefix: 'scope/' })
                  fixture.backgroundLabel = 'boxlite-1vcpu-1gbmem-10gbdisk'
                  const slot = await journal.reserve(
                    policyOwner,
                    scopeRow.key,
                    null,
                    { limits: [{ maximum: 2, domain: 'organization' }], checks: [] },
                    { labels: [fixture.backgroundLabel], scaleSet: 8 },
                  )
                  expect(slot?.value.supply?.scaleSet).toBe(8)
                }
                expect(await receive(job(904))).toBe('stored')
                release()
                await stop()
                const workers = journal.workers
                const reads = jest.spyOn(ExecutionJournal.prototype, 'workers')
                let resumeRecovery: (() => void) | undefined
                if (recoveringPeer)
                  reads.mockImplementationOnce(async function (this: ExecutionJournal, ...args) {
                    await new Promise<void>((resolve) => {
                      resumeRecovery = resolve
                    })
                    return workers.apply(this, args)
                  })
                try {
                  stop = start(false)
                  await until(() => fixture.pollCapacities.length >= 3 && (!recoveringPeer || !!resumeRecovery))
                  if (fixture.pollCapacities.at(-1) === 0) fixture.idle()
                  const capacity = recoveringPeer ? 1 : 2
                  const removed = () => fixture.requests.includes('DELETE ' + oldPath)
                  await until(() => removed() || fixture.pollCapacities.at(-1) === capacity)
                  expect(fixture.requests).not.toContain('DELETE ' + oldPath)
                  expect(fixture.pollCapacities).toEqual([2, 0, capacity])
                  expect(await registration()).toMatchObject({ set: 9, retiring: false })
                  fixture.publish(1, 0, [904])
                  await until(() => fixture.acknowledged.includes(1))
                  expect(fixture.acquired).toEqual([[904]])
                } finally {
                  resumeRecovery?.()
                  reads.mockRestore()
                }
                return
              }
              if (wakeRecovered) {
                release()
                await stop()
                stop = start(false)
                await until(() => fixture.pollCapacities.length >= 3)
                expect(fixture.pollCapacities.at(-1)).toBe(0)
                const poll = fetch.mock.calls
                  .filter(([url, opts]) => String(url) === fixture.queue && (opts?.method ?? 'GET') === 'GET')
                  .at(-1)
                const signal = poll?.[1]?.signal
                const seen = jest.spyOn(ScaleSetController.prototype, 'observe')
                try {
                  expect(await receive(job(902))).toBe('stored')
                  await until(() =>
                    seen.mock.calls.some(([rows]) => rows.some(({ row }) => row.key === 'notice/1/902')),
                  )
                  expect(signal?.aborted).toBe(true)
                  await until(() => fixture.pollCapacities.at(-1) === 2)
                } finally {
                  seen.mockRestore()
                }
                return
              }
              const notices = ['notice/1/902', 'notice/1/903']
              const queuePair = async () => {
                expect(await Promise.all([receive(job(902)), receive(job(903))])).toEqual(['stored', 'stored'])
                expect((await state.read(notices)).map((row) => row.key).sort()).toEqual(notices)
              }
              if (!redrain) await queuePair()
              let previousErrors = errors.length
              if (delayedDelete || lost || uncertain || unknown || late || redrain) {
                firstOwner = stop
                if (!late) {
                  release()
                  await firstOwner()
                  firstOwner = undefined
                }
                previousErrors = errors.length
                stop = start(false)
              } else release()
              if (unknown) {
                await until(
                  async () =>
                    uncertainReads > 0 && (errors.length > previousErrors || (await registration()).set !== 9),
                )
                expect(await registration()).toMatchObject({ set: 9, retiring: true })
                expect(fixture.registrations).toHaveLength(1)
                return
              }
              await until(() => fixture.sessions.length === 2)
              if (delayedDelete) {
                await until(async () => (await registration()).retiring === false)
                expect((await registration()).set).toBe(9)
                expect(
                  (await fixture.fetch(fixture.service + '/_apis/runtime/runnerscalesets/9', { method: 'DELETE' }))
                    .status,
                ).toBe(204)
                fixture.rejectNextPoll = true
                fixture.idle()
                await until(() => fixture.registrations.length === 2)
                expect(fixture.registrations[1].name).toBe(fixture.registrations[0].name)
                return
              }
              if (redrain) {
                await until(() => fixture.pollCapacities.length > 2)
                expect(fixture.pollCapacities.at(-1)).toBe(0)
                expect(fixture.registrations).toHaveLength(1)
                fixture.idle()
                await until(async () => (await registration()).set === null)
                await queuePair()
                await until(() => fixture.sessions.length === 3)
              }
              if (uncertain) {
                await until(async () => (await registration())?.assigned === 1)
                expect(await registration()).toMatchObject({ set: 9, retiring: false })
                expect(fixture.registrations).toHaveLength(1)
                return
              }
              expect(fixture.registrations).toHaveLength(2)
              expect(fixture.registrations[1]).toEqual({ ...fixture.registrations[0], id: 10 })
              fixture.publish(1, 0, [902, 903])
              await until(() => fixture.acknowledged.includes(1))
              if (late) {
                if (!firstOwner) throw Error('Expected the original owner to be waiting for its DELETE reply')
                release()
                await firstOwner()
                firstOwner = undefined
              }
              expect(await registration()).toMatchObject({ set: 10, message: 1, session: fixture.sessions.at(-1) })
              expect((await state.read(notices)).map((row) => row.key).sort()).toEqual(notices)
              expect(fixture.acquired).toEqual([[902, 903]])
              expect(await journal.used(scope.organization)).toBe(2)
            } finally {
              releaseSnapshot?.()
              releasePage?.()
              release()
              await firstOwner?.()
            }
            return
          }
          if (scenario === 'rejects conflicting persisted request identities on restore') {
            const owner = (await state.acquire(randomUUID(), 30000))!
            const key = await journal.define(owner, scope)
            const setName = 'boxlite-' + randomUUID().replaceAll('-', '')
            await state.commit(owner, [
              {
                key: 'scale-set/' + key.slice(6) + '/boxlite',
                expected: null,
                payload: {
                  name: setName,
                  set: 9,
                  assigned: 0,
                  held: 2,
                  message: null,
                  session: null,
                  pending: [
                    { id: '123', phase: 'requested' },
                    { id: '123', phase: 'accepted' },
                  ],
                },
              },
            ])
            const controller = new ScaleSetController(
              state,
              owner,
              decodeScope(scope),
              ['boxlite'],
              journal,
              new ScaleSetWork(),
              {
                service: new ActionsScaleSets('https://github.com/owner/repo', async () => 'local-token'),
                authority: async () => new Set(['repo']),
                creationReady: () => true,
                charged: () => 0,
                releaseSupply: () => {},
                policy: async () => ({ limits: [] }),
                report: jest.fn(),
                wake: jest.fn(),
              },
              new AbortController().signal,
            )
            stop = () => controller.close()
            await expect(ScaleSetController.recover(state, owner)).rejects.toBeInstanceOf(StateCorrupt)
            expect(fixture.requests).toEqual([])
            return
          }
          if (pagedRestore) {
            // Persist the previous deployment's registrations before the new listener scans for work.
            const previous = new ListenerState(database, 'test')
            const owner = (await previous.acquire(randomUUID(), 30_000))!
            const key = await new ExecutionJournal(previous).define(owner, scope)
            const labels = Array.from({ length: 101 }, (_, index) => 'boxlite-1vcpu-1gbmem-' + (index + 1) + 'gbdisk')
            const recoveryLabel = [...labels].sort().at(-1)!
            const recovering = scenario === 'recovers an occupied label past a full page of sleeping registrations'
            const rows = labels.map((label, index) => ({
              key: 'scale-set/' + key.slice(6) + '/' + label,
              expected: null,
              payload: {
                name: 'boxlite-' + randomUUID().replaceAll('-', ''),
                set: idlePage ? 9 + index : null,
                assigned: 0,
                held: recovering && label === recoveryLabel ? 1 : 0,
                pending: recovering && label === recoveryLabel ? [{ id: '123', phase: 'verify' }] : [],
                message: null,
                session: null,
              },
            }))
            if (idlePage) {
              for (const [index, row] of rows.entries()) {
                fixture.register({
                  id: 9 + index,
                  name: row.payload.name,
                  labels: [{ name: labels[index], type: 'System' }],
                  runnerGroupId: 1,
                })
              }
            }
            await previous.commit(owner, rows.slice(0, 100))
            await previous.commit(owner, rows.slice(100))
            if (recovering) {
              expect(await ScaleSetController.recover(previous, owner)).toEqual(
                new Map([[key, { active: [recoveryLabel], idle: [] }]]),
              )
            }
            expect(await state.activate()).toBe(true)
            if (idlePage) {
              stop = start(false)
              await until(() => fixture.pollCapacities.length >= 63)
              await seedNotice(999, recoveryLabel)
              await until(() => fixture.pollCapacities.length >= 64)
              const last = 9 + labels.indexOf(recoveryLabel)
              expect(fixture.requests.filter((call) => call.endsWith('/sessions')).at(-1)).toBe(
                'POST /tenant/_apis/runtime/runnerscalesets/' + last + '/sessions',
              )
              expect(fixture.sessions).toHaveLength(64)
              expect(fixture.registrations).toHaveLength(labels.length)
              return
            }
            if (recovering) {
              stop = start(false)
              await until(() => fixture.requests.includes('GET /messages'))
              expect(
                observe.mock.calls
                  .filter(([event]) => event.event === 'ci-scale-set-session-opened')
                  .map(([event]) => event.label),
              ).toEqual([recoveryLabel])
              return
            }
            for (const [index, label] of labels.entries()) await seedNotice(1000 + index, label)
            for (let i = 0; i < 64; i++) fixture.idle()
            stop = start()
            const opened = () =>
              new Set(
                observe.mock.calls
                  .map(([event]) => event)
                  .filter((event) => event.event === 'ci-scale-set-session-opened')
                  .map((event) => event.label),
              )
            await until(() => opened().size === labels.length + 1)
            expect(opened()).toEqual(new Set(['boxlite', ...labels]))
            return
          }
          if (scenario === 'returns an undispatched reservation for a deleted set') {
            const owner = (await state.acquire(randomUUID(), 600))!
            const originalScope = await journal.define(owner, scope)
            await state.commit(owner, [
              {
                key: 'scale-set/' + originalScope.slice(6) + '/boxlite',
                expected: null,
                payload: {
                  name: 'boxlite-' + 'a'.repeat(32),
                  set: 8,
                  assigned: 1,
                  held: 0,
                  pending: [],
                  message: null,
                  session: null,
                },
              },
            ])
            const reservation = await journal.reserve(
              owner,
              originalScope,
              null,
              { limits: [{ domain: 'organization', maximum: 2 }] },
              { labels: ['boxlite'], scaleSet: 8 },
            )
            expect(reservation).toBeDefined()
            stop = start()
            await until(() => fixture.requests.includes('GET /tenant/_apis/runtime/runnerscalesets/8'))
            await until(async () => (await journal.used('tenant')) === 0)
            expect(workers.create).not.toHaveBeenCalled()
            await until(() => fixture.sessions.length === 1)
            expect(fixture.definition?.id).toBe(9)
            return
          }
          if (scanOnly) {
            const former = (await state.acquire(randomUUID(), 600))!,
              scans = state.scans()
            await scans.synchronize(former, 'personal-token', scope.binding, [scope])
            jest.mocked(host.scan).mockImplementation(async (claim) => ({
              queued: async () => [
                { repository: 21, job: 55, run: 33, status: 'queued', labels: fixture.labels, runner: null },
              ],
              publish: (jobs) => scans.publish(claim, jobs, ['boxlite']),
              close: async () => {},
            }))
          }
          if (scenario === 'retries an offline assignment after a statless cancellation releases the other candidate') {
            let reject!: () => void
            const outcome = new Promise<void>((resolve) => {
              reject = resolve
            })
            jest.mocked(workers.create).mockImplementationOnce(async ({ name }) => {
              const row = await journal.allocation(policyOwner!, 'worker/' + name.slice(7))
              await outcome
              throw new ConfirmedWorkerCreationRejected(row!.value.effect!.id, 'before-persistence', 503)
            })
            fetch.mockImplementation(async (input, opts = {}) => {
              if (new URL(String(input)).pathname === '/messages' && fixture.acknowledged.includes(3))
                return new Response(null, { status: 429, headers: { 'retry-after': '60' } })
              return fixture.fetch(input, opts)
            })
            try {
              stop = start()
              await until(() => fixture.sessions.length === 1)
              fixture.publish(1, 0, [123, 124])
              await until(() => fixture.acknowledged.includes(1))
              fixture.publish(2, 1, [], [{ messageType: 'JobAssigned', runnerRequestId: 123 }])
              await until(() => jest.mocked(workers.create).mock.calls.length === 1)
              fixture.publish(3, undefined, [], [{ messageType: 'JobCompleted', runnerRequestId: 124 }])
              await until(() =>
                report.mock.calls.some(
                  ([error, operation]) =>
                    operation === 'scale-set-session' && error instanceof GitHubRequestError && error.status === 429,
                ),
              )
              expect(await journal.used(scope.organization)).toBe(1)
              reject()
              await until(() => delivered.size === 1)
              expect(workers.create).toHaveBeenCalledTimes(2)
              expect(fixture.sessions).toHaveLength(1)
            } finally {
              reject()
            }
            return
          }
          if (
            scenario === 'retries a confirmed create rejection after the offline target has left planning' ||
            scenario === 'honors a newer zero before a delayed create rejection'
          ) {
            const cancel = scenario === 'honors a newer zero before a delayed create rejection'
            fixture.target = 1
            let pollFailed = false
            let idle = false
            let sawZero = false
            let eligibleAt = Infinity
            let nextAssigned: number[] | undefined
            const targets = ScaleSetController.prototype.targets
            const reads = jest.spyOn(ScaleSetController.prototype, 'targets').mockImplementation(function (
              this: ScaleSetController,
            ) {
              const result = targets.call(this)
              if (Date.now() >= eligibleAt) nextAssigned = result.map((target) => target.assigned)
              if (pollFailed && result.length === 0) idle = true
              if (fixture.sessions.length > 1 && result.some((target) => target.assigned === 0)) sawZero = true
              return result
            })
            fetch.mockImplementation(async (input, opts = {}) => {
              if (new URL(String(input)).pathname === '/messages' && !pollFailed) {
                pollFailed = true
                return cancel
                  ? new Response(null, { status: 503 })
                  : new Response(null, { status: 429, headers: { 'retry-after': '60' } })
              }
              return fixture.fetch(input, opts)
            })
            jest.mocked(workers.create).mockImplementationOnce(async ({ name }) => {
              const row = await journal.allocation(policyOwner!, 'worker/' + name.slice(7))
              fixture.target = 0
              await until(() => (cancel ? sawZero : idle))
              throw new ConfirmedWorkerCreationRejected(row!.value.effect!.id, 'before-persistence', 503)
            })
            try {
              stop = start()
              await until(() => observe.mock.calls.some(([event]) => event.event === 'ci-worker-create-rejected'))
              if (cancel) {
                eligibleAt = Date.now() + 1100
                await until(() => nextAssigned !== undefined)
                expect(nextAssigned).not.toContain(1)
                expect(workers.create).toHaveBeenCalledTimes(1)
                expect(await journal.used(scope.organization)).toBe(0)
              } else {
                await until(() => delivered.size === 1)
                expect(workers.create).toHaveBeenCalledTimes(2)
                expect(fixture.sessions).toHaveLength(1)
              }
            } finally {
              reads.mockRestore()
            }
            return
          }
          fixture.rejectNextPoll = scenario === 'traces a failed poll with its scale set and HTTP status'
          if (
            scenario === 'starts confirmed jobs when the planner first reads after the poll fails' ||
            scenario === 'cancels disconnected reservations when GitHub confirms zero before dispatch'
          ) {
            const cancel = scenario === 'cancels disconnected reservations when GitHub confirms zero before dispatch'
            const deferredWorkers = new Set<string>()
            let zeroVisible = false
            const enqueue = WorkQueue.prototype.enqueue
            const dispatch = jest.spyOn(WorkQueue.prototype, 'enqueue').mockImplementation(function (
              this: WorkQueue,
              key,
              revision,
              run,
            ) {
              if (key.startsWith('worker/') && !deferredWorkers.has(key)) {
                deferredWorkers.add(key)
                if (!cancel) return false
                return enqueue.call(this, key, revision, async (wait) => {
                  await until(() => zeroVisible)
                  return run(wait)
                })
              }
              return enqueue.call(this, key, revision, run)
            })
            fixture.target = 2
            let firstRead = false
            let pollFailed = false
            const targets = ScaleSetController.prototype.targets
            const reads = jest.spyOn(ScaleSetController.prototype, 'targets').mockImplementation(function (
              this: ScaleSetController,
            ) {
              const result = targets.call(this)
              firstRead = true
              if (fixture.sessions.length > 1 && result.some((target) => target.assigned === 0)) zeroVisible = true
              return result
            })
            const recover = journal.activeScopes
            let firstCycle = true
            const cycles = jest.spyOn(ExecutionJournal.prototype, 'activeScopes').mockImplementation(async function (
              this: ExecutionJournal,
              ...args
            ) {
              if (!firstCycle) await until(() => pollFailed)
              firstCycle = false
              return recover.apply(this, args)
            })
            fetch.mockImplementation(async (input, opts = {}) => {
              const path = new URL(String(input)).pathname
              if (path.endsWith('/9/sessions') && opts.method === 'POST') await until(() => firstRead)
              if (path === '/messages' && !pollFailed)
                return cancel
                  ? new Response(null, { status: 503 })
                  : new Response(null, { status: 429, headers: { 'retry-after': '60' } })
              return fixture.fetch(input, opts)
            })
            report.mockImplementation((_error, _operation, context) => {
              if (context?.stage === 'poll') pollFailed = true
            })
            try {
              stop = start()
              await until(() => pollFailed)
              if (cancel) {
                await until(() => deferredWorkers.size > 0)
                expect(await journal.used(scope.organization)).toBe(2)
                fixture.target = 0
                await until(async () => zeroVisible && (await journal.used(scope.organization)) === 0)
                expect(observe).not.toHaveBeenCalledWith(expect.objectContaining({ event: 'ci-worker-box-known' }))
                expect(delivered.size).toBe(0)
              } else {
                await until(() => delivered.size === 2)
                expect(fixture.sessions).toHaveLength(1)
                expect(await journal.used(scope.organization)).toBe(2)
                expect(deferredWorkers.size).toBe(2)
              }
            } finally {
              pollFailed = true
              zeroVisible = true
              dispatch.mockRestore()
              reads.mockRestore()
              cycles.mockRestore()
            }
            return
          }
          stop = start()
          if (fixture.discoverCustom && !scanOnly) {
            expect(fixture.defaultSet).toBeUndefined()
            expect(fixture.definition).toBeUndefined()
            const webhook = signedJob(51, 'queued', fixture.labels)
            expect(await receive(webhook)).toBe('stored')
          }
          await until(() => fixture.sessions.length > 0)
          if (fixture.discoverCustom) expect(fixture.defaultSet).toBeUndefined()
          if (scanOnly) expect(host.scan).toHaveBeenCalledTimes(1)
          if (scenario === 'traces a failed poll with its scale set and HTTP status') {
            await until(() => fixture.sessions.length === 2)
            expect(report).toHaveBeenCalledWith(
              expect.any(Error),
              'scale-set-session',
              expect.objectContaining({
                stage: 'poll',
                scaleSet: 9,
                label: 'boxlite',
                scope: scopeKey(decodeScope(scope)),
                httpStatus: 503,
              }),
            )
            expect(JSON.stringify(report.mock.calls)).not.toContain('private response body')
            return
          }
          if (pg) {
            await until(() => fixture.requests.includes('GET /messages'))
            const [{ cutoff }] = await pg.query('SELECT clock_timestamp() AS cutoff')
            // Ordinary listener ticks continue short transactions while the HTTP poll is outstanding.
            await delay(120)
            const connections = await pg.query(
              'SELECT count(*)::int AS waiting FROM pg_stat_activity WHERE application_name=$1 AND xact_start <= $2::timestamptz',
              [schema, cutoff],
            )
            expect(connections[0].waiting).toBe(0)
          }
          if (
            scenario === 'rechecks shrinking quota after a long poll' ||
            scenario === 'leaves the remaining quota for already assigned demand'
          ) {
            await until(() => fixture.requests.includes('GET /messages'))
            maximum = scenario.startsWith('leaves') ? 1 : 0
            fixture.publish(0, maximum, [123])
            await until(() => fixture.acknowledged.includes(0))
            expect(fixture.acquired).toEqual([])
            expect(observe).toHaveBeenCalledWith(
              expect.objectContaining({ event: 'ci-scale-set-message-received', offered: 1 }),
            )
            expect(observe).not.toHaveBeenCalledWith(
              expect.objectContaining({ event: 'ci-scale-set-first-reservation' }),
            )
            if (maximum) await until(() => (workers.deliverJit as jest.Mock).mock.calls.length === 1)
            else expect(workers.create).not.toHaveBeenCalled()
            return
          }
          if (scenario === 'reuses a held slot after cancellation between statistics samples') {
            maximum = 1
            await until(() => fixture.requests.includes('GET /messages'))
            fixture.publish(0, 0, [123])
            await until(() => fixture.acknowledged.includes(0))
            expect(fixture.acquired).toEqual([[123]])
            fixture.publish(
              1,
              0,
              [],
              [
                { messageType: 'JobAssigned', runnerRequestId: 123 },
                { messageType: 'JobCompleted', runnerRequestId: 123, runnerId: 0, runnerName: '', result: 'canceled' },
              ],
            )
            await until(() => fixture.acknowledged.includes(1))
            for (const message of [2, 3, 4]) {
              fixture.publish(message, 0, [124])
              await until(() => fixture.acknowledged.includes(message))
              if (fixture.acquired.some((ids) => ids.includes(124))) break
            }
            expect(fixture.acquired).toEqual([[123], [124]])
            return
          }
          if (
            scenario === 'subtracts assigned jobs from acquired holds on an idle poll' ||
            scenario === 'subtracts assigned jobs from acquired holds on reconnect'
          ) {
            fixture.publish(1, 0, [11, 12])
            await until(() => fixture.acknowledged.includes(1))
            fixture.publish(2, 1, [], [{ messageType: 'JobAssigned', runnerRequestId: 11 }])
            await until(() => fixture.acknowledged.includes(2) && delivered.size === 1)
            const polls = () => fixture.requests.filter((request) => request === 'GET /messages').length
            fixture.acquiredCount = 2
            await fixture.completeIdlePoll(until)
            expect(await journal.used('tenant')).toBe(2)
            fixture.acquiredCount = 1
            if (scenario === 'subtracts assigned jobs from acquired holds on reconnect') {
              await stop()
              const before = polls()
              fixture.initialAcquired = 1
              stop = start()
              await until(() => polls() > before)
            } else await fixture.completeIdlePoll(until)
            expect(await journal.used('tenant')).toBe(1)
            expect(fixture.acquired).toEqual([[11, 12]])
            expect(delivered.size).toBe(1)
            return
          }
          if (scenario === 'releases an accepted hold after a missed lifecycle event on the same session') {
            maximum = 1
            fixture.acquiredCount = 1
            fixture.publish(1, 0, [123])
            await until(() => fixture.acknowledged.includes(1))
            expect(await journal.used('tenant')).toBe(1)
            fixture.acquiredCount = 0
            fixture.idle()
            await until(async () => (await journal.used('tenant')) === 0)
            expect(fixture.sessions).toHaveLength(1)
            return
          }
          if (scenario.startsWith('refreshes the acquire token')) {
            maximum = 1
            await until(() => fixture.requests.includes('GET /messages'))
            const [open] = await state.commit(policyOwner!, [
              { key: 'test/acquire-policy', expected: null, payload: { maximum } },
            ])
            policyChecks = [open]
            if (scenario.includes('redelivery')) {
              fixture.loseBeforeAcquire = true
              fixture.publish(1, 0, [123])
              await until(() => fixture.sessions.length === 2)
            }
            const paused = scenario.endsWith('paused')
            let attempts = 0,
              refreshes = 0
            fetch.mockImplementation(async (input, options = {}) => {
              const path = new URL(String(input)).pathname
              if (path.endsWith('/acquirejobs') && ++attempts === 1) return new Response(null, { status: 401 })
              if (options.method === 'PATCH' && path.includes('/9/sessions/')) {
                refreshes++
                if (paused) {
                  maximum = 0
                  policyChecks = await state.commit(policyOwner!, [
                    { key: open.key, expected: open.version, payload: { maximum } },
                  ])
                }
                return Response.json({
                  sessionId: fixture.sessions.at(-1),
                  messageQueueUrl: fixture.queue,
                  messageQueueAccessToken: 'refreshed',
                })
              }
              return fixture.fetch(input, options)
            })
            if (scenario.includes('redelivery')) {
              const advance = ExecutionJournal.prototype.advance
              const withdrawal = jest.spyOn(ExecutionJournal.prototype, 'advance').mockImplementation(async function (
                this: ExecutionJournal,
                ...args
              ) {
                const row = await advance.apply(this, args)
                if (args[3].box?.phase === 'absent' && args[3].runner?.phase === 'absent') {
                  // Let worker recovery finish deleting this reservation before the listener resumes.
                  await until(() =>
                    observe.mock.calls.some(
                      ([e]) => e.event === 'ci-worker-released' && e.allocation === row.record.key,
                    ),
                  )
                }
                return row
              })
              try {
                fixture.publish(1, 0, [123])
                await until(() => fixture.acknowledged.includes(1) || fixture.sessions.length > 2)
                expect(fixture.acknowledged).toEqual([1])
                expect(fixture.sessions).toHaveLength(2)
                expect(await journal.used(scope.organization)).toBe(0)
                expect(observe).toHaveBeenCalledWith(expect.objectContaining({ event: 'ci-worker-released' }))
              } finally {
                withdrawal.mockRestore()
              }
            } else {
              fixture.publish(1, 0, [123])
              await until(() => fixture.acknowledged.includes(1))
            }
            expect(refreshes).toBe(1)
            expect(fixture.acquired).toEqual(paused ? [] : [[123]])
            expect(attempts).toBe(paused ? 1 : 2)
            const acquired = observe.mock.calls.filter(([entry]) => entry.event === 'ci-scale-set-acquired')
            expect(acquired).toHaveLength(paused ? 0 : 1)
            return
          }
          if (scenario === 'honors a quota pause before retrying an unknown acquisition') {
            maximum = 1
            fixture.loseBeforeAcquire = true
            fixture.publish(1, 0, [123])
            await until(() => fixture.sessions.length === 2)
            const failure = report.mock.calls.find(([, operation]) => operation === 'scale-set-session')
            expect(failure?.[2]).toMatchObject({ stage: 'acquire', scaleSet: 9, messageId: 1 })
            expect(failure?.[2]).not.toHaveProperty('httpStatus')
            expect(observe).not.toHaveBeenCalledWith(expect.objectContaining({ event: 'ci-scale-set-acquired' }))
            maximum = 0
            fixture.publish(1, 0, [123])
            await until(() => fixture.acknowledged.includes(1))
            expect(fixture.acquired).toEqual([])
            return
          }
          if (
            scenario === 'requires an original set reservation when a drained request is reoffered' ||
            scenario === 'retries a charged slot with 98 policy checks'
          ) {
            maximum = 1
            await until(() => fixture.requests.includes('GET /messages'))
            const budget = scenario === 'retries a charged slot with 98 policy checks'
            if (budget) {
              const records = await state.commit(
                policyOwner!,
                Array.from({ length: 98 }, (_, i) => ({
                  key: 'test/quota/' + i,
                  expected: null,
                  payload: { maximum: 1 },
                })),
              )
              policyChecks = records.map(({ key, version }) => ({ key, version }))
            }
            fixture.loseBeforeAcquire = true
            fixture.publish(1, 0, [123])
            await until(() => fixture.sessions.length === 2)
            if (!budget) {
              const key = await journal.define(policyOwner!, scope)
              const [original] = (await journal.workers(policyOwner!, key)).rows
              const absent = await journal.advance(policyOwner!, original.record.key, original.record.version, {
                closing: true,
                box: { phase: 'absent', id: null },
                runner: { phase: 'absent', id: null },
              })
              await journal.release(policyOwner!, absent.record.key, absent.record.version)
              const other = await journal.reserve(
                policyOwner!,
                key,
                null,
                { limits: [{ domain: 'organization', maximum: 1 }] },
                { labels: ['boxlite-1vcpu-1gbmem-10gbdisk'], scaleSet: 8 },
              )
              expect(other).toBeDefined()
            }
            fixture.publish(1, 0, [123])
            await until(() => fixture.acknowledged.includes(1) || fixture.sessions.length > 2)
            expect(fixture.acquired).toEqual(budget ? [[123]] : [])
            expect(await journal.used('tenant')).toBe(1)
            return
          }
          if (scenario === 'rejects a charged retry against a stale quota record') {
            maximum = 1
            fixture.loseBeforeAcquire = true
            fixture.publish(1, 0, [123])
            await until(() => fixture.sessions.length === 2)
            const [open] = await state.commit(policyOwner!, [
              { key: 'test/quota', expected: null, payload: { maximum: 1 } },
            ])
            policyChecks = [{ key: open.key, version: open.version }]
            await state.commit(policyOwner!, [{ key: open.key, expected: open.version, payload: { maximum: 0 } }])
            fixture.publish(1, 0, [123])
            await until(() => fixture.acknowledged.includes(1) || fixture.sessions.length > 2)
            expect(fixture.acquired).toEqual([])
            return
          }
          if (
            scenario === 'recovers idle retirement after a lost DELETE reply' ||
            scenario === 'replaces the retired runner when demand returns after a lost DELETE reply'
          ) {
            maximum = 1
            fixture.loseRetirementReply = true
            fixture.publish(1, 0, [123])
            await until(() => fixture.acknowledged.includes(1))
            fixture.publish(2, 1)
            await until(() => (workers.deliverJit as jest.Mock).mock.calls.length === 1)
            fixture.publish(3, 0)
            await until(() =>
              fixture.requests.some((path) => path.startsWith('DELETE /repos/owner/repo/actions/runners/')),
            )
            expect(fixture.runners.size).toBe(0)
            await stop()
            const renewed = scenario === 'replaces the retired runner when demand returns after a lost DELETE reply'
            if (renewed) fixture.target = 1
            stop = start()
            if (renewed) {
              await until(() => fixture.runners.size === 1)
              expect(workers.create).toHaveBeenCalledTimes(2)
              expect(boxes.size).toBe(1)
              expect(
                fixture.requests.filter((path) => path.startsWith('DELETE /repos/owner/repo/actions/runners/')),
              ).toHaveLength(1)
              return
            }
            await until(async () => (await journal.used('tenant')) === 0)
            expect(boxes.size).toBe(0)
            return
          }
          if (scenario === 'keeps the second hold after a delayed start confirms the first assignment') {
            maximum = 2
            fixture.publish(1, 0, [11, 12])
            await until(() => fixture.acknowledged.includes(1))
            await stop()
            fixture.target = 1
            stop = start()
            await until(() => fixture.sessions.length === 2)
            fixture.publish(2, 1, [13], [{ messageType: 'JobStarted', runnerRequestId: 11 }])
            await until(() => fixture.acknowledged.includes(2))
            fixture.publish(3, 1, [13])
            await until(() => fixture.acknowledged.includes(3))
            expect(fixture.acquired).toEqual([[11, 12]])
            expect(await journal.used('tenant')).toBe(2)
            return
          }
          if (scenario === 'preserves an uncertain acquisition still counted by Actions') {
            maximum = 1
            fixture.loseBeforeAcquire = true
            fixture.publish(1, 0, [31])
            await until(() => fixture.sessions.length === 2)
            fixture.acquiredCount = 1
            fixture.rejectAcquisition.add(31)
            fixture.publish(1, 0, [31])
            await until(() => fixture.acknowledged.includes(1))
            fixture.publish(2, 0, [32])
            await until(() => fixture.acknowledged.includes(2))
            expect(fixture.acquired).toEqual([[31]])
            expect(await journal.used('tenant')).toBe(1)
            fixture.acquiredCount = 0
            fixture.idle()
            await until(async () => (await journal.used('tenant')) === 0)
            fixture.publish(3, 0, [32])
            await until(() => fixture.acknowledged.includes(3))
            expect(fixture.acquired).toEqual([[31], [32]])
            return
          }
          if (scenario === 'requires spare quota to reacquire one of several ambiguous requests') {
            maximum = 2
            fixture.loseBeforeAcquire = true
            fixture.publish(1, 0, [31, 32])
            await until(() => fixture.sessions.length === 2)
            fixture.acquiredCount = 1
            fixture.rejectAcquisition.add(31)
            fixture.rejectAcquisition.add(32)
            fixture.publish(1, 0, [31, 32])
            await until(() => fixture.acknowledged.includes(1))
            expect(await journal.used('tenant')).toBe(1)
            maximum = 1
            fixture.rejectAcquisition.delete(32)
            fixture.publish(2, 0, [32])
            await until(() => fixture.acknowledged.includes(2))
            expect(fixture.acquired).toEqual([[31, 32]])
            maximum = 2
            for (const message of [3, 4, 5]) {
              fixture.publish(message, 0, [32])
              await until(() => fixture.acknowledged.includes(message))
              if (fixture.acquired.length > 1) break
            }
            expect(fixture.acquired).toEqual([[31, 32], [32]])
            expect(await journal.used('tenant')).toBe(2)
            return
          }
          if (
            scenario === 'uses the free slot after a partially accepted retry' ||
            scenario === 'acquires a reoffered request excluded from a partial reply'
          ) {
            maximum = 2
            fixture.loseBeforeAcquire = true
            fixture.publish(1, 0, [31, 32])
            await until(() => fixture.sessions.length === 2)
            fixture.acquiredCount = 1
            fixture.rejectAcquisition.add(32)
            fixture.publish(1, 0, [31, 32])
            await until(() => fixture.acknowledged.includes(1))
            const next = scenario === 'acquires a reoffered request excluded from a partial reply' ? 32 : 33
            fixture.rejectAcquisition.delete(next)
            for (const message of [2, 3, 4]) {
              fixture.publish(message, 0, [next])
              await until(() => fixture.acknowledged.includes(message))
              if (fixture.acquired.length > 1) break
            }
            expect(fixture.acquired).toEqual([[31, 32], [next]])
            expect(await journal.used('tenant')).toBe(2)
            return
          }
          if (scenario === 'reconciles a partial acquisition after an idle poll reduces holds') {
            maximum = 3
            fixture.publish(1, 0, [31, 32])
            await until(() => fixture.acknowledged.includes(1))
            expect(await journal.used('tenant')).toBe(2)
            fixture.acquiredCount = 1
            fixture.idle()
            await until(async () => (await journal.used('tenant')) === 1)
            fixture.rejectAcquisition.add(31)
            fixture.publish(2, 0, [31, 33])
            await until(() => fixture.acknowledged.includes(2))
            expect(fixture.acquired).toEqual([
              [31, 32],
              [31, 33],
            ])
            await until(async () => (await journal.used('tenant')) === 1)
            fixture.publish(3, 1, [], [{ messageType: 'JobAssigned', runnerRequestId: 33 }])
            await until(() => fixture.acknowledged.includes(3) && delivered.size === 1)
            expect(await journal.used('tenant')).toBe(1)
            return
          }
          if (scenario === 'releases a rejected redelivery for another offer') {
            maximum = 1
            fixture.loseBeforeAcquire = true
            fixture.publish(1, 0, [31])
            await until(() => fixture.sessions.length === 2)
            fixture.rejectAcquisition.add(31)
            fixture.publish(1, 0, [31])
            await until(() => fixture.acknowledged.includes(1))
            fixture.publish(2, 0, [32])
            await until(() => fixture.acknowledged.includes(2))
            expect(fixture.acquired).toEqual([[31], [32]])
            expect(await journal.used('tenant')).toBe(1)
            return
          }
          if (scenario === 'releases remaining ambiguous holds after a second reconnect reports zero') {
            maximum = 2
            fixture.publish(1, 0, [31, 32])
            await until(() => fixture.acknowledged.includes(1))
            await stop()
            fixture.initialAcquired = 1
            stop = start()
            await until(() => fixture.sessions.length === 2)
            await until(async () => (await journal.used('tenant')) === 1)
            await stop()
            fixture.initialAcquired = 0
            fixture.acquiredCount = undefined
            stop = start()
            await until(() => fixture.sessions.length === 3)
            await until(async () => (await journal.used('tenant')) === 0)
            fixture.publish(2, 0, [33, 34])
            await until(() => fixture.acknowledged.includes(2))
            expect(fixture.acquired).toEqual([
              [31, 32],
              [33, 34],
            ])
            return
          }
          if (scenario === 'recovers one confirmed hold after two accepted requests settle partially offline') {
            maximum = 2
            fixture.publish(1, 0, [31, 32])
            await until(() => fixture.acknowledged.includes(1))
            await stop()
            fixture.initialAcquired = 1
            fixture.acquiredCount = 1
            stop = start()
            await until(() => fixture.sessions.length === 2)
            for (const message of [2, 3, 4]) {
              fixture.publish(message, 0, [32])
              await until(() => fixture.acknowledged.includes(message))
              if (fixture.acquired.length > 1) break
            }
            expect(fixture.acquired).toEqual([[31, 32], [32]])
            expect(await journal.used('tenant')).toBe(2)
            return
          }
          if (
            scenario === 'releases a confirmed request that settled while disconnected' ||
            scenario === 'preserves a confirmed acquisition reported by the new session'
          ) {
            maximum = 1
            fixture.publish(1, 0, [31])
            await until(() => fixture.acknowledged.includes(1))
            await stop()
            const retained = scenario === 'preserves a confirmed acquisition reported by the new session'
            fixture.initialAcquired = retained ? 1 : 0
            stop = start()
            await until(() => fixture.sessions.length === 2)
            for (const message of [2, 3, 4]) {
              fixture.publish(message, 0, [32])
              await until(() => fixture.acknowledged.includes(message))
              if (fixture.acquired.length > 1) break
            }
            expect(fixture.acquired).toEqual(retained ? [[31]] : [[31], [32]])
            expect(await journal.used('tenant')).toBe(1)
            return
          }
          if (scenario === 'consumes signed request IDs across offers and a journal restart') {
            const ids = ['-9223372036854775808', '9223372036854775807']
            const offer =
              '[' +
              ids
                .map(
                  (id) =>
                    `{"messageType":"JobAvailable","runnerRequestId":${id},"ownerName":"owner","repositoryName":"repo","requestLabels":["boxlite"]}`,
                )
                .join(',') +
              ']'
            const acquired: string[] = []
            fetch.mockImplementation((input, options = {}) => {
              if (!new URL(String(input)).pathname.endsWith('/acquirejobs')) return fixture.fetch(input, options)
              const body = String(options.body)
              acquired.push(body)
              return Promise.resolve(new Response('{"count":2,"value":' + body + '}'))
            })
            fixture.acquiredCount = 2
            fixture.publishRaw(1, 0, offer)
            await until(
              () =>
                fixture.acknowledged.includes(1) || report.mock.calls.some(([, , detail]) => detail?.stage === 'poll'),
            )
            expect(fixture.acknowledged).toContain(1)
            expect(acquired).toEqual(['[' + ids.join(',') + ']'])
            fixture.publishRaw(2, 0, offer)
            await until(() => fixture.acknowledged.includes(2))
            expect(acquired).toHaveLength(1)
            expect(fixture.sessions).toHaveLength(1)
            await stop()
            fixture.initialAcquired = 2
            stop = start()
            await until(() => fixture.sessions.length === 2)
            fixture.publishRaw(3, 0, offer)
            await until(() => fixture.acknowledged.includes(3))
            expect(acquired).toHaveLength(1)
            fixture.acquiredCount = 0
            const completed = ids.map((id) => `{"messageType":"JobCompleted","runnerRequestId":${id}}`)
            fixture.publishRaw(4, 0, '[' + completed.join(',') + ']')
            await until(() => fixture.acknowledged.includes(4))
            await until(async () => (await journal.used('tenant')) === 0)
            expect(fixture.sessions).toHaveLength(2)
            expect(report).not.toHaveBeenCalledWith(
              expect.anything(),
              'scale-set-session',
              expect.objectContaining({ stage: 'poll' }),
            )
            return
          }
          if (scenario === 'holds accepted quota through idle polls and an owner restart') {
            fixture.acquiredCount = undefined
            maximum = 1
            fixture.publish(1, 0, [123])
            await until(() => fixture.acknowledged.includes(1))
            expect(fixture.acquired).toEqual([[123]])
            const checkHold = async (id: number) => {
              fixture.idle()
              fixture.publish(id, 0, [124])
              await until(() => fixture.acknowledged.includes(id))
              expect(fixture.acquired).toEqual([[123]])
              expect(await journal.used('tenant')).toBe(1)
              expect(workers.create).not.toHaveBeenCalled()
            }
            await checkHold(2)
            await stop()
            stop = start()
            await until(() => fixture.sessions.length === 2)
            await checkHold(3)
            fixture.publish(4, 0, [], [{ messageType: 'JobCompleted', runnerRequestId: 123 }])
            await until(() => fixture.acknowledged.includes(4))
            await until(async () => (await journal.used('tenant')) === 0)
            fixture.publish(5, 0, [124])
            await until(() => fixture.acknowledged.includes(5))
            expect(fixture.acquired).toEqual([[123], [124]])
            return
          }
          if (
            scenario === 'releases an interrupted request omitted from the replacement session' ||
            scenario === 'retains an interrupted acquisition that Actions still counts without a reoffer'
          ) {
            maximum = 1
            fixture.loseBeforeAcquire = true
            fixture.publish(1, 0, [31])
            await until(() => fixture.sessions.length === 2)
            const owned = scenario === 'retains an interrupted acquisition that Actions still counts without a reoffer'
            fixture.acquiredCount = owned ? 1 : 0
            fixture.idle()
            fixture.publish(2, 0, [32])
            await until(() => fixture.acknowledged.includes(2))
            if (owned) {
              expect(fixture.acquired).toEqual([])
              expect(await journal.used('tenant')).toBe(1)
              fixture.acquiredCount = 0
              fixture.idle()
            }
            for (const message of [3, 4, 5]) {
              fixture.publish(message, 0, [32])
              await until(() => fixture.acknowledged.includes(message))
              if (fixture.acquired.length) break
            }
            expect(fixture.acquired).toEqual([[32]])
            expect(await journal.used('tenant')).toBe(1)
            return
          }
          if (scenario.startsWith('rechecks a mixed offer')) {
            maximum = 4
            const paused = scenario.endsWith('paused')
            const conflictsAgain = scenario.endsWith('second conflict')
            let resumeRecovery!: () => void
            const admissionStarted = new Promise<void>((resolve) => {
              resumeRecovery = resolve
            })
            const balance = WorkerPool.prototype.balanceScaleSets
            const planner = jest.spyOn(WorkerPool.prototype, 'balanceScaleSets').mockImplementation(async function (
              this: WorkerPool,
              ...args
            ) {
              await admissionStarted
              return balance.apply(this, args)
            })
            const permits = ExecutionJournal.prototype.permitsChargedRetry
            const admission = jest.spyOn(ExecutionJournal.prototype, 'permitsChargedRetry')
            admission.mockImplementationOnce(async function (this: ExecutionJournal, lease, scopeKey, policy) {
              const allowed = await permits.call(this, lease, scopeKey, policy)
              // Complete the cancellation after the listener counts slots and checks the original quota.
              resumeRecovery()
              await until(async () => (await journal.workers(lease, scopeKey)).rows.length === 1)
              if (paused) maximum = 0
              return allowed
            })
            if (conflictsAgain)
              admission.mockImplementationOnce(async function (this: ExecutionJournal, lease, scopeKey, policy) {
                const allowed = await permits.call(this, lease, scopeKey, policy)
                await journal.reserve(lease, scopeKey, null, policy, { labels: ['boxlite'], scaleSet: 8 })
                return allowed
              })
            try {
              fixture.publish(1, 0, [31])
              await until(() => fixture.acknowledged.includes(1))
              fixture.loseBeforeAcquire = true
              fixture.publish(2, 0, [32])
              await until(() => fixture.sessions.length === 2)
              fixture.publish(
                3,
                0,
                [32],
                [{ messageType: 'JobCompleted', runnerRequestId: 31, runnerId: 0, runnerName: '', result: 'canceled' }],
              )
              await until(() => fixture.acknowledged.includes(3) || fixture.sessions.length > 2)
              expect(fixture.acknowledged).toEqual(conflictsAgain ? [1] : [1, 3])
              expect(fixture.sessions).toHaveLength(conflictsAgain ? 3 : 2)
              expect(fixture.acquired).toEqual(paused || conflictsAgain ? [[31]] : [[31], [32]])
              expect(admission).toHaveBeenCalledTimes(2)
              const failures = report.mock.calls.filter(([, , context]) => context?.stage === 'persist-target')
              expect(failures).toHaveLength(conflictsAgain ? 1 : 0)
            } finally {
              resumeRecovery()
              admission.mockRestore()
              planner.mockRestore()
            }
            return
          }
          if (scenario === 'retries a redelivered offer with its original charged slot') {
            maximum = 1
            fixture.loseBeforeAcquire = true
            fixture.publish(1, 0, [123])
            await until(() => fixture.sessions.length === 2)
            expect(await journal.used('tenant')).toBe(1)
            fixture.publish(1, 0, [123, 124])
            await until(() => fixture.acknowledged.includes(1))
            expect(fixture.acquired).toEqual([[123]])
            expect(await journal.used('tenant')).toBe(1)
            return
          }
          if (scenario === 'credits work only to the original JIT runner' || scenario.includes('worker update')) {
            fixture.publish(1, 1)
            await until(() => delivered.size === 1)
            const [runner] = fixture.runners.values()
            const allocationKey = 'worker/' + runner.name.slice(7)
            const started = { messageType: 'JobStarted', runnerName: runner.name, runnerId: runner.id }
            fixture.publish(
              2,
              1,
              [],
              [
                { ...started, runnerId: runner.id + 1 },
                { ...started, runnerName: 'ci-jit-' + '0'.repeat(32) },
              ],
            )
            await until(() => fixture.acknowledged.includes(2))
            expect((await journal.allocation(policyOwner!, allocationKey))!.value.runner.worked).not.toBe(true)
            if (scenario.includes('worker update')) {
              const closing = scenario.startsWith('accepts')
              if (!listener) throw new Error('Expected a running listener')
              const ledger = listener['journal']
              const advance = ledger.advance.bind(ledger)
              jest.spyOn(ledger, 'advance').mockImplementationOnce(async (...args) => {
                await journal.advance(args[0], args[1], args[2], { closing })
                return advance(...args)
              })
              fixture.publish(3, 1, [], [{ ...started, messageType: 'JobCompleted' }])
              await until(() => fixture.acknowledged.includes(3) || report.mock.calls.length > 0, nextTurn)
              if (closing) {
                expect(report).not.toHaveBeenCalled()
                expect(fixture.acknowledged).toContain(3)
              } else {
                expect(fixture.acknowledged).not.toContain(3)
                expect(report).toHaveBeenCalledWith(
                  expect.any(Error),
                  'scale-set-session',
                  expect.objectContaining({ stage: 'record-work', errorType: 'StateConflict', messageId: 3 }),
                )
              }
              return
            }
            fixture.publish(3, 1, [], [started, { ...started, messageType: 'JobCompleted' }])
            await until(() => fixture.acknowledged.includes(3))
            expect((await journal.allocation(policyOwner!, allocationKey))!.value.runner.worked).toBe(true)
            expect(await journal.used('tenant')).toBe(1)
            return
          }
          if (scenario === 'takes over after acquisition before the ledger commit') {
            let acquired!: () => void
            const completion = new Promise<void>((resolve) => {
              acquired = resolve
            })
            fixture.interruptAcquisition = acquired
            fixture.publish(0, 0, [123, 124, 125])
            await completion
            await stop()
            stop = start()
            await until(() => fixture.sessions.length === 2)
            fixture.publish(0, 0, [123, 124, 125])
            fixture.target = 2
            await until(() => fixture.acknowledged.includes(0))
            await until(() => (workers.deliverJit as jest.Mock).mock.calls.length === 2)
            expect(fixture.acquired).toEqual([[123, 124]])
            expect(await journal.used('tenant')).toBe(2)
            return
          }
          fixture.publish(
            0,
            0,
            [123, 124, 125],
            [
              {
                messageType: 'JobAvailable',
                runnerRequestId: 991,
                ownerName: 'owner',
                repositoryName: 'foreign',
                requestLabels: ['boxlite'],
              },
              {
                messageType: 'JobAvailable',
                runnerRequestId: 992,
                ownerName: 'other',
                repositoryName: 'repo',
                requestLabels: ['boxlite'],
              },
            ],
          )
          await until(() => fixture.acknowledged.includes(0))
          expect(fixture.acquired).toEqual([[123, 124]])
          fixture.publish(1, 2)
          await until(() => (workers.deliverJit as jest.Mock).mock.calls.length === 2)
          expect(await journal.used('tenant')).toBe(2)
          if (scenario === 'reconciles acquired and replayed demand') {
            await until(() => observe.mock.calls.filter(([e]) => e.event === 'ci-worker-jit-delivered').length === 2)
            const events = observe.mock.calls.map(([event]) => event)
            const context = { scope: scopeKey(decodeScope(scope)), scaleSet: 9, label: 'boxlite' }
            const timeline = events.filter((e) => e.event.startsWith('ci-scale-set-'))
            expect(timeline.slice(0, 5)).toMatchObject([
              {
                event: 'ci-scale-set-session-opened',
                ...context,
                assigned: 0,
                authorityMs: expect.any(Number),
                resolveMs: expect.any(Number),
                openMs: expect.any(Number),
              },
              { event: 'ci-scale-set-poll-started', ...context, capacity: 2 },
              { event: 'ci-scale-set-message-received', ...context, messageId: 0, offered: 5 },
              {
                event: 'ci-scale-set-first-reservation',
                ...context,
                messageId: 0,
                allocation: expect.stringMatching(/^worker\//),
              },
              { event: 'ci-scale-set-acquired', ...context, messageId: 0, attempted: 2, accepted: 2 },
            ])
            for (const event of ['ci-worker-box-known', 'ci-worker-runner-known', 'ci-worker-jit-delivered']) {
              expect(events.filter((e) => e.event === event)).toHaveLength(2)
            }
            expect(JSON.stringify(events)).not.toMatch(/local-token|messageQueueAccessToken|private response body/)
          }
          if (fixture.discoverCustom) {
            expect(fixture.definition?.runnerGroupId).toBe(scanOnly ? 1 : 5)
            expect(fixture.definition?.labels).toContainEqual({ name: fixture.labels[0], type: 'System' })
            for (const [launch] of (workers.create as jest.Mock).mock.calls)
              expect(launch).toMatchObject({ cpus: 1, memoryMiB: 1024, diskGiB: 10 })
          }
          if (checksBackoff) {
            const startedAt = Date.now()
            const clock = jest.spyOn(Date, 'now').mockReturnValue(startedAt)
            try {
              for (const box of boxes.values()) {
                if (scenario === 'backs off failed Box startup') {
                  box.status = 'error'
                  box.exit_code = 1
                } else box.status = 'stopped'
              }
              await until(() => boxes.size === 0 || (workers.create as jest.Mock).mock.calls.length > 2)
              expect(workers.create).toHaveBeenCalledTimes(2)
              fixture.publish(2, 0, [126])
              await until(() => fixture.acknowledged.includes(2))
              expect(fixture.acquired).toEqual([[123, 124]])
              clock.mockReturnValue(startedAt + 1999)
              fixture.publish(3, 1)
              await until(() => fixture.acknowledged.includes(3))
              await fixture.completeIdlePoll(until)
              expect(workers.create).toHaveBeenCalledTimes(2)
              clock.mockReturnValue(startedAt + 2000)
              fixture.idle()
              await until(() => (workers.create as jest.Mock).mock.calls.length >= 3)
              expect(workers.create).toHaveBeenCalledTimes(3)
            } finally {
              clock.mockRestore()
            }
            return
          }
          if (scenario === 'checks an organization runner group') {
            expect(fixture.definition?.runnerGroupId).toBe(5)
            expect(fixture.requests).toContain('POST /orgs/owner/actions/runners/registration-token')
            expect(fixture.requests).toContain('GET /orgs/owner/actions/runner-groups/5/repositories')
          }
          await stop()
          if (checksJitRecovery) canConfirmJit = true
          stop = start()
          await until(() => fixture.sessions.length === 2)
          fixture.publish(1, 2)
          await until(() => fixture.acknowledged.filter((id) => id === 1).length === 2)
          expect(workers.create).toHaveBeenCalledTimes(2)
          expect(workers.deliverJit).toHaveBeenCalledTimes(2)
          if (checksJitRecovery) {
            await until(() => confirmed.size === 2)
            expect(confirmed).toEqual(delivered)
          }
          fixture.publish(2, 0)
          await until(() => fixture.acknowledged.includes(2))
          for (const box of boxes.values()) box.status = 'stopped'
          await until(
            async () => boxes.size === 0 && fixture.runners.size === 0 && (await journal.used('tenant')) === 0,
          )
          expect(fixture.requests.some((call) => /\/actions\/runners$/.test(call))).toBe(false)
        } finally {
          await stop?.()
          fetch.mockRestore()
          await db?.close()
          if (pg?.isInitialized) {
            try {
              await pg.query('DROP SCHEMA ' + schema + ' CASCADE')
            } finally {
              await pg.destroy()
            }
          }
          rmSync(directory, { recursive: true, force: true })
        }
      },
      20000,
    )
  })

it('gives stale sets a turn when their polls repeatedly return together', async () => {
  const work = new ScaleSetWork()
  const first = jest.fn(async () => 'first')
  const second = jest.fn(async () => 'second')
  const now = Date.now()
  const clock = jest.spyOn(Date, 'now').mockReturnValue(now)
  try {
    expect(await work.refreshStatistics(first, first)).toBe('first')
    expect(await work.refreshStatistics(second, second)).toBeUndefined()
    clock.mockReturnValue(now + 60_000)
    expect(await work.refreshStatistics(first, first)).toBeUndefined()
    expect(await work.refreshStatistics(second, second)).toBe('second')
  } finally {
    clock.mockRestore()
  }
})

it('reserves one shared global slot for concurrent offers to two tenants', async () => {
  const directory = mkdtempSync(join(tmpdir(), 'ci-set-global-'))
  const db = new SqliteStateDatabase(directory)
  const state = new ListenerState(db, 'concurrent'),
    journal = new ExecutionJournal(state)
  const fixtures = [new ActionsFixture('first-'), new ActionsFixture('second-')]
  const work = new ScaleSetWork(),
    lifetime = new AbortController(),
    controllers: ScaleSetController[] = []
  const requests = jest.spyOn(globalThis, 'fetch').mockImplementation((input, options = {}) => {
    const url = new URL(String(input))
    const first =
      url.hostname.startsWith('first-') ||
      (url.pathname === '/actions/runner-registration' &&
        new Headers(options.headers).get('authorization') === 'RemoteAuth first')
    return fixtures[first ? 0 : 1].fetch(input, options)
  })
  const until = async (predicate: () => boolean) => {
    const deadline = Date.now() + 5000
    while (!predicate()) {
      if (Date.now() > deadline) throw Error('Timed out waiting for competing offers')
      await delay(5)
    }
  }
  try {
    await journal.initialize()
    const lease = (await state.acquire(randomUUID(), 30000))!
    for (const [index, fixture] of fixtures.entries()) {
      const tenant = index === 0 ? 'first' : 'second'
      const scope = decodeScope({
        binding: tenant,
        actor: tenant,
        generation: 1,
        organization: tenant,
        installation: { id: 0, account: { ...fixture.repository.owner, type: 'User' } },
        runners: { kind: 'repository', repository: fixture.repository, allowPrivate: true, allowPublic: false },
      })
      await journal.define(lease, scope)
      const controller = new ScaleSetController(
        state,
        lease,
        scope,
        ['boxlite'],
        journal,
        work,
        {
          service: new ActionsScaleSets('https://github.com/owner/repo', async () => tenant),
          authority: async () => new Set(['repo']),
          creationReady: () => true,
          charged: () => 0,
          releaseSupply: () => {},
          policy: async () => ({ limits: [{ domain: 'global', maximum: 1 }] }),
          report: () => {},
          wake: () => {},
        },
        lifetime.signal,
      )
      controllers.push(controller)
      controller.restoreLabel('boxlite')
    }
    await until(() => fixtures.every((f) => f.requests.includes('GET /messages')))
    for (const fixture of fixtures) fixture.publish(0, 0, [123])
    await until(() => fixtures.every((f) => f.acknowledged.includes(0) || f.sessions.length > 1))
    expect(fixtures.flatMap((f) => f.acquired).flat()).toHaveLength(1)
    expect((await journal.used('first')) + (await journal.used('second'))).toBe(1)
  } finally {
    lifetime.abort()
    await Promise.all(controllers.map((controller) => controller.close()))
    requests.mockRestore()
    await db.close()
    rmSync(directory, { recursive: true, force: true })
  }
})
