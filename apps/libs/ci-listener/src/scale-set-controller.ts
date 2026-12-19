/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { randomUUID } from 'node:crypto'
import { CapacityPolicy } from './capacity'
import { AllocationRow, ExecutionJournal } from './execution/journal'
import { ExecutionScope, object, positive, retryCapacity, scopeKey } from './execution/model'
import { GitHubRequestError } from './github'
import { parseJitRunnerName } from './jit-runner-name'
import { parseResourceLabels, selectRunnerLabels } from './resource-labels'
import { ScaleSetDiagnostics, ScaleSetEvent, ScaleSetFailure } from './scale-set-diagnostics'
import {
  ActionsScaleSets,
  isRequestIdText,
  ScaleSetRemoved,
  ScaleSetSession,
  SetIdentity,
  SetMessage,
} from './scale-set-client'
import { LeaseLost, StateConflict, StateCorrupt, StateRecord } from './state/database'
import { ExecutionLease, ListenerState, StateChange, StateCheck } from './state/store'

/** One owner-wide limit for account setup and message processing. Network waits release their permit. */
export class ScaleSetWork {
  /** Incremented before the owner opens each durable inbox snapshot. */
  inboxRead = 0
  private active = 0
  private readonly staleLanes = new Set<object>()
  private refreshing = false
  private refreshAfter = 0
  deferStatistics(until: number): void {
    this.refreshAfter = Math.max(this.refreshAfter, until)
  }
  cancelStatisticsRefresh(lane: object): void {
    this.staleLanes.delete(lane)
  }
  async refreshStatistics<T>(lane: object, read: () => Promise<T>): Promise<T | undefined> {
    // Polls may return in the same order each time. Give each stale lane a turn.
    this.staleLanes.add(lane)
    if (this.refreshing || Date.now() < this.refreshAfter || this.staleLanes.values().next().value !== lane)
      return undefined
    this.staleLanes.delete(lane)
    this.refreshing = true
    try {
      return await read()
    } finally {
      this.refreshing = false
      this.deferStatistics(Date.now() + 5000)
    }
  }
  private readonly waiting: (() => void)[] = []
  constructor(private readonly limit = 8) {}
  async run<T>(signal: AbortSignal, task: () => Promise<T>): Promise<T> {
    signal.throwIfAborted()
    if (this.active >= this.limit) await new Promise<void>((resolve) => this.waiting.push(resolve))
    else this.active++
    try {
      signal.throwIfAborted()
      return await task()
    } finally {
      const next = this.waiting.shift()
      if (next) next()
      else this.active--
    }
  }
}
export interface ScaleTarget {
  id: number
  labels: string[]
  assigned: number
  held: number
  check: StateCheck
  delivery: { covered: number; waitingForDispatch: boolean; offline: boolean; candidates?: Set<string>; spent?: number }
}
// Reuse the same object while the first notice remains and no new job arrives.
// A changed reference invalidates a poll or retirement check already in flight.
interface QueuedJob {
  key: string
  replaced?: boolean
}
interface Lane {
  label: string
  idleCheck: boolean
  target?: ScaleTarget
  idlePoll?: AbortController
  stalled?: QueuedJob
  task: Promise<void>
}
export interface SavedScaleSets {
  active: string[]
  idle: string[]
}
type AcquisitionPhase = 'requested' | 'accepted' | 'verify'
type PendingRequest = {
  id: string
  phase: AcquisitionPhase
}
interface SetRecord {
  name: string
  set: number | null
  retiring: boolean
  checkingInbox: boolean
  deleteUnconfirmed: boolean
  assigned: number
  held: number
  pending: PendingRequest[]
  message: number | null
  session: string | null
}
type RetirementResult = { action: 'resume' | 'yield' | 'backoff' | 'deleted'; assigned?: number; row?: StateRecord }
// Limit outstanding acquisitions awaiting assignment, independently of running workers.
const acquisitionWindow = 1024
const statisticsIntervalMs = 50_000
const sessionLimit = 64

function parkedRegistration(name: string) {
  return { name, set: null, assigned: 0, held: 0, pending: [], message: null, session: null }
}

function hasCommitment(record: SetRecord): boolean {
  return record.retiring || record.held > 0 || record.assigned > 0 || record.pending.length > 0
}

// Assigned jobs can also be counted as acquired. Only the remainder can need a separate hold.
function unassignedAcquisitions(acquired: number | undefined, assigned: number): number {
  return acquired === undefined ? Infinity : Math.max(0, acquired - assigned)
}

