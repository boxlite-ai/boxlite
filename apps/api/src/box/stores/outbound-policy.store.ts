import { NotFoundException, ServiceUnavailableException } from '@nestjs/common'
import { DataSource, EntityManager } from 'typeorm'
import { Box } from '../entities/box.entity'
import {
  MAX_OUTBOUND_ATTEMPTS,
  outboundAttempts,
  OutboundControlRecord,
  OutboundPending,
} from '../entities/outbound-control-record'
import {
  OutboundSnapshot,
  validOutboundObservation,
  validOutboundRevision,
  validOutboundSnapshot,
} from '../runner-adapter/outbound-control'

/** COMMIT may have succeeded; callers must inspect a new primary transaction before recovery. */
export class OutboundCommitUnknown extends Error {
  constructor(
    cause: unknown,
    readonly confirmedBox?: Box,
  ) {
    super('Outbound transaction commit was not acknowledged', { cause })
  }
}

export function outboundRecord(box: Box): OutboundControlRecord {
  const control = box.outboundControl
  if (control == null) return { version: 1, revision: 'initial' }
  if (
    (control.version !== 1 && control.version !== 2) ||
    !validOutboundRevision(control.revision) ||
    (control.handoffRunnerId !== undefined &&
      (typeof control.handoffRunnerId !== 'string' || !control.handoffRunnerId)) ||
    (control.pending !== undefined && !validAttempt(control.pending)) ||
    (control.earlier !== undefined &&
      (!control.pending || !Array.isArray(control.earlier) || !control.earlier.every(validAttempt)))
  ) {
    throw new ServiceUnavailableException('Stored outbound control metadata is invalid')
  }
  const attempts = outboundAttempts(control)
  const attemptLimit =
    control.version === 2 || control.handoffRunnerId ? MAX_OUTBOUND_ATTEMPTS + 1 : MAX_OUTBOUND_ATTEMPTS
  const predecessor = control.earlier?.at(-1)
  if (
    control.version === 2 &&
    (attempts.length !== MAX_OUTBOUND_ATTEMPTS + 1 ||
      !predecessor ||
      control.pending?.expected !== predecessor.candidate.revision ||
      control.pending.runnerId !== predecessor.runnerId ||
      control.pending.bootId !== predecessor.bootId)
  ) {
    throw new ServiceUnavailableException('Stored outbound restoration is invalid')
  }
  if (
    attempts.length > attemptLimit ||
    new Set(attempts.map((attempt) => attempt.candidate.revision)).size !== attempts.length
  ) {
    throw new ServiceUnavailableException('Stored outbound attempts are invalid')
  }
  return control
}

function validAttempt(attempt: OutboundPending): boolean {
  return (
    !!attempt &&
    validOutboundRevision(attempt.expected) &&
    validOutboundSnapshot(attempt.candidate) &&
    attempt.expected !== attempt.candidate.revision &&
    attempt.candidate.revision !== 'initial' &&
    typeof attempt.runnerId === 'string' &&
    attempt.runnerId.length > 0 &&
    (attempt.bootId === undefined || validOutboundRevision(attempt.bootId))
  )
}

/** The migration receiver already holds the Box row lock. Keep ownership and intent in one write. */
export async function bindImportedOutboundOwner(manager: EntityManager, id: string, runnerId: string): Promise<void> {
  await manager
    .createQueryBuilder()
    .update(Box)
    .set({
      runnerId,
      outboundControl: () =>
        `jsonb_set(COALESCE("outboundControl", '{"version":1,"revision":"initial"}'::jsonb),
          '{handoffRunnerId}', to_jsonb(CAST(:target AS text)))`,
    })
    .where('id = :id', { id, target: runnerId })
    .execute()
}

export function persistedOutbound(box: Box): OutboundSnapshot {
  const result: OutboundSnapshot = {
    revision: outboundRecord(box).revision,
    policy: box.outboundEnabled
      ? { mode: 'enabled', allow_net: box.outboundAllowNet ?? [] }
      : { mode: 'disabled', allow_net: [] },
  }
  if (!validOutboundObservation(result)) throw new ServiceUnavailableException('Stored outbound policy is invalid')
  return result
}

type OutboundBox = {
  box: Box
  manager: EntityManager
}

export type LockedOutboundBox = OutboundBox & {
  write(control: OutboundControlRecord, confirmed?: OutboundSnapshot): Promise<void>
}

type PgSession = { end(): Promise<void>; connection: { stream: { destroy(): void } } }

const OUTBOUND_DB_DEADLINE_MS = 6000

