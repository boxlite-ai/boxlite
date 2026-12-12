import { BadRequestException, ConflictException, HttpException, ServiceUnavailableException } from '@nestjs/common'
import { randomUUID } from 'node:crypto'
import { isDeepStrictEqual } from 'node:util'
import type { EntityManager } from 'typeorm'
import { Box } from '../entities/box.entity'
import { MAX_OUTBOUND_ATTEMPTS, outboundAttempts, OutboundPending } from '../entities/outbound-control-record'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { BoxState } from '../enums/box-state.enum'
import { OutboundPolicy } from '../runner-adapter/network-policy'
import {
  CompleteOutboundSnapshot,
  CompleteOutboundStatus,
  OutboundControl,
  OutboundSnapshot,
  OutboundStatus,
  outboundPolicyFitsRunner,
  sameOutboundPolicy,
  sameCompleteOutboundSnapshot,
  sameOutboundSnapshot,
  validOutboundSnapshot,
} from '../runner-adapter/outbound-control'
import {
  CloudOutboundSnapshot,
  LockedOutboundBox,
  OutboundCommitUnknown,
  OutboundPolicyStore,
  outboundRecord,
  pendingCompleteOutboundRevision,
  persistedCloudOutbound,
  persistedOutbound,
} from '../stores/outbound-policy.store'
import { isInvalidNumericOutboundHost, normalizeOutboundRule } from '../utils/network-validation.util'

type Attempt = {
  pending: OutboundPending
  previous: OutboundSnapshot
  confirmed: boolean
  adoptingImport?: true
  recoveringPrior?: true
  restoring?: true
  restorationPolicy?: OutboundPolicy
  restorationPredecessor?: OutboundSnapshot
}
type Reservation = { attempt: Attempt } | { completed: Box }

const GUARDED_STATUS_TIMEOUT_MS = 2000

type CloudOutboundStatus = Omit<CompleteOutboundStatus, 'persisted' | 'observation_error'> & {
  persisted: CloudOutboundSnapshot | null
  runtime_persisted: CompleteOutboundSnapshot | null
}

export async function cloudOutboundStatus(
  store: OutboundPolicyStore,
  id: string,
  organizationId: string,
  observe: (box: Box) => Promise<CompleteOutboundStatus>,
): Promise<CloudOutboundStatus> {
  const before = await store.read(id, organizationId)
  const pendingBefore = pendingCompleteOutboundRevision(before)
  if (pendingBefore) {
    return {
      persisted: persistedCloudOutbound(before),
      runtime_persisted: null,
      observed: null,
      application_state: 'pending',
      pending_revision: pendingBefore,
    }
  }

  let runtime: CompleteOutboundStatus | undefined
  try {
    runtime = await observe(before)
  } catch (error) {
    if (!(error instanceof HttpException)) throw error
  }

  // Recheck the owner and intent after the bounded Runner call.
  const current = await store.read(id, organizationId)
  const persisted = persistedCloudOutbound(current)
  const pendingRevision = pendingCompleteOutboundRevision(current)
  const prior = persistedCloudOutbound(before)
  if (
    pendingRevision ||
    current.runnerId !== before.runnerId ||
    !isDeepStrictEqual(current.outboundControl, before.outboundControl) ||
    current.completeOutboundGeneration !== before.completeOutboundGeneration ||
    !isDeepStrictEqual(current.completeOutboundControl?.finalization, before.completeOutboundControl?.finalization) ||
    !persisted ||
    !prior ||
    persisted.policy_type !== prior.policy_type ||
    !sameCompleteOutboundSnapshot(persisted, prior)
  ) {
    runtime = undefined
  }
  const confirmed =
    persisted &&
    runtime?.application_state === 'confirmed' &&
    runtime.observed?.application_state === 'confirmed' &&
    runtime.pending_revision === undefined &&
    runtime.observation_error === undefined &&
    sameCompleteOutboundSnapshot(persisted, runtime.persisted) &&
    sameCompleteOutboundSnapshot(persisted, runtime.observed.snapshot)
  const runtimePending =
    persisted &&
    runtime &&
    sameCompleteOutboundSnapshot(persisted, runtime.persisted) &&
    (runtime.application_state === 'pending' || runtime.pending_revision !== undefined)
  const pending = pendingRevision ?? (runtimePending ? runtime?.pending_revision : undefined)
  return {
    persisted,
    runtime_persisted: runtime?.persisted ?? null,
    observed: runtime?.observed ?? null,
    application_state: pending || runtimePending ? 'pending' : confirmed ? 'confirmed' : 'uncertain',
    ...(pending ? { pending_revision: pending } : {}),
  }
}

