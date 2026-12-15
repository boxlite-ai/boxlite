/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { SavedScaleSets, ScaleSetController, ScaleSetWork } from './scale-set-controller'
import type { ScaleSetEvent, ScaleSetFailure } from './scale-set-diagnostics'
import type { JobObservation } from './job-observation'
import { ActionsScaleSets } from './scale-set-client'
import { randomUUID } from 'node:crypto'
import { setTimeout as delay } from 'node:timers/promises'
import { ExecutionJournal } from './execution/journal'
import { decodeScope, ExecutionScope, object, positive, scopeKey } from './execution/model'
import { DiscoveryRequest, DiscoverySnapshot } from './directory'
import { PoolBackend, PoolSettings, WorkerEvent, WorkerPool } from './execution/pool'
import { LeaseLost, StateConflict, StateCorrupt, StateRecord } from './state/database'
import { isOwnerSnapshotConflict } from './state/postgres'
import { ExecutionLease, ListenerState } from './state/store'
import { matches, noticeLabel, pendingJob, rejectQueuedJob, repositories } from './scheduling'
import { VerifiedWebhook } from './webhook'
import type { AppDeliveryRecovery } from './replay/recovery'
import { CapacityProvider, captureCapacity, closedCapacity } from './capacity'
import { RepositoryCompensation, RepositoryScanSession } from './compensation/scanner'
import { ScanClaim } from './compensation/queue'
import { CredentialCollector } from './credential-retirement'
import { WorkQueue } from './execution/work-queue'

export interface ListenerBackend extends PoolBackend {
  readonly scaleSets: ActionsScaleSets
  scaleSetAuthority(signal: AbortSignal, purpose?: 'open'): Promise<ReadonlySet<string>>
  close(): Promise<void>
}
export type ListenerEvent =
  | WorkerEvent
  | ScaleSetEvent
  | { event: 'ci-listener-inbox'; level: 'info'; queued: number; elapsedMs: number }
  | {
      event: 'ci-listener-discovery'
      level: 'info'
      stage: 'index' | 'catalog'
      installation?: number
      elapsedMs: number
    }
  | {
      event: 'ci-job-notification'
      level: 'info'
      installation: number
      repositoryId: number
      runId: number
      jobId: number
      runnerId: number | null
      status: JobObservation['status']
      result: 'stored' | 'duplicate'
    }
export interface ListenerHost {
  readonly recovery?: Pick<AppDeliveryRecovery, 'step'>
  discover(lease: ExecutionLease, signal: AbortSignal, request: DiscoveryRequest): Promise<DiscoverySnapshot>
  backend(scope: ExecutionScope, lease: ExecutionLease): Promise<ListenerBackend>
  scan(claim: ScanClaim, signal: AbortSignal): Promise<RepositoryScanSession>
  /** Persist with live binding authorization in the same ingress transaction. */
  accept(notification: VerifiedWebhook): Promise<'stored' | 'duplicate'>
  report(error: unknown, operation: string, context?: ScaleSetFailure): void
  observe?(event: ListenerEvent): void
  /** Permanently retire background discovery/replay and their local handles. */
  close?(): Promise<void>
}
function lostOwnership(error: unknown): boolean {
  return error instanceof LeaseLost || isOwnerSnapshotConflict(error)
}
interface Runtime {
  sets?: ScaleSetController
  workersRestored?: boolean
  backend: ListenerBackend
  pool: WorkerPool
}
interface Session {
  reportScaleSet(error: unknown, context: ScaleSetFailure): void
  setWork: ScaleSetWork
  savedSets?: Map<string, SavedScaleSets>
  planning: WorkQueue
  execution: WorkQueue
  lease: ExecutionLease
  recoveryAfter: string
  runtimes: Map<string, Runtime>
  current: Map<string, ExecutionScope>
  discoveryAt: number
  discoveryPending: boolean
  discoveryChanged?: boolean
  waitingForDiscovery?: boolean
  unresolved?: ReadonlyMap<string, number>
}
export interface ListenerOptions {
  state: ListenerState
  host: ListenerHost
  worker: PoolSettings
  capacity: CapacityProvider
  timing?: { tickMs?: number; leaseMs?: number; discoveryMs?: number; compensationMs?: number }
}

