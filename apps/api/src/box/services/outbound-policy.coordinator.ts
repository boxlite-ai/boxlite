import { BadRequestException, ConflictException } from '@nestjs/common'
import { randomUUID } from 'node:crypto'
import { Box } from '../entities/box.entity'
import { MAX_OUTBOUND_ATTEMPTS, outboundAttempts, OutboundPending } from '../entities/outbound-control-record'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { BoxState } from '../enums/box-state.enum'
import { OutboundPolicy } from '../runner-adapter/network-policy'
import {
  OutboundControl,
  OutboundSnapshot,
  OutboundStatus,
  sameOutboundPolicy,
  sameOutboundSnapshot,
  validOutboundSnapshot,
} from '../runner-adapter/outbound-control'
import {
  LockedOutboundBox,
  OutboundCommitUnknown,
  OutboundPolicyStore,
  outboundRecord,
  persistedOutbound,
} from '../stores/outbound-policy.store'

type Attempt = {
  pending: OutboundPending
  previous: OutboundSnapshot
  confirmed: boolean
  adoptingImport?: true
  restorationPolicy?: OutboundPolicy
}
type Reservation = { attempt: Attempt } | { completed: Box }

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
    private readonly control: (box: Box) => Promise<OutboundControl>,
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
    if (!validOutboundSnapshot(candidate)) throw new BadRequestException('Invalid outbound policy')
    const reservation = await this.reserve(id, organizationId, async (locked) => {
      requireRunning(locked.box)
      let previous = persistedOutbound(locked.box)
      const record = outboundRecord(locked.box)
      let handoff = record.handoffRunnerId
      const control = await this.control(locked.box)
      const runtime = await control.status()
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
        handoff = undefined
        previousAttempts = []
      } else if (!handoff && completed(runtime, previous)) {
        previousAttempts = previousAttempts.filter((attempt) => !fencedByBoot(attempt))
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
        !sameOutboundSnapshot(runtime.persisted, previous)
      if (
        canAdoptImport &&
        onHandoffTarget &&
        completed(runtime, runtime.persisted) &&
        (reuseOverflow || prepareInitialImport)
      ) {
        const imported = { ...candidate, policy: runtime.persisted.policy }
        if (validOutboundSnapshot(imported)) {
          const pending = {
            expected: runtime.persisted.revision,
            candidate: imported,
            runnerId: locked.box.runnerId,
            ...(runtime.boot_id ? { bootId: runtime.boot_id } : {}),
          }
          await locked.write({ ...record, pending, earlier: priorOwnerEntries })
          return { attempt: { pending, previous, confirmed: false, adoptingImport: true } }
        }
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
      if (previousAttempts.length >= MAX_OUTBOUND_ATTEMPTS && !hasHandoffSlot) {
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
      // During handoff, only the target's confirmed predecessor can authorize compensation.
      const restorationPolicy = !handoff
        ? previous.policy
        : runtime.persisted.revision === expected && completed(runtime, runtime.persisted)
          ? runtime.persisted.policy
          : undefined
      return { attempt: { pending: next, previous, confirmed: false, restorationPolicy } }
    })
    if ('completed' in reservation) return reservation.completed
    const attempt = reservation.attempt
    try {
      const result = await this.apply(id, organizationId, attempt)
      if (!attempt.adoptingImport || sameOutboundPolicy(attempt.pending.candidate.policy, policy)) return result
    } catch (cause) {
      if (!attempt.confirmed) throw cause
      // A missing COMMIT reply is not evidence that the candidate failed to persist.
      const recovery = await this.reserve(id, organizationId, async (locked) => {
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
        if (!validOutboundSnapshot(restoration.candidate)) throw cause
        const earlier = outboundAttempts(current)
        if (earlier.length >= MAX_OUTBOUND_ATTEMPTS) throw cause
        await locked.write({ ...current, pending: restoration, earlier })
        return { attempt: { pending: restoration, previous: persisted, confirmed: false } }
      })
      if ('completed' in recovery) {
        if (!attempt.adoptingImport || sameOutboundPolicy(attempt.pending.candidate.policy, policy)) {
          return recovery.completed
        }
      } else {
        if ('attempt' in recovery) await this.apply(id, organizationId, recovery.attempt)
        throw cause
      }
    }
    return this.replaceOnce(id, organizationId, policy, false)
  }

  private async reserve(
    id: string,
    organizationId: string,
    prepare: (locked: LockedOutboundBox) => Promise<Reservation>,
  ): Promise<Reservation> {
    let prepared: Reservation | undefined
    try {
      return await this.store.locked(id, organizationId, async (locked) => {
        prepared = await prepare(locked)
        return prepared
      })
    } catch (cause) {
      if (!(cause instanceof OutboundCommitUnknown) || !prepared || !('attempt' in prepared)) throw cause
      const pending = prepared.attempt.pending
      const reservation = prepared
      // This second transaction sends nothing; absent or superseded intent cannot authorize dispatch.
      return this.store.locked(id, organizationId, async ({ box }) => {
        if (!samePending(outboundRecord(box).pending, pending) || box.runnerId !== pending.runnerId) {
          throw new ConflictException('Outbound reservation was not confirmed; retry the complete update')
        }
        return reservation
      })
    }
  }

  private async apply(id: string, organizationId: string, attempt: Attempt): Promise<Box> {
    return this.store.locked(id, organizationId, async (locked) => {
      const current = outboundRecord(locked.box)
      const pending = attempt.pending
      if (!current.pending && sameOutboundSnapshot(persistedOutbound(locked.box), pending.candidate)) return locked.box
      requireRunning(locked.box)
      if (!samePending(current.pending, pending) || locked.box.runnerId !== pending.runnerId) {
        throw new ConflictException('Outbound reservation lost ownership before dispatch')
      }
      const control = await this.control(locked.box)
      try {
        const result = pending.bootId
          ? await control.recover(pending.bootId, pending.expected, pending.candidate)
          : await control.replace(pending.expected, pending.candidate)
        if (result !== 'applied')
          throw new ConflictException('Runner outbound precondition failed; application is uncertain')
      } catch (cause) {
        const status = await control.status().catch(() => null)
        if (!status || !completed(status, pending.candidate)) throw cause
      }
      attempt.confirmed = true
      await locked.write({ version: 1, revision: pending.candidate.revision }, pending.candidate)
      return locked.box
    })
  }
}