function samePending(left: OutboundPending | undefined, right: OutboundPending): boolean {
  return (
    !!left &&
    left.expected === right.expected &&
    left.runnerId === right.runnerId &&
    left.bootId === right.bootId &&
    sameOutboundSnapshot(left.candidate, right.candidate)
  )
}

function completed(status: OutboundStatus, candidate: OutboundSnapshot): boolean {
  return (
    status.application_state === 'confirmed' &&
    status.pending_revision === undefined &&
    !!status.observed &&
    status.observed.application_state === 'confirmed' &&
    sameOutboundSnapshot(status.persisted, candidate) &&
    sameOutboundSnapshot(status.observed, candidate)
  )
}

function sameRestoredPolicy(restored: OutboundPolicy, requested: OutboundPolicy): boolean {
  const normalize = (policy: OutboundPolicy): OutboundPolicy => ({
    ...policy,
    allow_net: policy.allow_net.map(normalizeOutboundRule),
  })
  return sameOutboundPolicy(normalize(restored), normalize(requested))
}

function canResumeRestoration(
  status: OutboundStatus,
  pending: OutboundPending,
  predecessor: OutboundSnapshot,
): boolean {
  return (
    status.recovery === true &&
    !!pending.bootId &&
    status.boot_id === pending.bootId &&
    (completed(status, predecessor) ||
      (sameOutboundSnapshot(status.persisted, predecessor) &&
        status.pending_revision === pending.candidate.revision &&
        status.observed?.application_state === 'confirmed' &&
        sameOutboundSnapshot(status.observed, pending.candidate)))
  )
}

function requireRunning(box: Box): void {
  if (box.state !== BoxState.STARTED || box.desiredState !== BoxDesiredState.STARTED || box.pending || !box.runnerId) {
    throw new ConflictException('Outbound policy updates require a running box')
  }
}

/**
 * Tx1 reserves full intent; Tx2 verifies that owner, applies under the row lock, and commits policy plus revision.
 * Recovery always reacquires a primary row lock after releasing the failed transaction.
 */
export class OutboundPolicyCoordinator {
  constructor(
    private readonly store: OutboundPolicyStore,
    private readonly control: (box: Box, manager: EntityManager) => Promise<OutboundControl>,
    private readonly restorationOverflowEnabled = process.env.BOXLITE_OUTBOUND_RESTORATION_OVERFLOW === 'true',
  ) {}

  async replace(id: string, organizationId: string, policy: OutboundPolicy): Promise<Box> {
    return this.replaceOnce(id, organizationId, policy, true)
  }