function readRecord(row: StateRecord): SetRecord {
  const v = row.payload
  if (
    row.schema !== 1 ||
    !object(v) ||
    typeof v.name !== 'string' ||
    !/^boxlite-[a-f0-9]{32}$/.test(v.name) ||
    !(v.set === null || positive(v.set)) ||
    !(v.retiring === undefined || typeof v.retiring === 'boolean') ||
    !(
      v.checkingInbox === undefined ||
      v.checkingInbox === false ||
      (v.checkingInbox === true && v.retiring === true)
    ) ||
    !(v.deleteUnconfirmed === undefined || typeof v.deleteUnconfirmed === 'boolean') ||
    !Number.isSafeInteger(v.assigned) ||
    (v.assigned as number) < 0 ||
    !(Number.isSafeInteger(v.held) && (v.held as number) >= 0) ||
    !(
      Array.isArray(v.pending) &&
      v.pending.length <= acquisitionWindow &&
      v.pending.every(
        (job): job is PendingRequest =>
          object(job) &&
          isRequestIdText(job.id) &&
          (job.phase === 'requested' || job.phase === 'accepted' || job.phase === 'verify'),
      ) &&
      new Set(v.pending.map((job) => job.id)).size === v.pending.length
    ) ||
    (v.retiring === true && (v.set === null || v.assigned !== 0 || v.held !== 0 || v.pending.length !== 0)) ||
    !(v.session == null || (typeof v.session === 'string' && /^[a-f\d-]{36}$/i.test(v.session))) ||
    !(v.message === null || (Number.isSafeInteger(v.message) && (v.message as number) >= 0))
  )
    throw new StateCorrupt()
  return {
    name: v.name,
    retiring: v.retiring === true,
    checkingInbox: v.checkingInbox === true,
    deleteUnconfirmed: v.deleteUnconfirmed === true,
    set: positive(v.set) ? v.set : null,
    assigned: v.assigned as number,
    held: v.held as number,
    pending: v.pending as SetRecord['pending'],
    message: v.message as number | null,
    session: typeof v.session === 'string' ? v.session : null,
  }
}
interface SetHost {
  service: ActionsScaleSets
  creationReady(label: string): boolean
  charged(id: number): number
  releaseSupply(row: AllocationRow): void
  authority(signal: AbortSignal, purpose?: 'open'): Promise<ReadonlySet<string>>
  policy(signal: AbortSignal): Promise<CapacityPolicy>
  observe?(event: ScaleSetEvent): void
  report(error: unknown, context: ScaleSetFailure): void
  wake(): void
}
export class ScaleSetController {
  private readonly stop = new AbortController()
  private readonly lanes = new Map<string, Lane>()
  private readonly confirmed = new Map<string, ScaleTarget>()
  private demand = new Map<string, QueuedJob>()
  private readonly availableJobs = new Set<string>()
  private observedNotices = new Set<string>()
  private readonly inboxChecks = new Map<
    string,
    { after: number; expected?: QueuedJob; finish(matches: boolean): void }
  >()
  private readonly idleRetries = new Set<string>()
  private readonly recovering = new Set<string>()
  private readonly idleChecks = new Map<string, number>()
  private readonly waiting = new Map<string, number>()
  private readonly cooling = new Map<string, NodeJS.Timeout>()
  private readonly prefix: string
  private readonly signal: AbortSignal
  constructor(
    private readonly state: ListenerState,
    private readonly lease: ExecutionLease,
    private readonly scope: ExecutionScope,
    private readonly labels: readonly string[],
    private readonly journal: ExecutionJournal,
    private readonly work: ScaleSetWork,
    private readonly host: SetHost,
    lifetime: AbortSignal,
  ) {
    this.prefix = 'scale-set/' + scopeKey(scope).slice(6) + '/'
    this.signal = AbortSignal.any([this.stop.signal, lifetime])
  }
  targets(): ScaleTarget[] {
    if (this.signal.aborted) return []
    const active: ScaleTarget[] = []
    for (const [label, target] of this.confirmed) {
      const { offline, covered, waitingForDispatch, candidates } = target.delivery
      if (offline && covered >= target.assigned && !waitingForDispatch) {
        // A durable release can reopen uncovered demand without another poll.
        if (!candidates?.size) this.confirmed.delete(label)
      } else active.push(target)
    }
    return active
  }
  /** A shutdown can interrupt an idle drain before either retirement write. */
  static async recover(state: ListenerState, lease: ExecutionLease): Promise<Map<string, SavedScaleSets>> {
    const saved = new Map<string, SavedScaleSets>()
    let after = ''
    for (;;) {
      const page = await state.scan(lease, { prefix: 'scale-set/', after, limit: 100 })
      for (const row of page) {
        const record = readRecord(row)
        const match = /^scale-set\/([a-f0-9]{64})\/([^/]+)$/.exec(row.key)
        if (!match || !selectRunnerLabels([match[2]], [])) throw new StateCorrupt()
        const active = hasCommitment(record)
        if (!active && !record.set) continue
        const key = 'scope/' + match[1]
        const labels = saved.get(key) ?? { active: [], idle: [] }
        if (active) labels.active.push(match[2])
        else labels.idle.push(match[2])
        saved.set(key, labels)
      }
      if (page.length < 100) return saved
      after = page[page.length - 1].key
    }
  }
  private async workerLabels(): Promise<Map<number, string>> {
    const labels = new Map<number, string>()
    let after = ''
    do {
      const page = await this.journal.workers(this.lease, scopeKey(this.scope), after)
      for (const { value } of page.rows) {
        const supply = value.supply
        if (!supply?.scaleSet) continue
        const selected = parseResourceLabels(supply.labels)
        if (!selected) throw new StateCorrupt()
        labels.set(supply.scaleSet, selected.label)
      }
      after = page.after
    } while (after)
    return labels
  }
  async restoreWorkers(): Promise<void> {
    for (const label of (await this.workerLabels()).values()) this.restoreLabel(label)
  }
  /** Workflow job observations own the durable inbox. Scale-set request IDs only identify acquisitions. */
  observe(notices: readonly { row: StateRecord; label: string }[]): void {
    const previous = this.demand
    const keys = new Set<string>()
    this.demand = new Map()
    for (const { row, label } of notices) {
      keys.add(row.key)
      if (!this.demand.has(label)) {
        const first = previous.get(label)
        this.demand.set(label, first?.key === row.key ? first : { key: row.key })
      }
      if (!this.observedNotices.has(row.key)) {
        const first = this.demand.get(label)
        if (first && first === previous.get(label)) this.demand.set(label, { ...first })
        this.lanes.get(label)?.idlePoll?.abort()
        if (this.idleRetries.delete(label)) {
          clearTimeout(this.cooling.get(label))
          this.cooling.delete(label)
        }
      }
    }
    for (const [label, lane] of this.lanes)
      if (lane.stalled && lane.stalled !== this.demand.get(label)) lane.idlePoll?.abort()
    for (const [label, check] of this.inboxChecks)
      if (this.work.inboxRead > check.after) check.finish(this.demand.get(label) === check.expected)
    this.observedNotices = keys
    for (const label of this.demand.keys()) if (!previous.has(label)) this.queue(label)
    for (const label of this.waiting.keys()) if (!this.needsSession(label)) this.waiting.delete(label)
  }
  private needsSession(label: string) {
    return this.demand.has(label) || this.availableJobs.has(label) || this.recovering.has(label)
  }
  restoreLabel(label: string): void {
    this.recovering.add(label)
    this.queue(label)
  }
  restoreIdle(labels: readonly string[]): void {
    for (const label of labels) {
      if (!this.needsSession(label)) this.queue(label, 0, true)
    }
  }
  private queue(label: string, failures = 0, idleCheck = false) {
    this.idleChecks.delete(label)
    if (this.lanes.has(label) || this.waiting.has(label) || this.cooling.has(label) || this.signal.aborted) return
    const queue = idleCheck ? this.idleChecks : this.waiting
    queue.set(label, failures)
    this.openNext()
  }
  private openNext() {
    // Background checks must not make each other yield or take the last slot from a new notice.
    const idleCheck = !this.waiting.size
    if (this.signal.aborted || this.lanes.size >= (idleCheck ? sessionLimit - 1 : sessionLimit)) return
    const queue = idleCheck ? this.idleChecks : this.waiting
    const next = queue.entries().next()
    if (next.done) return
    const [label, failures] = next.value
    queue.delete(label)
    if (idleCheck) this.recovering.add(label)
    const selection = selectRunnerLabels([label], this.labels)
    if (!selection) throw new StateCorrupt()
    const lane: Lane = { label, idleCheck, task: Promise.resolve() }
    this.lanes.set(label, lane)
    const log = new ScaleSetDiagnostics(
      {
        scope: scopeKey(this.scope),
        organization: this.scope.organization,
        installation: this.scope.installation.id,
        label,
        scaleSet: null,
        messageId: null,
      },
      this.host.observe,
    )
    let parked = false
    lane.task = this.listen(lane, [...selection.labels], failures, log)
      .then((idle) => {
        parked = idle
      })
      .catch((error) => {
        if (!this.signal.aborted) this.host.report(error, log.failure(error))
      })
      .finally(() => {
        this.lanes.delete(label)
        if (parked) {
          this.confirmed.delete(label)
          // A notice can arrive or an idle retry can expire while the old session is closing.
          if (!this.signal.aborted && !this.cooling.has(label) && this.needsSession(label)) this.waiting.set(label, 0)
        }
        this.openNext()
      })
  }
  private retryAfter(lane: Lane, deadline: number, failures: number) {
    const { label } = lane
    const schedule = () => {
      if (this.signal.aborted) return
      const wait = Math.max(0, Math.min(deadline - Date.now(), 2_147_483_647))
      this.cooling.set(
        label,
        setTimeout(() => {
          if (Date.now() < deadline) return schedule()
          this.cooling.delete(label)
          this.idleRetries.delete(label)
          // A canceled job can disappear during backoff. Its provider cooldown still applies to a later wake.
          if (this.needsSession(label)) {
            const idle = lane.idleCheck && !this.demand.has(label) && !this.availableJobs.has(label)
            this.queue(label, failures, idle)
          }
        }, wait),
      )
    }
    schedule()
  }
  async close() {
    this.stop.abort()
    this.confirmed.clear()
    for (const timer of this.cooling.values()) clearTimeout(timer)
    this.cooling.clear()
    await Promise.all([...this.lanes.values()].map((lane) => lane.task))
  }
  private async drainRemoved(id: number) {
    let after = '',
      active = false
    do {
      const page = await this.journal.workers(this.lease, scopeKey(this.scope), after)
      for (const row of page.rows) {
        if (row.value.supply?.scaleSet !== id) continue
        active = true
        // A runner that never received a JIT cannot have taken a job. In-flight
        // delivery and running jobs keep their original identity and normal recovery.
        if (!row.value.closing && row.value.delivery === 'none')
          await this.journal.advance(this.lease, row.record.key, row.record.version, { closing: true })
      }
      after = page.after
    } while (after)
    if (active) this.host.wake()
    return !active
  }
  private async withdrawCanceled(id: number, canceled: number, target: number, check: StateCheck) {
    let after = '',
      charged = 0
    const candidates: { key: string; version: string }[] = []
    do {
      const page = await this.journal.workers(this.lease, scopeKey(this.scope), after)
      for (const row of page.rows) {
        if (row.value.supply?.scaleSet !== id || row.value.closing || row.value.box.phase === 'absent') continue
        charged++
        if (
          candidates.length < canceled &&
          row.value.box.phase === 'none' &&
          row.value.runner.phase === 'none' &&
          !row.value.effect
        )
          candidates.push(row.record)
      }
      after = page.after
    } while (after)
    for (const candidate of candidates.slice(0, Math.max(0, charged - target))) {
      // No external side effect was dispatched. The allocation CAS races safely
      // with the Box-create intent, and the target fence protects newer demand.
      const absent = await this.journal.advance(
        this.lease,
        candidate.key,
        candidate.version,
        {
          closing: true,
          box: { phase: 'absent', id: null },
          runner: { phase: 'absent', id: null },
        },
        [check],
      )
      this.host.releaseSupply(absent)
    }
  }
  private async retrySlots(id: number, assigned: number, held: number) {
    const key = scopeKey(this.scope)
    const { activity } = await this.journal.scope(this.lease, key)
    let after = '',
      allocated = 0,
      reserved = 0
    do {
      const page = await this.journal.workers(this.lease, key, after)
      for (const { value } of page.rows) {
        if (value.supply?.scaleSet !== id) continue
        const capacity = retryCapacity(value)
        if (capacity !== 'unavailable') allocated++
        if (capacity === 'reserved') reserved++
      }
      after = page.after
    } while (after && (allocated < assigned + held || reserved < held))
    return {
      available: Math.min(reserved, Math.max(0, allocated - assigned)),
      activity,
    }
  }
  private async offerPolicy(id: number, outstanding: number, signal: AbortSignal): Promise<CapacityPolicy> {
    const policy = await this.host.policy(signal)
    // Already assigned work has first claim on shared quota even if its Box
    // reservation has not committed yet. Apply that margin at the quota CAS.
    let after = ''
    while (outstanding > 0) {
      const page = await this.journal.workers(this.lease, scopeKey(this.scope), after)
      for (const row of page.rows) {
        if (row.value.supply?.scaleSet === id && !row.value.closing && row.value.box.phase !== 'absent') outstanding--
      }
      if (!page.after) break
      after = page.after
    }
    if (outstanding <= 0) return policy
    return {
      ...policy,
      limits: policy.limits.map((limit) => ({
        ...limit,
        maximum: limit.maximum === null ? null : Math.max(0, limit.maximum - outstanding),
      })),
    }
  }
  private async registration(key: string): Promise<StateRecord> {
    let [row] = await this.state.read([key], this.lease)
    if (!row)
      [row] = await this.state.commit(this.lease, [
        {
          key,
          expected: null,
          payload: parkedRegistration('boxlite-' + randomUUID().replaceAll('-', '')),
        },
      ])
    return row
  }
  private async inspect(label: string, set: SetIdentity, labels: string[], signal: AbortSignal) {
    const inspection = await this.host.service.inspectRetirement(set, labels, signal)
    // An empty poll only means no message arrived. Keep the label eligible across a session handoff.
    if (inspection.available === 0) this.availableJobs.delete(label)
    else if (inspection.available) this.availableJobs.add(label)
    return inspection
  }
  private async recordWork(set: number, runner: SetMessage['worked'][number]): Promise<void> {
    const id = parseJitRunnerName(runner.name)
    if (!id) return
    const key = 'worker/' + id
    const allocation = await this.journal.allocation(this.lease, key)
    if (!allocation) return
    const { value, record } = allocation
    // After a delivered worker starts closing, cleanup already accounts for its work.
    // A JIT with an uncertain delivery still needs the runner's evidence.
    if (
      value.scope !== scopeKey(this.scope) ||
      value.supply?.scaleSet !== set ||
      value.runner.id !== runner.id ||
      value.runner.phase !== 'known' ||
      value.runner.worked ||
      (value.closing && value.delivery === 'done')
    )
      return
    try {
      await this.journal.advance(this.lease, key, record.version, { runner: { ...value.runner, worked: true } })
    } catch (error) {
      if (!(error instanceof StateConflict)) throw error
      const current = await this.journal.allocation(this.lease, key)
      if (!current || (current.value.closing && current.value.delivery === 'done')) return
      throw error
    }
  }
  private async start(lane: Lane, labels: string[], signal: AbortSignal, log: ScaleSetDiagnostics) {
    const { label } = lane
    const key = this.prefix + label
    // A rescan can overlap parking. Check the durable ID before opening a cold connection.
    const saved = lane.idleCheck ? (await this.state.read([key], this.lease))[0] : undefined
    const idle = saved && readRecord(saved)
    if (lane.idleCheck && !idle?.set) return undefined
    await log.during('authority', () => this.host.authority(signal, 'open'))
    let row = saved ?? (await this.registration(key))
    let previous = idle ?? readRecord(row)
    // No DELETE is issued from this phase. A successor restarts ordinary scheduling.
    if (previous.checkingInbox) {
      previous = { ...previous, retiring: false, checkingInbox: false }
      ;[row] = await this.state.commit(this.lease, [{ key, expected: row.version, payload: { ...previous } }])
    }
    const group = this.scope.runners.kind === 'repository' ? 1 : this.scope.runners.group
    log.context.scaleSet = previous.set
    let set
    let retryRetirement = false
    try {
      if (previous.set && (previous.retiring || this.availableJobs.has(label))) {
        const original = { name: previous.name, id: previous.set, group }
        const inspection = await log.during('resolve', () => this.inspect(label, original, labels, signal))
        retryRetirement = previous.retiring && inspection.drained
        set = original
      } else
        set = await log.during('resolve', () =>
          this.host.service.resolve(previous.name, group, labels, signal, previous.set ?? undefined),
        )
    } catch (error) {
      if (error instanceof ScaleSetRemoved && previous.set && (await this.drainRemoved(previous.set))) {
        this.availableJobs.delete(label)
        // An idle takeover must not create a replacement just because the exact ID is absent.
        const park = previous.retiring || previous.deleteUnconfirmed || lane.idleCheck
        await this.state.commit(this.lease, [
          {
            key,
            expected: row.version,
            payload: parkedRegistration(park ? previous.name : 'boxlite-' + randomUUID().replaceAll('-', '')),
          },
        ])
        if (park) return undefined
      }
      throw error
    }
    log.context.scaleSet = set.id
    if (previous.set !== null && previous.set !== set.id) throw new Error('Original scale set identity changed')
    if (!previous.set)
      [row] = await this.state.commit(this.lease, [
        { key, expected: row.version, payload: { ...previous, set: set.id } },
      ])
    await this.journal.check(this.lease)
    const session = await log.during('open', () => this.host.service.open(set.id, this.lease.owner, signal))
    return { row, session, set, id: set.id, retryRetirement, reused: previous.set !== null }
  }
  private nextInboxMatches({ label, stalled }: Lane, signal: AbortSignal): Promise<boolean> {
    signal.throwIfAborted()
    return new Promise((resolve) => {
      const finish = (matches: boolean) => {
        this.inboxChecks.delete(label)
        signal.removeEventListener('abort', abort)
        resolve(matches)
      }
      const abort = () => finish(false)
      this.inboxChecks.set(label, { after: this.work.inboxRead, expected: stalled, finish })
      signal.addEventListener('abort', abort, { once: true })
      this.host.wake()
    })
  }
  private async prepareRetirement(
    lane: Lane,
    row: StateRecord,
    set: SetIdentity,
    signal: AbortSignal,
  ): Promise<RetirementResult | { row: StateRecord; activity: StateRecord }> {
    const registration = readRecord(row)
    const activity = (await this.journal.scope(this.lease, scopeKey(this.scope))).activity
    if ((await this.workerLabels()).has(set.id)) return { action: 'resume' }
    if (this.waiting.size) return { action: 'yield' }
    if (this.demand.get(lane.label) !== lane.stalled) return { action: 'resume' }
    if (registration.retiring) return { row, activity }
    signal.throwIfAborted()
    return (await this.recordRetirement(row, activity, set.id, true)) ?? { action: 'resume' }
  }
  private async recordRetirement(row: StateRecord, activity: StateRecord, setId: number, checkingInbox: boolean) {
    const payload = { ...readRecord(row), retiring: true, checkingInbox }
    for (let attempt = 0; attempt < 2; attempt++) {
      if (attempt) {
        activity = (await this.journal.scope(this.lease, scopeKey(this.scope))).activity
        if ((await this.workerLabels()).has(setId)) return undefined
      }
      try {
        // Lock the registration before its scope, as worker admission does.
        const [saved] = await this.state.commit(
          this.lease,
          [{ key: row.key, expected: row.version, payload }],
          [
            { key: row.key, version: row.version },
            { key: activity.key, version: activity.version },
          ],
        )
        return { row: saved, activity }
      } catch (error) {
        if (!(error instanceof StateConflict) || error.writeKey) throw error
      }
    }
    return undefined
  }
  private async retire(
    lane: Lane,
    row: StateRecord,
    set: SetIdentity,
    labels: string[],
    signal: AbortSignal,
    log: ScaleSetDiagnostics,
  ): Promise<RetirementResult> {
    const prepared = await this.work.run(signal, () => this.prepareRetirement(lane, row, set, signal))
    const registration = readRecord(row)
    // The decisive provider read follows the inbox wait, which can span several cycles.
    const unchanged = !('action' in prepared) && (registration.retiring || (await this.nextInboxMatches(lane, signal)))
    const inspection = await this.work.run(signal, () =>
      log.during('statistics', () => this.inspect(lane.label, set, labels, signal)),
    )
    const hasJobs = !!inspection.assigned || this.availableJobs.has(lane.label)
    const result: RetirementResult = { action: 'resume', assigned: inspection.assigned }
    if ('action' in prepared) return hasJobs ? result : prepared
    if (!hasJobs && unchanged && inspection.incomplete && !this.demand.has(lane.label)) result.action = 'backoff'
    const { row: intent, activity } = prepared
    const ready =
      unchanged && inspection.drained && !this.waiting.size && !lane.idlePoll?.signal.aborted
        ? (await this.recordRetirement(intent, activity, set.id, false))?.row
        : undefined
    if (ready) {
      const deleted = await this.work.run(signal, async () => {
        await this.journal.check(this.lease)
        const removed = await log.during('retire', () =>
          this.host.service.deleteSetIfIdle(
            set.id,
            signal,
            () => this.journal.check(this.lease),
            () => !lane.idlePoll?.signal.aborted && !this.waiting.size,
          ),
        )
        if (!removed) return false
        await this.state.commit(this.lease, [
          { key: row.key, expected: ready.version, payload: parkedRegistration(registration.name) },
        ])
        return true
      })
      if (deleted) return { action: 'deleted' }
    }
    if (!registration.retiring || ready) {
      const [active] = await this.state.commit(this.lease, [
        { key: row.key, expected: (ready ?? intent).version, payload: { ...registration } },
      ])
      result.row = active
    }
    if (!hasJobs && this.waiting.size) result.action = 'yield'
    return result
  }
  private async listen(lane: Lane, labels: string[], failures: number, log: ScaleSetDiagnostics) {
    const signal = this.signal
    if (signal.aborted) return false
    let session: ScaleSetSession | undefined
    let retryAt = 0
    let readingOptionalStatistics = false
    try {
      // A fresh notice may arrive while takeover is still opening the old session.
      lane.idlePoll = new AbortController()
      const start = await this.work.run(signal, () => this.start(lane, labels, signal, log))
      if (!start) {
        this.recovering.delete(lane.label)
        return true
      }
      session = start.session
      log.emit({
        event: 'ci-scale-set-session-opened',
        assigned: session.initial,
        acquired: session.initialAcquired,
        ...log.startup,
      })
      let row = start.row
      const key = row.key
      const previous = readRecord(row)
      let drain = start.retryRetirement && !this.demand.has(lane.label) && !session.initial && !session.initialAcquired
      if (!drain) lane.idlePoll = undefined
      const cancelRetirement = async () => {
        const record = readRecord(row)
        if (!record.retiring) return
        const [active] = await this.state.commit(this.lease, [
          { key, expected: row.version, payload: { ...record, retiring: false, deleteUnconfirmed: true } },
        ])
        row = active
        if (lane.target) lane.target.check = { key, version: active.version }
      }
      if (previous.retiring && !drain) await cancelRetirement()
      const pendingRequests = new Map(previous.pending.map(({ id, phase }) => [id, phase]))
      let freshStatistics = true
      const publish = (assigned: number, held: number, previous: SetRecord) => {
        if (
          assigned ||
          held ||
          pendingRequests.size ||
          previous.assigned ||
          previous.held ||
          this.host.charged(start.id)
        ) {
          lane.idleCheck = false
          this.recovering.add(lane.label)
        }
        const delivery = !freshStatistics && lane.target?.assigned === assigned ? lane.target.delivery : undefined
        lane.target = {
          id: start.id,
          labels,
          assigned,
          held,
          check: { key, version: row.version },
          delivery: delivery ?? {
            covered: 0,
            waitingForDispatch:
              assigned > 0 || held > 0 || previous.assigned > 0 || previous.held > 0 || this.host.charged(start.id) > 0,
            offline: false,
          },
        }
        freshStatistics = false
        this.confirmed.set(lane.label, lane.target)
        this.host.wake()
      }
      const save = async (
        assigned: number,
        message: number | null,
        origin: string | null,
        held: number,
        checks?: readonly StateCheck[],
        retryActivity?: { record: StateRecord; canRecheck: boolean },
      ) => {
        const old = readRecord(row)
        const pending = Array.from(pendingRequests, ([id, phase]) => ({ id, phase }))
        if (
          checks ||
          old.pending.length !== pending.length ||
          old.pending.some(({ id, phase }) => pendingRequests.get(id) !== phase) ||
          old.held !== held ||
          old.assigned !== assigned ||
          old.message !== message ||
          old.session !== origin
        ) {
          const changes: StateChange[] = [
            { key, expected: row.version, payload: { ...old, assigned, held, pending, message, session: origin } },
          ]
          // Lock the set before its scope, the same order as Box admission.
          if (retryActivity) {
            const { key, version, payload } = retryActivity.record
            changes.push({ key, expected: version, payload })
          }
          const saved = await log.during('persist-target', async () => {
            try {
              return await this.state.commit(this.lease, changes, checks)
            } catch (error) {
              if (
                retryActivity?.canRecheck &&
                error instanceof StateConflict &&
                error.writeKey === retryActivity.record.key
              )
                return undefined
              throw error
            }
          })
          if (!saved) return false
          row = saved.find((record) => record.key === key)!
        } else await this.journal.check(this.lease)
        publish(assigned, held, old)
        return true
      }
      let assignedVerifiedAt = Date.now()
      const readStatistics = async () => {
        const result = await log.during('statistics', () => this.host.service.currentStatistics(start.id, signal))
        assignedVerifiedAt = Date.now()
        freshStatistics = true
        this.work.cancelStatisticsRefresh(lane)
        return result
      }
      let verifyAfter = 0
      const verifyAcquisitions = async (assigned: number, held: number, idle = false) => {
        const uncertain = [...pendingRequests].filter(([, phase]) => phase === 'verify')
        if (!uncertain.length && !idle) return { assigned, held }
        const current = await readStatistics()
        verifyAfter = assignedVerifiedAt + statisticsIntervalMs
        // Confirmed requests already account for part of the service total. An
        // assigned job may be one of them, so only deduct the guaranteed overlap.
        const confirmed = [...pendingRequests.values()].filter((phase) => phase === 'accepted').length
        const knownWaiting = Math.max(0, confirmed - current.assigned)
        const possible =
          current.acquired === undefined
            ? uncertain.length
            : Math.min(uncertain.length, Math.max(0, current.acquired - knownWaiting))
        const candidates = pendingRequests.size - uncertain.length + possible
        // Keep ambiguous IDs while any could be owned. Their shared reservation
        // follows the count without guessing which individual request succeeded.
        if (current.acquired === 0 && current.assigned === 0) for (const [id] of uncertain) pendingRequests.delete(id)
        const increase = Math.max(0, current.assigned - assigned)
        const retained = Math.min(
          candidates,
          Math.max(0, held - increase),
          idle ? unassignedAcquisitions(current.acquired, current.assigned) : Infinity,
        )
        if (idle && retained > 0 && retained < pendingRequests.size && current.acquired !== undefined) {
          for (const id of pendingRequests.keys()) pendingRequests.set(id, 'verify')
        }
        const released = held - retained - increase
        if (released > 0)
          await this.withdrawCanceled(start.id, released, current.assigned + retained, lane.target!.check)
        if (!retained) pendingRequests.clear()
        return { assigned: current.assigned, held: retained }
      }
      // New-session statistics cover all previous phases, including identities
      // already ambiguous after an earlier reconnect. Assigned jobs have their own target.
      const increase = Math.max(0, session.initial - previous.assigned)
      const acquired = session.initialAcquired
      const carried = Math.min(
        pendingRequests.size,
        Math.max(0, previous.held - increase),
        unassignedAcquisitions(acquired, session.initial),
      )
      if (!carried) pendingRequests.clear()
      else if (acquired !== undefined && carried < pendingRequests.size) {
        // The service reports a count, not which requests survived the disconnect.
        for (const id of pendingRequests.keys()) pendingRequests.set(id, 'verify')
      }
      await this.work.run(signal, async () => {
        const released = previous.held - carried - increase
        if (released > 0)
          await this.withdrawCanceled(start.id, released, start.session.initial + carried, {
            key,
            version: row.version,
          })
        await save(start.session.initial, previous.message, previous.session, carried)
      })
      const readCapacity = () =>
        log.during('capacity', async () => {
          const scope = scopeKey(this.scope)
          let policy: CapacityPolicy | undefined
          const sample = async () => {
            policy ??= await this.host.policy(signal)
            const charged = this.host.charged(start.id)
            const free = await this.journal.remainingCapacity(this.lease, scope, policy)
            if (charged !== this.host.charged(start.id)) return undefined
            const limits = policy.limits.flatMap((limit) => (limit.maximum === null ? [] : [limit.maximum]))
            return Math.min(2_147_483_647, free + charged, ...limits)
          }
          // Each retry joins the shared queue again so a busy pool cannot hold a permit across reads.
          for (;;) {
            const capacity = await this.work.run(signal, sample)
            if (capacity !== undefined) return capacity
          }
        })
      let last: number | undefined
      const acknowledge = async (id: number, assigned: number, held: number) => {
        await save(assigned, id, start.session.id, held)
        signal.throwIfAborted()
        await log.during('ack', () => start.session.ack(id, signal))
        last = id
      }
      const applyAssignment = async (assigned: number) => {
        assignedVerifiedAt = Date.now()
        freshStatistics = true
        this.work.cancelStatisticsRefresh(lane)
        const current = readRecord(row)
        await save(assigned, current.message, current.session, current.held)
      }
      let missed: QueuedJob | undefined
      while (!signal.aborted) {
        log.context.messageId = null
        let capacity = drain ? 0 : await readCapacity()
        log.emit({ event: 'ci-scale-set-poll-started', capacity })
        const reconciling = !!(
          lane.target!.held ||
          lane.target!.assigned ||
          pendingRequests.size ||
          this.host.charged(start.id)
        )
        const waiting = this.demand.get(lane.label)
        const wake = lane.idlePoll
        const pollSignal = wake ? AbortSignal.any([signal, wake.signal]) : signal
        let message: SetMessage | null
        try {
          message = await log.during('poll', () => start.session.poll(capacity, last, pollSignal))
        } catch (error) {
          if (!wake?.signal.aborted || signal.aborted) throw error
          await cancelRetirement()
          lane.stalled = undefined
          drain = false
          continue
        } finally {
          if (!drain) lane.idlePoll = undefined
        }
        // An explicit empty update still needs its durable cursor and acknowledgment.
        if (
          message?.assigned === 0 &&
          !message.hasEvents &&
          !reconciling &&
          start.reused &&
          waiting &&
          (!drain || lane.stalled)
        ) {
          const id = message.id
          log.context.messageId = id
          log.emit({ event: 'ci-scale-set-message-received', offered: 0, capacity, assigned: 0, held: 0 })
          await this.work.run(signal, () => acknowledge(id, 0, 0))
          message = null
        }
        if (drain) {
          const canRetire =
            !message &&
            !reconciling &&
            !wake?.signal.aborted &&
            (!lane.stalled || (this.host.creationReady(lane.label) && (await readCapacity()) > 0))
          const inspection = canRetire ? await this.retire(lane, row, start.set, labels, signal, log) : undefined
          lane.idlePoll = undefined
          if (inspection?.row) {
            row = inspection.row
            if (lane.target) lane.target.check = { key, version: row.version }
          }
          if (inspection?.action === 'deleted') {
            if (lane.stalled) lane.stalled.replaced = true
            session = undefined // Deleting the registration also removes its session.
            this.recovering.delete(lane.label)
            return true
          }
          lane.stalled = undefined
          await cancelRetirement()
          if (inspection?.action === 'yield') {
            this.recovering.delete(lane.label)
            return true
          }
          if (inspection?.action === 'backoff' && !this.demand.has(lane.label)) {
            this.recovering.add(lane.label)
            this.idleRetries.add(lane.label)
            this.retryAfter(lane, Date.now() + statisticsIntervalMs, 0)
            return true
          }
          if (inspection?.assigned) await applyAssignment(inspection.assigned)
          drain = false
          if (!message) continue
          if (message.available.length) capacity = await readCapacity()
        }
        log.context.messageId = message?.id ?? null
        if (message) {
          // An unacknowledged service message can outlive the original job notice.
          lane.idleCheck = false
          this.recovering.add(lane.label)
          log.emit({
            event: 'ci-scale-set-message-received',
            offered: message.available.length,
            capacity,
            assigned: message.assigned,
            held: lane.target!.held,
          })
        }
        failures = 0
        // On reconnect a lost acquire may never be redelivered. Compare any
        // missing request with service statistics, keeping explicit reoffers charged.
        const offered = new Set(message?.available.map((job) => String(job.id)))
        let missing = false
        for (const [id, phase] of pendingRequests) {
          if (phase !== 'requested' || offered.has(id)) continue
          pendingRequests.set(id, 'verify')
          missing = true
        }
        if (message?.assigned !== undefined) {
          assignedVerifiedAt = Date.now()
          freshStatistics = true
          this.work.cancelStatisticsRefresh(lane)
        }
        let refreshedAssigned: number | undefined
        const idleWithHolds = !message && lane.target!.held > 0
        if (
          idleWithHolds ||
          ([...pendingRequests.values()].includes('verify') && (missing || Date.now() >= verifyAfter))
        ) {
          await this.work.run(signal, async () => {
            const target = lane.target!
            const next = await verifyAcquisitions(target.assigned, target.held, idleWithHolds)
            refreshedAssigned = next.assigned
            const prior = readRecord(row)
            await save(next.assigned, prior.message, prior.session, next.held)
          })
        } else if (lane.target!.assigned > 0 && Date.now() - assignedVerifiedAt >= statisticsIntervalMs) {
          await this.work.run(signal, async () => {
            const current = await this.work.refreshStatistics(lane, async () => {
              readingOptionalStatistics = true
              const statistics = await readStatistics()
              readingOptionalStatistics = false
              return statistics
            })
            if (!current) return
            refreshedAssigned = current.assigned
            if (!message) {
              const prior = readRecord(row)
              if (current.assigned === prior.assigned) publish(current.assigned, prior.held, prior)
              else await save(current.assigned, prior.message, prior.session, prior.held)
            }
          })
        }
        // Give a reopened ID two polls with capacity for the same notice.
        // A freshly created replacement gets ordinary polling for that job.
        const candidate =
          start.reused &&
          !reconciling &&
          !message &&
          capacity > 0 &&
          !this.waiting.size &&
          waiting &&
          !waiting.replaced &&
          waiting === this.demand.get(lane.label) &&
          this.host.creationReady(lane.label)
            ? waiting
            : undefined
        if (candidate && missed === candidate) {
          missed = undefined
          const idle = await this.work.run(signal, async () => {
            if ((await this.workerLabels()).has(start.id)) return false
            const stats = await log.during('statistics', () => this.inspect(lane.label, start.set, labels, signal))
            if (stats.assigned) await applyAssignment(stats.assigned)
            return stats.drained
          })
          if (idle && candidate === this.demand.get(lane.label) && !this.waiting.size) {
            lane.stalled = candidate
            lane.idlePoll = new AbortController()
            drain = true
          }
          continue
        }
        missed = candidate
        if (!message) {
          // A poll that reconciled outstanding work used the old capacity. Advertise the released slots once.
          if (reconciling || (!this.waiting.size && this.demand.has(lane.label))) continue
          if (!lane.target!.held && !lane.target!.assigned && !pendingRequests.size && !this.host.charged(start.id)) {
            // Local charges may be empty before a recovered or retiring worker reaches pool planning.
            const workers = await this.work.run(signal, () => this.workerLabels())
            if (!workers.has(start.id)) {
              if (this.waiting.size) {
                this.recovering.delete(lane.label)
                return true
              }
              if (!this.demand.has(lane.label)) {
                this.recovering.add(lane.label)
                lane.idlePoll = new AbortController()
                drain = true
              }
            }
          }
          continue
        }
        await this.work.run(signal, async () => {
          // A crash after acquisition can leave a message with pre-acquisition statistics.
          // Resolve a conflicting first delivery against the current set before acquiring again.
          let assigned = refreshedAssigned ?? message.assigned ?? lane.target!.assigned
          if (refreshedAssigned === undefined && last === undefined && assigned !== lane.target!.assigned)
            assigned = (await readStatistics()).assigned
          // Statistics can account for an assignment before its ID arrives. Removing
          // that ID narrows the pending candidates without consuming a second hold.
          for (const id of message.settledRequests) pendingRequests.delete(String(id))
          let held = Math.min(
            pendingRequests.size,
            Math.max(0, lane.target!.held - Math.max(0, assigned - lane.target!.assigned)),
          )
          if (!held) pendingRequests.clear()
          const canceled = lane.target!.held - held - Math.max(0, assigned - lane.target!.assigned)
          if (canceled > 0) await this.withdrawCanceled(start.id, canceled, assigned + held, lane.target!.check)
          if (message.available.length && (capacity > assigned || held) && this.host.creationReady(lane.label)) {
            const authorized = await log.during('authority', () => this.host.authority(signal))
            const eligible = message.available.filter(
              (job) =>
                job.owner.toLowerCase() === this.scope.installation.account.login &&
                authorized.has(job.repository.toLowerCase()) &&
                selectRunnerLabels(job.labels, this.labels)?.label === lane.label,
            )
            if (!eligible.length) log.emit({ event: 'ci-scale-set-offers-skipped', reason: 'no-match' })
            const offers = [...new Map(eligible.map((job) => [String(job.id), job.id])).values()]
            const permitChargedRetry = async (charged: number) => {
              for (let attempt = 0; ; attempt++) {
                signal.throwIfAborted()
                const { available, activity } = await this.retrySlots(start.id, assigned, charged)
                if (available < charged || !this.host.creationReady(lane.label)) return { available, permitted: false }
                const policy = await this.host.policy(signal)
                if (!(await this.journal.permitsChargedRetry(this.lease, scopeKey(this.scope), policy)))
                  return { available, permitted: false }
                const prior = readRecord(row)
                // Worker cleanup can change membership after the count. Recheck once before contacting Actions.
                const committed = await save(assigned, prior.message, prior.session, charged, policy.checks ?? [], {
                  record: activity,
                  canRecheck: attempt === 0,
                })
                if (committed) return { available, permitted: true }
              }
            }
            const acquire = (ids: typeof offers, charged: number) =>
              log.during('acquire', () =>
                start.session.withToken(async (refreshed) => {
                  if (refreshed && !(await permitChargedRetry(charged)).permitted) return []
                  if (!this.host.creationReady(lane.label)) return []
                  const accepted = await start.session.acquire(ids, signal)
                  log.emit({ event: 'ci-scale-set-acquired', attempted: ids.length, accepted: accepted.length })
                  return accepted
                }, signal),
              )
            const existing = new Set(pendingRequests.keys())
            const unresolved = offers.filter(
              (id) => existing.has(String(id)) && pendingRequests.get(String(id)) !== 'accepted',
            )
            const novel = offers.filter((id) => !existing.has(String(id))).slice(0, acquisitionWindow - existing.size)
            // When several candidates share fewer holds, none can spend another
            // candidate's slot. A redelivery needs a fresh quota CAS in that case.
            let covered = held === existing.size
            if (covered && unresolved.length) {
              const retry = await permitChargedRetry(held)
              held = Math.min(held, retry.available)
              covered = held === existing.size
              if (retry.permitted) {
                const accepted = await acquire(unresolved, held)
                for (const id of unresolved) pendingRequests.set(String(id), 'verify')
                for (const id of accepted) pendingRequests.set(String(id), 'accepted')
                if (accepted.length !== unresolved.length) {
                  const next = await verifyAcquisitions(assigned, held)
                  assigned = next.assigned
                  held = next.held
                }
              }
            }
            const needReservation = covered ? novel : [...unresolved, ...novel]
            const free = Math.max(0, capacity - assigned - held)
            const ids = needReservation.slice(0, free)
            if (ids.length) {
              const policy = await log.during('capacity', () => this.offerPolicy(start.id, assigned + held, signal))
              const prior = readRecord(row)
              // Invalidate older plans before reserving. The pool holds these slots
              // without dispatching a Box until Actions reports assigned demand.
              await save(assigned, prior.message, prior.session, held + ids.length)
              let reserved = 0
              while (reserved < ids.length && this.host.creationReady(lane.label)) {
                signal.throwIfAborted()
                const allocation = await log.during('reserve', () =>
                  this.journal.reserve(
                    this.lease,
                    scopeKey(this.scope),
                    null,
                    {
                      ...policy,
                      checks: [...(policy.checks ?? []), { key, version: row.version }],
                    },
                    { labels, scaleSet: start.id },
                  ),
                )
                if (!allocation) {
                  log.emit({ event: 'ci-scale-set-offers-skipped', reason: 'no-slot' })
                  break
                }
                if (!reserved) log.emit({ event: 'ci-scale-set-first-reservation', allocation: allocation.record.key })
                reserved++
              }
              if (reserved && this.host.creationReady(lane.label)) {
                const offered = ids.slice(0, reserved)
                for (const id of offered) pendingRequests.set(String(id), 'requested')
                await save(assigned, prior.message, prior.session, held + reserved)
                const accepted = await acquire(offered, held + reserved)
                let reconcile = false
                const confirmed = new Set(accepted.map(String))
                for (const request of offered) {
                  const id = String(request)
                  if (confirmed.has(id)) pendingRequests.set(id, 'accepted')
                  else if (existing.has(id)) {
                    pendingRequests.set(id, 'verify')
                    reconcile = true
                  } else pendingRequests.delete(id)
                }
                held = Math.min(pendingRequests.size, held + accepted.length)
                if (reconcile) {
                  const next = await verifyAcquisitions(assigned, held)
                  assigned = next.assigned
                  held = next.held
                }
              }
            }
          } else if (message.available.length) {
            log.emit({
              event: 'ci-scale-set-offers-skipped',
              reason: capacity > assigned || held ? 'creation-backoff' : 'capacity',
            })
          }
          for (const runner of message.worked) await log.during('record-work', () => this.recordWork(start.id, runner))
          await acknowledge(message.id, assigned, held)
        })
      }
    } catch (error) {
      const failure = log.failure(error)
      const optionalReadUnavailable =
        readingOptionalStatistics &&
        error instanceof GitHubRequestError &&
        (error.status === undefined || error.status >= 500 || error.status === 429 || error.retryAt !== undefined)
      if (error instanceof GitHubRequestError && error.rateLimited && error.retryAt !== undefined)
        this.work.deferStatistics(error.retryAt)
      if (
        signal.aborted ||
        error instanceof LeaseLost ||
        error instanceof StateCorrupt ||
        error instanceof ScaleSetRemoved ||
        failure.stage === 'authority' ||
        (lane.target && failure.stage !== 'poll' && !optionalReadUnavailable)
      ) {
        this.confirmed.delete(lane.label)
      } else if (lane.target) {
        // An unsuccessful read carries no new assignment. The planner owns the unserved part of the last observation.
        lane.target.delivery.offline = true
      }
      if (signal.aborted) return false
      if (!(error instanceof LeaseLost || error instanceof StateCorrupt)) {
        failures++
        const deadline = error instanceof GitHubRequestError ? (error.retryAt ?? 0) : 0
        const conflict = failure.stage === 'open' && failure.httpStatus === 409
        const queued = this.demand.has(lane.label)
        if (conflict && !queued && !deadline) this.idleRetries.add(lane.label)
        const backoff = Math.min(conflict && queued ? 5000 : 60_000, 1000 * 2 ** Math.min(6, failures - 1))
        retryAt = Math.max(deadline, Date.now() + backoff) + Math.floor(Math.random() * 500)
        failure.retryAt = retryAt
      }
      this.host.report(error, failure)
    } finally {
      this.work.cancelStatisticsRefresh(lane)
      if (session)
        try {
          await session.close()
        } catch (error) {
          this.host.report(error, log.failure(error, 'close'))
        }
    }
    if (retryAt) this.retryAfter(lane, retryAt, failures)
    return this.idleRetries.has(lane.label)
  }
}
