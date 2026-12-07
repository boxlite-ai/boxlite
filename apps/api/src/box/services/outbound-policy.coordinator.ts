import { BadRequestException, ConflictException, HttpException } from '@nestjs/common'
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

type Attempt = { pending: OutboundPending; previous: OutboundSnapshot; confirmed: boolean; preparing?: true }
type Reservation = { attempt: Attempt } | { completed: Box } | { preconditionFailed: true }
export type OutboundPrecondition = (revision: string) => boolean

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

  async status(
    id: string,
    organizationId: string,
  ): Promise<OutboundStatus & { runtime_persisted: OutboundSnapshot; capabilities: string[] }> {
    const box = await this.store.read(id, organizationId)
    const persisted = persistedOutbound(box)
    const runtime = await (await this.control(box)).status()
    const control = outboundRecord(box)
    const pending = control.pending
    const unsettled = !!pending || control.handoffRunnerId !== undefined
    const confirmed = !unsettled && completed(runtime, persisted)
    return {
      persisted,
      runtime_persisted: runtime.persisted,
      observed: runtime.observed,
      application_state: confirmed
        ? 'confirmed'
        : unsettled || runtime.application_state === 'pending'
          ? 'pending'
          : 'uncertain',
      ...(pending
        ? { pending_revision: pending.candidate.revision }
        : runtime.pending_revision
          ? { pending_revision: runtime.pending_revision }
          : {}),
      capabilities: ['revision-v1'],
    }
  }

  async replace(
    id: string,
    organizationId: string,
    policy: OutboundPolicy,
    matches?: OutboundPrecondition,
  ): Promise<Box> {
    return this.replaceOnce(id, organizationId, policy, matches, true)
  }

  private async replaceOnce(
    id: string,
    organizationId: string,
    policy: OutboundPolicy,
    matches: OutboundPrecondition | undefined,
    canPrepare: boolean,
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
      let previousAttempts = outboundAttempts(record).filter(
        (attempt) =>
          !runtime.boot_id ||
          !attempt.bootId ||
          attempt.runnerId !== locked.box.runnerId ||
          attempt.bootId === runtime.boot_id,
      )
      // Leave room for one target reservation while the source evidence remains intact.
      const hasHandoffSlot =
        handoff === locked.box.runnerId &&
        previousAttempts.length === MAX_OUTBOUND_ATTEMPTS &&
        previousAttempts.every((attempt) => attempt.runnerId !== locked.box.runnerId)
      if (
        matches &&
        canPrepare &&
        handoff === locked.box.runnerId &&
        (previousAttempts.length < MAX_OUTBOUND_ATTEMPTS || hasHandoffSlot) &&
        previousAttempts.every((attempt) => attempt.runnerId !== locked.box.runnerId) &&
        runtime.persisted.revision === 'initial' &&
        completed(runtime, runtime.persisted) &&
        [previous, ...previousAttempts.map((attempt) => attempt.candidate)].some((known) =>
          sameOutboundPolicy(known.policy, runtime.persisted.policy),
        )
      ) {
        const imported = { ...candidate, policy: runtime.persisted.policy }
        if (validOutboundSnapshot(imported)) {
          const pending = {
            expected: runtime.persisted.revision,
            candidate: imported,
            runnerId: locked.box.runnerId,
            ...(runtime.boot_id ? { bootId: runtime.boot_id } : {}),
          }
          await locked.write({ ...record, pending, earlier: previousAttempts })
          return { attempt: { pending, previous, confirmed: false, preparing: true } }
        }
      }
      let expected = previous.revision
      if (previousAttempts.length) {
        const ownerAttempts = previousAttempts.filter((attempt) => attempt.runnerId === locked.box.runnerId)
        const confirmed = ownerAttempts.find((attempt) => completed(runtime, attempt.candidate))
        if (confirmed && !ownerAttempts.some((attempt) => attempt.expected === confirmed.candidate.revision)) {
          previous = confirmed.candidate
          await locked.write({ version: 1, revision: previous.revision }, previous)
          handoff = undefined
          previousAttempts = []
          expected = previous.revision
        } else {
          if (matches || !runtime.observed)
            throw new ConflictException('Outbound application is unresolved; retry a complete update')
          // The next CAS fences a delayed request; observing its old expected revision alone never clears pending.
          expected = runtime.observed.revision
        }
      }
      if (matches && (handoff || (runtime.recovery && !completed(runtime, previous)))) {
        throw new ConflictException('Outbound application is unresolved; retry a complete update')
      }
      if (matches && !matches(previous.revision)) return { preconditionFailed: true }
      if (!matches && (handoff || runtime.recovery)) {
        if (!runtime.observed) throw new ConflictException('Runner has no current outbound observation')
        expected = runtime.observed.revision
      }
      if (!runtime.recovery && (previousAttempts.length || handoff) && !completed(runtime, runtime.persisted)) {
        throw new ConflictException('Runner lacks outbound recovery for an unresolved revision')
      }
      if (previousAttempts.length >= MAX_OUTBOUND_ATTEMPTS && !hasHandoffSlot) {
        const latest = record.pending
        if (
          canPrepare &&
          latest?.bootId &&
          latest.bootId === runtime.boot_id &&
          latest.runnerId === locked.box.runnerId
        ) {
          return { attempt: { pending: latest, previous, confirmed: false, preparing: true } }
        }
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
    if ('preconditionFailed' in reservation) throw new HttpException('Outbound precondition failed', 412)
    if ('completed' in reservation) return reservation.completed
    const attempt = reservation.attempt
    try {
      const result = await this.apply(id, organizationId, attempt)
      if (!attempt.preparing || (!matches && sameOutboundPolicy(attempt.pending.candidate.policy, policy)))
        return result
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
        const restoration: OutboundPending = {
          expected: attempt.pending.candidate.revision,
          candidate: { revision: randomUUID(), policy: attempt.previous.policy },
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
        if (!attempt.preparing || (!matches && sameOutboundPolicy(attempt.pending.candidate.policy, policy))) {
          return recovery.completed
        }
      } else {
        if ('attempt' in recovery) await this.apply(id, organizationId, recovery.attempt)
        throw cause
      }
    }
    return this.replaceOnce(id, organizationId, policy, matches, false)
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