  private async replaceOnce(
    id: string,
    organizationId: string,
    policy: OutboundPolicy,
    canAdoptImport: boolean,
  ): Promise<Box> {
    const candidate: OutboundSnapshot = { revision: randomUUID(), policy: structuredClone(policy) }
    if (!validOutboundSnapshot(candidate) || candidate.policy.allow_net.some(isInvalidNumericOutboundHost)) {
      throw new BadRequestException('Invalid outbound policy')
    }
    const reservation = await this.reserveObserved(id, organizationId, async (locked, runtime) => {
      let previous = persistedOutbound(locked.box)
      const record = outboundRecord(locked.box)
      let handoff = record.handoffRunnerId
      if (runtime.recovery && !runtime.boot_id)
        throw new ConflictException('Runner has no current outbound boot identity')
      let previousAttempts = outboundAttempts(record)
      const fencedByBoot = (attempt: OutboundPending): boolean =>
        attempt.runnerId === locked.box.runnerId &&
        !!runtime.boot_id &&
        !!attempt.bootId &&
        attempt.bootId !== runtime.boot_id
      const confirmed = previousAttempts.find(
        (attempt) => attempt.runnerId === locked.box.runnerId && completed(runtime, attempt.candidate),
      )
      if (
        confirmed &&
        !previousAttempts.some(
          (attempt) =>
            attempt.runnerId === locked.box.runnerId &&
            !fencedByBoot(attempt) &&
            attempt.expected === confirmed.candidate.revision,
        )
      ) {
        previous = confirmed.candidate
        await locked.write({ version: 1, revision: previous.revision }, previous)
        if (record.version === 2 && confirmed === record.pending && sameRestoredPolicy(previous.policy, policy)) {
          return { completed: locked.box }
        }
        handoff = undefined
        previousAttempts = []
      } else if (!handoff && completed(runtime, previous)) {
        previousAttempts = previousAttempts.filter((attempt) => !fencedByBoot(attempt))
      }

      const prior = record.pending
      if (
        canAdoptImport &&
        record.version === 1 &&
        prior &&
        runtime.recovery &&
        runtime.boot_id &&
        prior.runnerId === locked.box.runnerId &&
        prior.bootId === runtime.boot_id &&
        runtime.observed?.application_state === 'confirmed' &&
        sameOutboundSnapshot(runtime.observed, prior.candidate) &&
        previousAttempts.includes(prior) &&
        !previousAttempts.some((attempt) => attempt.expected === prior.candidate.revision)
      ) {
        return { attempt: { pending: prior, previous, confirmed: false, recoveringPrior: true } }
      }
      const onHandoffTarget = handoff === locked.box.runnerId
      const fencedAtTarget = (attempt: OutboundPending): boolean =>
        attempt.runnerId !== locked.box.runnerId || fencedByBoot(attempt)
      const allDispatchesFenced = previousAttempts.every(fencedAtTarget)
      // Leave room for one target reservation while the source evidence remains intact.
      const hasHandoffSlot = onHandoffTarget && previousAttempts.length === MAX_OUTBOUND_ATTEMPTS && allDispatchesFenced
      const initialImport =
        allDispatchesFenced &&
        runtime.persisted.revision === 'initial' &&
        [previous, ...previousAttempts.map((attempt) => attempt.candidate)].some((known) =>
          sameOutboundPolicy(known.policy, runtime.persisted.policy),
        )
      const overflow =
        onHandoffTarget && previousAttempts.length === MAX_OUTBOUND_ATTEMPTS + 1 ? record.pending : undefined
      const priorOwnerEntries = overflow ? previousAttempts.slice(0, -1) : previousAttempts
      const reuseOverflow =
        overflow &&
        runtime.recovery &&
        runtime.boot_id &&
        allDispatchesFenced &&
        (initialImport ||
          (fencedByBoot(overflow) && sameOutboundPolicy(overflow.candidate.policy, runtime.persisted.policy)))
      const prepareInitialImport =
        initialImport &&
        (previousAttempts.length < MAX_OUTBOUND_ATTEMPTS || hasHandoffSlot) &&
        (hasHandoffSlot || !sameOutboundSnapshot(runtime.persisted, previous))
      if (
        canAdoptImport &&
        onHandoffTarget &&
        completed(runtime, runtime.persisted) &&
        (reuseOverflow || prepareInitialImport)
      ) {
        const imported = { ...candidate, policy: runtime.persisted.policy }
        if (validOutboundSnapshot(imported)) {
          if (!outboundPolicyFitsRunner(imported.policy)) {
            throw new ConflictException('Imported outbound policy exceeds the Runner write limit')
          }
          const pending = {
            expected: runtime.persisted.revision,
            candidate: imported,
            runnerId: locked.box.runnerId,
            ...(runtime.boot_id ? { bootId: runtime.boot_id } : {}),
          }
          await locked.write({ ...record, version: 1, pending, earlier: priorOwnerEntries })
          return { attempt: { pending, previous, confirmed: false, adoptingImport: true } }
        }
      }
      if (record.version === 2 && prior && previousAttempts.includes(prior)) {
        const predecessor = record.earlier?.at(-1)?.candidate
        if (
          canAdoptImport &&
          prior.runnerId === locked.box.runnerId &&
          predecessor &&
          canResumeRestoration(runtime, prior, predecessor) &&
          outboundPolicyFitsRunner(prior.candidate.policy)
        ) {
          return {
            attempt: {
              pending: prior,
              previous,
              confirmed: false,
              recoveringPrior: true,
              restorationPredecessor: predecessor,
            },
          }
        }
        throw new ConflictException('Outbound restoration needs reconciliation before dispatch')
      }
      let expected = previous.revision
      if (previousAttempts.length || handoff || runtime.recovery) {
        if (!runtime.observed) throw new ConflictException('Runner has no current outbound observation')
        // The next CAS fences a delayed request; observing its old expected revision alone never clears pending.
        expected = runtime.observed.revision
      }
      if (!runtime.recovery && (previousAttempts.length || handoff) && !completed(runtime, runtime.persisted)) {
        throw new ConflictException('Runner lacks outbound recovery for an unresolved revision')
      }
      if (previousAttempts.length >= MAX_OUTBOUND_ATTEMPTS) {
        throw new ConflictException('Outbound attempts need reconciliation before dispatch')
      }
      const next: OutboundPending = {
        expected,
        candidate,
        runnerId: locked.box.runnerId,
        ...(runtime.boot_id ? { bootId: runtime.boot_id } : {}),
      }
      await locked.write({
        version: 1,
        revision: previous.revision,
        pending: next,
        ...(previousAttempts.length ? { earlier: previousAttempts } : {}),
        ...(handoff ? { handoffRunnerId: handoff } : {}),
      })
      return { attempt: { pending: next, previous, confirmed: false } }
    })
    if ('completed' in reservation) return reservation.completed
    const attempt = reservation.attempt
    const reconciling = attempt.adoptingImport || attempt.recoveringPrior
    const matchesRequested = attempt.restorationPredecessor ? sameRestoredPolicy : sameOutboundPolicy
    try {
      const result = await this.apply(id, organizationId, attempt, !reconciling)
      if (!reconciling || matchesRequested(attempt.pending.candidate.policy, policy)) return result
    } catch (cause) {
      if (!attempt.confirmed) throw cause
      // A missing COMMIT reply is not evidence that the candidate failed to persist.
      const recovery = await this.reserve(
        id,
        organizationId,
        async (locked) => {
          const persisted = persistedOutbound(locked.box)
          const current = outboundRecord(locked.box)
          if (!current.pending && sameOutboundSnapshot(persisted, attempt.pending.candidate))
            return { completed: locked.box }
          if (!samePending(current.pending, attempt.pending) || !sameOutboundSnapshot(persisted, attempt.previous)) {
            throw new ConflictException('Outbound recovery lost ownership; application is uncertain')
          }
          requireRunning(locked.box)
          if (locked.box.runnerId !== attempt.pending.runnerId)
            throw new ConflictException('Outbound recovery runner changed')
          if (!attempt.restorationPolicy) throw cause
          const restoration: OutboundPending = {
            expected: attempt.pending.candidate.revision,
            candidate: { revision: randomUUID(), policy: attempt.restorationPolicy },
            runnerId: locked.box.runnerId,
            ...(attempt.pending.bootId ? { bootId: attempt.pending.bootId } : {}),
          }
          if (
            !validOutboundSnapshot(restoration.candidate) ||
            !outboundPolicyFitsRunner(restoration.candidate.policy)
          ) {
            throw cause
          }
          const earlier = outboundAttempts(current)
          const needsOverflow = earlier.length === MAX_OUTBOUND_ATTEMPTS
          if (current.version === 2 || earlier.length > MAX_OUTBOUND_ATTEMPTS) throw cause
          if (needsOverflow && !this.restorationOverflowEnabled) throw cause
          const status = await this.control(locked.box, locked.manager)
            .then((control) => control.status())
            .catch(() => null)
          if (!status || status.boot_id !== attempt.pending.bootId || !completed(status, attempt.pending.candidate)) {
            throw new ConflictException('Runner cannot confirm the outbound candidate; application is uncertain')
          }
          await locked.write({
            ...current,
            version: needsOverflow ? 2 : 1,
            pending: restoration,
            earlier,
          })
          return { attempt: { pending: restoration, previous: persisted, confirmed: false, restoring: true } }
        },
        { invalidateAfterRead: cause instanceof OutboundCommitUnknown ? cause.confirmedBox : undefined },
      )
      if ('completed' in recovery) {
        if (!reconciling || matchesRequested(attempt.pending.candidate.policy, policy)) {
          return recovery.completed
        }
      } else {
        await this.applyRestoration(id, organizationId, recovery.attempt)
        throw cause
      }
    }
    return this.replaceOnce(id, organizationId, policy, false)
  }