/** Same controller in both hosts. Host callbacks supply identity, not scheduling decisions. */
export class Listener {
  private readonly journal: ExecutionJournal
  private readonly worker: PoolSettings
  private readonly compensation: RepositoryCompensation
  private readonly credentials: CredentialCollector
  private readonly timing: { tickMs: number; leaseMs: number; discoveryMs: number; compensationMs: number }
  private running = false
  private readonly retiring = new Set<Runtime>()
  private wake?: () => void
  private receivedDuringCycle = false
  constructor(private readonly options: ListenerOptions) {
    this.journal = new ExecutionJournal(options.state)
    this.credentials = new CredentialCollector(options.state)
    this.worker = { ...options.worker, labels: [...options.worker.labels] }
    this.timing = { tickMs: 1000, leaseMs: 30000, discoveryMs: 300000, compensationMs: 300000, ...options.timing }
    if (
      Object.values(this.timing).some((value) => !positive(value)) ||
      this.timing.leaseMs < 300 ||
      this.timing.leaseMs > 300000
    )
      throw new Error('Invalid Listener scheduling configuration')
    this.compensation = new RepositoryCompensation({
      queue: options.state.scans(),
      open: (claim, signal) => options.host.scan(claim, signal),
      report: (error, operation) => options.host.report(error, operation),
      wake: () => this.wake?.(),
      tickMs: this.timing.tickMs,
      intervalMs: this.timing.compensationMs,
    })
  }
  async receive(notification: VerifiedWebhook): Promise<'stored' | 'duplicate'> {
    const captured = {
      ...notification,
      hint: { ...notification.hint, job: notification.hint.job ? { ...notification.hint.job } : null },
    }
    await this.journal.initialize()
    const result = await this.options.host.accept(captured)
    if (captured.hint.job && captured.observation)
      this.observe({
        event: 'ci-job-notification',
        level: 'info',
        installation: captured.hint.installationId,
        repositoryId: captured.hint.repositoryId,
        runId: captured.hint.job.runId,
        jobId: captured.hint.job.id,
        runnerId: captured.observation.runner,
        status: captured.observation.status,
        result,
      })
    if (result === 'stored') this.receivedDuringCycle = true
    this.wake?.()
    return result
  }
  private observe(event: ListenerEvent): void {
    try {
      this.options.host.observe?.(event)
    } catch {
      // A logging failure must not replay an accepted notification or a committed worker effect.
    }
  }
  async run(signal: AbortSignal): Promise<void> {
    if (this.running) throw new Error('Listener is already running')
    this.running = true
    const scanStop = new AbortController()
    let scans: Promise<PromiseSettledResult<void>> | undefined
    let superseded = false
    let retirement: Promise<void> | undefined
    const retireDeployment = () => {
      superseded = true
      scanStop.abort()
      return (retirement ??= this.drain(signal))
    }
    try {
      while (!signal.aborted) {
        try {
          await this.journal.initialize()
          if (await this.options.state.superseded()) {
            superseded = true
            break
          }
          // Observe scan failures while in-flight execution still owns this session.
          scans ??= Promise.allSettled([this.compensation.run(AbortSignal.any([signal, scanStop.signal]))]).then(
            ([result]) => result,
          )
          await this.retireKnown()
          const lease = await this.options.state.acquire(randomUUID(), this.timing.leaseMs)
          if (lease) {
            const loss = await this.session(lease, signal, retireDeployment)
            if (loss && !signal.aborted && !superseded)
              this.options.host.report(loss.error, 'scale-set-session', loss.context)
          }
        } catch (error) {
          if (signal.aborted && error instanceof AggregateError) throw error
          // retireSession checks the deployment in a fresh transaction after the old snapshot rolls back.
          if (!signal.aborted && !(superseded && lostOwnership(error)))
            this.options.host.report(error, 'listener-session')
        }
        if (superseded) break
        if (!signal.aborted) await this.wait(signal)
      }
    } finally {
      scanStop.abort()
      try {
        if (superseded) {
          // A pending scan must not delay retirement of independent owners.
          const closing = retirement ?? this.drain(signal)
          const [, scan] = await Promise.all([Promise.allSettled([closing]), scans])
          if (scan?.status === 'rejected') this.options.host.report(scan.reason, 'compensation-retirement')
          await closing
          // A scan may return a reader after the first drain has finished.
          await this.drain(signal)
        } else {
          await scans?.then((scan) => {
            if (scan.status === 'rejected') throw scan.reason
          })
        }
      } finally {
        this.running = false
      }
    }
  }
  private async drain(signal: AbortSignal): Promise<void> {
    let backoff = this.timing.tickMs
    for (;;) {
      const results = await Promise.allSettled([
        this.retireKnown(),
        this.compensation.close(),
        this.options.host.close?.(),
      ])
      const failures = results.flatMap((result) => (result.status === 'rejected' ? [result.reason] : []))
      if (!failures.length) return
      const error = new AggregateError(failures, 'Superseded Listener retirement remains pending')
      if (signal.aborted) throw error
      this.options.host.report(error, 'listener-retirement')
      try {
        await delay(backoff, undefined, { signal })
      } catch {
        throw error
      }
      backoff = Math.min(backoff * 2, 60000)
    }
  }
  private async session(
    lease: ExecutionLease,
    external: AbortSignal,
    retireDeployment: () => Promise<void>,
  ): Promise<{ error: unknown; context: ScaleSetFailure } | void> {
    let lostSetContext: ScaleSetFailure | undefined
    const stop = new AbortController(),
      signal = AbortSignal.any([external, stop.signal]),
      report = (operation: string) => (error: unknown, context?: ScaleSetFailure) => {
        if (context && (context.stage === 'close' || !lostOwnership(error)))
          return this.options.host.report(error, operation, context)
        if (signal.aborted) return
        if (lostOwnership(error)) {
          lostSetContext = context
          stopError = error
          stop.abort()
        } else this.options.host.report(error, operation)
      },
      session: Session = {
        reportScaleSet: report('scale-set-session'),
        setWork: new ScaleSetWork(),
        planning: new WorkQueue(8, report('label-capacity-balance')),
        execution: new WorkQueue(32, report('allocation-work')),
        lease,
        recoveryAfter: '',
        runtimes: new Map(),
        current: new Map(),
        discoveryAt: 0,
        discoveryPending: false,
      }
    let stopError: unknown, failure: unknown
    let failed = false
    const renewal = (async () => {
      try {
        while (!signal.aborted) {
          await delay(Math.floor(this.timing.leaseMs / 3), undefined, { signal })
          await this.options.state.renew(lease, this.timing.leaseMs)
        }
      } catch (error) {
        if (!signal.aborted) {
          stopError = error
          stop.abort()
          if (!lostOwnership(error)) this.options.host.report(error, 'listener-renewal')
        }
      }
    })()
    try {
      while (!signal.aborted) {
        try {
          this.receivedDuringCycle = false
          session.discoveryChanged = false
          await this.cycle(session, signal)
          try {
            await this.credentials.step(lease)
          } catch (error) {
            if (lostOwnership(error)) throw error
            this.options.host.report(error, 'credential-collection')
          }
        } catch (error) {
          if (lostOwnership(error)) throw error
          if (!signal.aborted) this.options.host.report(error, 'listener-cycle')
        }
        // A webhook or catalog can arrive after the snapshot but before wait installs its callback.
        if (!signal.aborted && !this.receivedDuringCycle && !(session.waitingForDiscovery && session.discoveryChanged))
          await this.wait(signal)
      }
      if (stopError) throw stopError
    } catch (error) {
      failure = error
      failed = true
    } finally {
      stop.abort()
      await renewal
      for (const runtime of session.runtimes.values()) this.retiring.add(runtime)
      const results = await Promise.allSettled([
        session.planning.close(),
        session.execution.close(),
        this.retireSession(retireDeployment),
      ])
      const failures = results.flatMap((result) => (result.status === 'rejected' ? [result.reason] : []))
      if (failures.length) {
        if (failed) failures.unshift(failure)
        failure =
          failures.length === 1 ? failures[0] : new AggregateError(failures, 'Listener work retirement is incomplete')
        failed = true
      }
    }
    // Retirement checks the generation after the failed transaction has rolled back.
    if (lostSetContext && failure === stopError) return { error: failure, context: lostSetContext }
    if (failed) throw failure
  }
  private async retireSession(retireDeployment: () => Promise<void>): Promise<void> {
    let superseded: boolean
    try {
      superseded = await this.options.state.superseded()
    } catch (error) {
      try {
        await this.retireKnown()
      } catch (retirement) {
        throw new AggregateError([error, retirement], 'Listener retirement and deployment observation failed')
      }
      throw error
    }
    if (superseded) await retireDeployment()
    else await this.retireKnown()
  }
  private async retireKnown(): Promise<void> {
    const failures: unknown[] = []
    // Failed handles survive the session; do not acquire a new lease before retirement succeeds.
    for (const runtime of this.retiring) {
      let retired = true
      try {
        await runtime.sets?.close()
        await runtime.pool.close()
      } catch (error) {
        retired = false
        failures.push(error)
      }
      try {
        await runtime.backend.close()
      } catch (error) {
        retired = false
        failures.push(error)
      }
      if (retired) this.retiring.delete(runtime)
    }
    if (failures.length) throw new AggregateError(failures, 'Listener credential retirement is incomplete')
  }
  private async runtime(session: Session, key: string, scope: ExecutionScope): Promise<Runtime> {
    let runtime = session.runtimes.get(key)
    if (!runtime) {
      const backend = await this.options.host.backend(decodeScope(scope), { ...session.lease })
      runtime = {
        backend,
        pool: new WorkerPool(
          this.journal,
          key,
          async () => backend,
          this.worker,
          (event) => this.observe(event),
          { queue: session.execution, wake: () => this.wake?.() },
        ),
      }
      session.runtimes.set(key, runtime)
    }
    return runtime
  }
  private async cycle(session: Session, signal: AbortSignal): Promise<void> {
    const { lease } = session
    const recovery = await this.journal.activeScopes(lease, session.recoveryAfter)
    session.recoveryAfter = recovery.after
    signal.throwIfAborted()
    this.options.host.recovery?.step(lease, signal)
    const first = session.setWork.inboxRead === 0
    const started = first ? Date.now() : 0
    if (!first) session.setWork.inboxRead++
    const records = await this.options.state.recover(lease, 100000, first ? ['wake/'] : ['notice/', 'wake/'])
    const wakes = records.filter((row) => row.key.startsWith('wake/'))
    const settled = new Set<StateRecord>()
    for (const row of wakes) this.validateWake(row)
    const inventory = wakes.filter((row) => {
        const hint = row.payload as { installationId: number; accountId: number; repositoryId: number }
        return (
          hint.repositoryId === 0 ||
          ![...session.current.values()].some(
            (scope) =>
              scope.installation.id === hint.installationId &&
              scope.installation.account.id === hint.accountId &&
              repositories(scope).includes(hint.repositoryId),
          )
        )
      }),
      refresh = Date.now() >= session.discoveryAt
    if (refresh || session.discoveryPending || inventory.length) {
      const discovery = await this.options.host
          .discover({ ...lease }, signal, {
            refresh,
            onProgress: (stage, elapsedMs, installation) => {
              if (signal.aborted) return
              session.discoveryChanged = true
              if (session.waitingForDiscovery) this.wake?.()
              if (stage === 'index' || session.waitingForDiscovery)
                this.observe({ event: 'ci-listener-discovery', level: 'info', stage, elapsedMs, installation })
            },
            wakes: inventory.map((row) => {
              const hint = row.payload as { installationId: number; accountId: number; repositoryId: number }
              return {
                key: row.key,
                version: row.version,
                installationId: hint.installationId,
                accountId: hint.accountId,
                repositoryId: hint.repositoryId,
              }
            }),
          })
          .catch(async (error) => {
            signal.throwIfAborted()
            if (lostOwnership(error) || error instanceof StateConflict || error instanceof StateCorrupt) throw error
            for (const { record, scope } of recovery.rows) {
              let runtime: Runtime
              try {
                runtime = await this.runtime(session, record.key, scope)
              } catch (failure) {
                signal.throwIfAborted()
                if (lostOwnership(failure) || failure instanceof StateCorrupt) throw failure
                this.options.host.report(failure, 'scope-backend')
                continue
              }
              // Discovery can fail while an original Box is ready for cleanup.
              session.planning.enqueue(record.key, 'recovery/' + record.version, () =>
                runtime.pool.balanceScaleSets(lease, [], closedCapacity, signal),
              )
            }
            throw error
          }),
        scopes: ExecutionScope[] = [],
        rejected = new Set<string>(),
        targets = new Map<string, string>(),
        next = new Map<string, ExecutionScope>()
      for (const definition of discovery.scopes) {
        try {
          scopes.push(decodeScope(definition))
        } catch (error) {
          if (typeof definition?.binding === 'string') rejected.add(definition.binding)
          this.options.host.report(error, 'scope-definition')
        }
      }
      for (const scope of scopes) {
        for (const repository of repositories(scope)) {
          const target = `${scope.installation.id}/${repository}`
          const previous = targets.get(target)
          if (previous !== undefined) {
            rejected.add(previous)
            rejected.add(scope.binding)
            this.options.host.report(
              new Error('Current CI scopes overlap an installation repository'),
              'scope-definition',
            )
          }
          targets.set(target, scope.binding)
        }
      }
      for (const scope of scopes) {
        if (rejected.has(scope.binding)) continue
        const key = scopeKey(scope)
        try {
          if (!session.current.has(key)) {
            await this.journal.define(lease, scope)
            if (session.runtimes.has(key)) {
              // Reopening a scope invalidates drain effects queued against its earlier version.
              const { record } = await this.journal.scope(lease, key)
              await this.options.state.commit(lease, [{ key, expected: record.version, payload: record.payload }])
            }
          }
          next.set(key, scope)
        } catch (error) {
          if (lostOwnership(error) || error instanceof StateCorrupt || error instanceof StateConflict) throw error
          rejected.add(scope.binding)
          this.options.host.report(error, 'scope-definition')
        }
      }
      for (const [key, scope] of next) if (rejected.has(scope.binding)) next.delete(key)
      session.current = next
      session.discoveryPending = discovery.pending
      session.unresolved = discovery.ready ? new Map() : discovery.unresolved
      if (refresh) session.discoveryAt = Date.now() + this.timing.discoveryMs
      for (const completed of discovery.completed) {
        const wake = inventory.find((row) => row.key === completed.key && row.version === completed.version)
        if (
          !wake ||
          !object(wake.payload) ||
          wake.payload.installationId !== completed.installationId ||
          wake.payload.accountId !== completed.accountId ||
          wake.payload.repositoryId !== completed.repositoryId
        )
          throw new StateCorrupt()
        await this.settle(lease, wake)
        settled.add(wake)
      }
    }
    session.savedSets ??= await ScaleSetController.recover(this.options.state, lease)
    // Startup discovery can overlap a queued webhook delivered to another replica.
    // Take the first job snapshot as late as possible, before opening recovered sessions.
    let queued = records.filter((row) => row.key.startsWith('notice/'))
    if (first) {
      session.setWork.inboxRead++
      queued = await this.options.state.recover(lease, 100000, ['notice/'])
      if (wakes.length + queued.length > 100000) throw new StateCorrupt()
      this.observe({
        event: 'ci-listener-inbox',
        level: 'info',
        queued: queued.length,
        elapsedMs: Date.now() - started,
      })
    }
    const jobs = queued.map(pendingJob)
    session.waitingForDiscovery =
      session.discoveryPending &&
      (inventory.some(({ payload }) => object(payload) && positive(payload.repositoryId)) ||
        (jobs.length > 0 && !session.current.size) ||
        recovery.rows.some(({ record }) => !session.current.has(record.key)))
    const scopes = new Map(recovery.rows.map((row) => [row.record.key, row.scope]))
    const recovering = new Set(scopes.keys())
    for (const key of [...session.savedSets.keys(), ...session.runtimes.keys()]) {
      const current = session.current.get(key)
      if (current) scopes.set(key, current)
    }
    for (const [key, scope] of jobs.length ? session.current : []) {
      if (jobs.some((job) => matches(scope, job))) scopes.set(key, scope)
    }
    for (const [key, scope] of scopes) {
      signal.throwIfAborted()
      try {
        const notices: { row: StateRecord; label: string }[] = []
        if (session.current.has(key)) {
          for (const job of jobs) {
            if (!matches(scope, job)) continue
            const row = job.record
            const label = noticeLabel(row, this.worker.labels)
            if (label) notices.push({ row, label })
            else await this.settle(lease, row)
          }
        }
        const saved = session.savedSets?.get(key)
        if (!recovering.has(key) && !saved && !notices.length && !session.runtimes.has(key)) continue
        const runtime = await this.runtime(session, key, scope)
        await this.scheduleScaleSets(session, key, scope, runtime, notices, saved, signal, recovering.has(key))
      } catch (error) {
        signal.throwIfAborted()
        if (lostOwnership(error) || error instanceof StateCorrupt) throw error
        this.options.host.report(error, 'scope-backend')
      }
    }
    signal.throwIfAborted()
    for (const wake of wakes)
      if (!settled.has(wake) && object(wake.payload) && positive(wake.payload.repositoryId)) {
        const hint = wake.payload
        if (
          [...session.current.values()].some(
            (scope) =>
              scope.installation.id === hint.installationId &&
              scope.installation.account.id === hint.accountId &&
              repositories(scope).includes(hint.repositoryId as number),
          )
        )
          await this.settle(lease, wake)
      }
    for (const [key, runtime] of session.runtimes) {
      if (session.current.has(key) || (await this.journal.scope(lease, key)).active) continue
      if (runtime.sets) {
        await runtime.sets.close()
        session.savedSets = undefined
      }
      await runtime.pool.close()
      await runtime.backend.close()
      session.runtimes.delete(key)
    }
  }
  private async scheduleScaleSets(
    session: Session,
    key: string,
    scope: ExecutionScope,
    runtime: Runtime,
    notices: readonly { row: StateRecord; label: string }[],
    saved: SavedScaleSets | undefined,
    signal: AbortSignal,
    recovering: boolean,
  ) {
    const current = session.current.has(key)
    // An incomplete inventory permits recovery of existing Boxes but cannot prove revocation.
    const drain =
      !current && session.unresolved !== undefined && session.unresolved.get(scope.binding) !== scope.generation
    const policy = (signal: AbortSignal) => this.options.capacity.resolve({ scope, lease: session.lease, signal })
    if (current && !runtime.sets) {
      const backend = runtime.backend
      const controller = new ScaleSetController(
        this.options.state,
        session.lease,
        scope,
        this.worker.labels,
        this.journal,
        session.setWork,
        {
          service: backend.scaleSets,
          charged: (id) => runtime.pool.chargedInSet(id),
          creationReady: (label) => !backend.creationRejection?.() && runtime.pool.creationReady(label),
          releaseSupply: (row) => runtime.pool.releaseSupply(row),
          authority: backend.scaleSetAuthority.bind(backend),
          policy,
          observe: (event) => this.observe(event),
          report: session.reportScaleSet,
          wake: () => this.wake?.(),
        },
        signal,
      )
      runtime.sets = controller
    }
    if (!current && runtime.sets) {
      await runtime.sets.close()
      runtime.sets = undefined
      runtime.workersRestored = false
      session.savedSets = undefined
    }
    if (current && runtime.sets) {
      // Observe the first snapshot before opening a recovered session, even if worker recovery blocks.
      const rejection = runtime.backend.creationRejection?.()
      runtime.sets.observe(rejection ? [] : notices)
      for (const label of saved?.active ?? []) runtime.sets.restoreLabel(label)
      if (recovering && !runtime.workersRestored) {
        await runtime.sets.restoreWorkers()
        runtime.workersRestored = true
      }
      if (saved) {
        runtime.sets.restoreIdle(saved.idle)
        session.savedSets?.delete(key)
      }
      if (rejection) {
        for (const { row } of notices) await rejectQueuedJob(this.options.state, session.lease, row, rejection)
      }
    }
    const targets = runtime.sets?.targets() ?? []
    const demand = targets.some((target) => target.assigned > 0)
    if (!recovering && !demand) return
    const activity = await this.journal.scope(session.lease, key)
    if (!activity.active && !demand) return
    session.planning.enqueue(
      key,
      JSON.stringify([current, drain, activity.record.version, ...targets.map((target) => target.check.version)]) +
        activity.activity.version,
      async () => {
        let capacity = closedCapacity
        if (demand) {
          try {
            capacity = captureCapacity(await policy(signal))
          } catch (error) {
            signal.throwIfAborted()
            if (lostOwnership(error)) throw error
            this.options.host.report(error, 'scale-set-capacity')
          }
        }
        await runtime.pool.balanceScaleSets(
          session.lease,
          targets,
          capacity,
          signal,
          drain ? { key: activity.record.key, version: activity.record.version } : undefined,
        )
      },
    )
  }
  private validateWake(row: StateRecord): void {
    const value = row.payload
    if (
      !object(value) ||
      !positive(value.installationId) ||
      !positive(value.accountId) ||
      !Number.isSafeInteger(value.repositoryId) ||
      (value.repositoryId as number) < 0 ||
      row.key !== `wake/${value.installationId}/${value.repositoryId}`
    )
      throw new StateCorrupt()
  }
  private async settle(lease: ExecutionLease, row: StateRecord): Promise<void> {
    try {
      await this.options.state.commit(lease, [{ key: row.key, expected: row.version }])
    } catch (error) {
      if (!(error instanceof StateConflict)) throw error
    }
  }
  private async wait(signal: AbortSignal): Promise<void> {
    if (signal.aborted) return
    await new Promise<void>((resolve) => {
      const finish = () => {
          clearTimeout(timer)
          signal.removeEventListener('abort', finish)
          if (this.wake === finish) this.wake = undefined
          resolve()
        },
        timer = setTimeout(finish, this.timing.tickMs)
      this.wake = finish
      signal.addEventListener('abort', finish, { once: true })
      if (signal.aborted) finish()
    })
  }
}