function databaseDeadline<T>(operation: (signal: AbortSignal) => Promise<T>, discard: () => void): Promise<T> {
  const deadline = new AbortController()
  let timer: ReturnType<typeof setTimeout>
  const expired = new Promise<never>((_, reject) => {
    timer = setTimeout(() => {
      const error = new ServiceUnavailableException('Outbound database operation timed out; application is uncertain')
      deadline.abort(error)
      discard()
      reject(error)
    }, OUTBOUND_DB_DEADLINE_MS)
  })
  return Promise.race([operation(deadline.signal), expired]).finally(() => clearTimeout(timer))
}

/** All callbacks use a primary connection; a failed transaction is released before another operation starts. */
export class OutboundPolicyStore {
  constructor(
    private readonly dataSource: DataSource,
    private readonly invalidateLookup?: (box: Box) => void,
  ) {}

  async read<T>(id: string, organizationId: string, operation: (entry: OutboundBox) => Promise<T>): Promise<T> {
    const runner = this.dataSource.createQueryRunner('master')
    try {
      await runner.connect()
      const box = await this.find(runner.manager, id, organizationId, false)
      return await operation({ box, manager: runner.manager })
    } finally {
      await runner.release()
    }
  }

  locked<T>(
    id: string,
    organizationId: string,
    operation: (locked: LockedOutboundBox) => Promise<T>,
    recovery?: { invalidateAfterRead?: Box },
  ): Promise<T> {
    const runner = this.dataSource.createQueryRunner('master')
    let session: PgSession | undefined
    let discarded = false
    const discard = () => {
      if (!session || discarded) return
      discarded = true
      void session.end().catch(() => undefined)
      session.connection.stream.destroy()
    }
    const transact = async (signal?: AbortSignal) => {
      let committing = false
      let confirmedBox: Box | undefined
      let rechecked = false
      try {
        session = await runner.connect()
        signal?.throwIfAborted()
        await runner.startTransaction()
        signal?.throwIfAborted()
        await runner.query("SET LOCAL lock_timeout = '5s'")
        signal?.throwIfAborted()
        const box = await this.find(runner.manager, id, organizationId, true)
        signal?.throwIfAborted()
        rechecked = true
        const result = await operation({
          box,
          manager: runner.manager,
          write: async (control, confirmed) => {
            signal?.throwIfAborted()
            outboundRecord({ outboundControl: control } as Box)
            if (
              confirmed &&
              (!validOutboundSnapshot(confirmed) || control.revision !== confirmed.revision || control.pending)
            ) {
              throw new ServiceUnavailableException('Invalid confirmed outbound transaction')
            }
            const update = {
              outboundControl: control,
              ...(confirmed
                ? {
                    outboundEnabled: confirmed.policy.mode === 'enabled',
                    outboundAllowNet: confirmed.policy.allow_net.length ? confirmed.policy.allow_net : null,
                  }
                : {}),
            }
            const written = await runner.manager.update(Box, { id, organizationId }, update)
            if (written.affected !== 1) throw new NotFoundException('Box not found')
            Object.assign(box, update)
            if (confirmed) confirmedBox = box
          },
        })
        signal?.throwIfAborted()
        committing = true
        await databaseDeadline(() => runner.commitTransaction(), discard)
        signal?.throwIfAborted()
        return result
      } catch (cause) {
        // ROLLBACK cannot prove that a preceding COMMIT failed.
        let failure = cause
        if (runner.isTransactionActive && !discarded) {
          try {
            await databaseDeadline(() => runner.rollbackTransaction(), discard)
          } catch (cleanup) {
            discard()
            if (cleanup instanceof ServiceUnavailableException) failure = cleanup
          }
        }
        if (committing) throw new OutboundCommitUnknown(failure, confirmedBox)
        throw failure
      } finally {
        try {
          await runner.release()
        } finally {
          if (committing && confirmedBox) this.invalidateLookup?.(confirmedBox)
          if (rechecked && recovery?.invalidateAfterRead) {
            this.invalidateLookup?.(recovery.invalidateAfterRead)
          }
        }
      }
    }
    return recovery ? databaseDeadline(transact, discard) : transact()
  }

  private async find(manager: EntityManager, id: string, organizationId: string, lock: boolean): Promise<Box> {
    const query = manager
      .createQueryBuilder(Box, 'box')
      .addSelect('box.outboundControl')
      .where('box.id = :id AND box.organizationId = :organizationId', { id, organizationId })
    if (lock) query.setLock('pessimistic_write')
    const box = await query.getOne()
    if (!box) throw new NotFoundException('Box not found')
    persistedOutbound(box)
    return box
  }
}