  private async applyRestoration(id: string, organizationId: string, restoration: Attempt): Promise<void> {
    try {
      await this.apply(id, organizationId, restoration)
    } catch (cause) {
      if (!restoration.confirmed) throw cause
      // A new primary transaction distinguishes a committed restoration from pending publication.
      const published = await this.store
        .locked(
          id,
          organizationId,
          async ({ box }) =>
            box.runnerId === restoration.pending.runnerId &&
            !outboundRecord(box).pending &&
            sameOutboundSnapshot(persistedOutbound(box), restoration.pending.candidate),
          { invalidateAfterRead: cause instanceof OutboundCommitUnknown ? cause.confirmedBox : undefined },
        )
        .catch(() => false)
      if (!published) {
        throw new ConflictException('Outbound restoration publication could not be confirmed; application is uncertain')
      }
    }
  }

  private async reserveObserved(
    id: string,
    organizationId: string,
    prepare: (locked: LockedOutboundBox, runtime: OutboundStatus) => Promise<Reservation>,
  ): Promise<Reservation> {
    const changed = new ConflictException('Box changed during outbound readback; retry the complete update')
    for (let attempt = 0; attempt < 2; attempt++) {
      const observed = await this.store.read(id, organizationId, async ({ box, manager }) => {
        const snapshot = persistedOutbound(box)
        requireRunning(box)
        return { box, snapshot, control: await this.control(box, manager) }
      })
      const initialStatus = await observed.control.status()
      try {
        return await this.reserve(id, organizationId, async (locked) => {
          requireRunning(locked.box)
          const record = outboundRecord(locked.box)
          if (
            locked.box.runnerId !== observed.box.runnerId ||
            !sameOutboundSnapshot(persistedOutbound(locked.box), observed.snapshot) ||
            !isDeepStrictEqual(record, outboundRecord(observed.box))
          ) {
            throw changed
          }

          // Only current Runner evidence can settle or discard journal entries.
          const runtime =
            record.pending || record.handoffRunnerId
              ? await this.control(locked.box, locked.manager)
                  .then((control) => control.status(GUARDED_STATUS_TIMEOUT_MS))
                  .catch((cause) => {
                    throw new ServiceUnavailableException('Runner outbound readback failed; application is uncertain', {
                      cause,
                    })
                  })
              : initialStatus
          return prepare(locked, runtime)
        })
      } catch (cause) {
        if (cause !== changed || attempt === 1) throw cause
      }
    }
    throw changed
  }

  private async reserve(
    id: string,
    organizationId: string,
    prepare: (locked: LockedOutboundBox) => Promise<Reservation>,
    recovery?: { invalidateAfterRead?: Box },
  ): Promise<Reservation> {
    let prepared: Reservation | undefined
    try {
      return await this.store.locked(
        id,
        organizationId,
        async (locked) => {
          prepared = await prepare(locked)
          return prepared
        },
        recovery,
      )
    } catch (cause) {
      if (!(cause instanceof OutboundCommitUnknown) || !prepared || !('attempt' in prepared)) throw cause
      const pending = prepared.attempt.pending
      const reservation = prepared
      // This second transaction sends nothing; absent or superseded intent cannot authorize dispatch.
      return this.store.locked(
        id,
        organizationId,
        async ({ box }) => {
          if (!samePending(outboundRecord(box).pending, pending) || box.runnerId !== pending.runnerId) {
            throw new ConflictException('Outbound reservation was not confirmed; retry the complete update')
          }
          return reservation
        },
        { invalidateAfterRead: cause.confirmedBox },
      )
    }
  }

  private async apply(id: string, organizationId: string, attempt: Attempt, allowRestoration = false): Promise<Box> {
    const box = await this.store.locked(id, organizationId, async (locked) => {
      const current = outboundRecord(locked.box)
      const pending = attempt.pending
      if (!current.pending && sameOutboundSnapshot(persistedOutbound(locked.box), pending.candidate)) return locked.box
      requireRunning(locked.box)
      if (!samePending(current.pending, pending) || locked.box.runnerId !== pending.runnerId) {
        throw new ConflictException('Outbound reservation lost ownership before dispatch')
      }
      const control = await this.control(locked.box, locked.manager)
      if (attempt.restorationPredecessor) {
        const status = await control.status(GUARDED_STATUS_TIMEOUT_MS)
        if (status.boot_id === pending.bootId && completed(status, pending.candidate)) {
          attempt.confirmed = true
          await locked.write({ version: 1, revision: pending.candidate.revision }, pending.candidate)
          return locked.box
        }
        if (!canResumeRestoration(status, pending, attempt.restorationPredecessor)) {
          throw new ConflictException('Runner cannot confirm the outbound restoration predecessor')
        }
      }
      if (allowRestoration && (pending.bootId || pending.expected !== 'initial')) {
        // Reservation-time status can change before the dispatch transaction reclaims the Box.
        const predecessor = await control.status().catch(() => null)
        if (
          predecessor &&
          predecessor.boot_id === pending.bootId &&
          predecessor.persisted.revision === pending.expected &&
          (pending.bootId || sameOutboundSnapshot(predecessor.persisted, attempt.previous)) &&
          completed(predecessor, predecessor.persisted)
        ) {
          attempt.restorationPolicy = predecessor.persisted.policy
        }
      }
      const dispatch = await locked.beforeDispatch()
      dispatch.check()
      let refused = false
      try {
        const result = pending.bootId
          ? await control.recover(pending.bootId, pending.expected, pending.candidate, dispatch.signal)
          : await control.replace(pending.expected, pending.candidate, dispatch.signal)
        refused = result === 'precondition_failed'
      } catch (cause) {
        const status = await control.status().catch(() => null)
        if (!status || !completed(status, pending.candidate) || (pending.bootId && status.boot_id !== pending.bootId)) {
          throw cause
        }
      }
      if (refused) {
        const status = await control.status().catch(() => null)
        if (!status || !completed(status, pending.candidate) || (pending.bootId && status.boot_id !== pending.bootId)) {
          if (
            attempt.recoveringPrior ||
            !status?.observed ||
            (attempt.restoring && !completed(status, status.persisted)) ||
            status.pending_revision === pending.candidate.revision ||
            status.persisted.revision === pending.candidate.revision ||
            status.observed.revision === pending.candidate.revision
          ) {
            throw new ConflictException('Runner outbound precondition failed; application is uncertain')
          }
          const earlier = [...(current.earlier ?? [])]
          const previousPending = earlier.pop()
          await locked.write({
            version: 1,
            revision: current.revision,
            handoffRunnerId: current.handoffRunnerId,
            ...(previousPending && { pending: previousPending }),
            ...(earlier.length && { earlier }),
          })
          return null
        }
      }
      attempt.confirmed = true
      await locked.write({ version: 1, revision: pending.candidate.revision }, pending.candidate)
      return locked.box
    })
    if (!box) throw new ConflictException('Runner outbound precondition failed')
    return box
  }
}
