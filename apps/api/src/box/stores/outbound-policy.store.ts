import { NotFoundException, ServiceUnavailableException } from '@nestjs/common'
import { DataSource, EntityManager } from 'typeorm'
import { BOX_MONOTONIC_UPDATED_AT_SQL } from '../utils/box-monotonic-updated-at'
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
export async function bindImportedOutboundOwner(
  manager: EntityManager,
  id: string,
  runnerId: string,
): Promise<Date | undefined> {
  const moved = await manager
    .createQueryBuilder()
    .update(Box)
    .set({
      runnerId,
      updatedAt: () => BOX_MONOTONIC_UPDATED_AT_SQL,
      outboundControl: () =>
        `jsonb_set(COALESCE("outboundControl", '{"version":1,"revision":"initial"}'::jsonb),
          '{handoffRunnerId}', to_jsonb(CAST(:target AS text)))`,
    })
    .where('id = :id', { id, target: runnerId })
    .returning(['updatedAt'])
    .execute()
  return (moved.raw as { updatedAt: Date }[])[0]?.updatedAt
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
  beforeDispatch(): Promise<{ signal: AbortSignal; check(): void }>
  write(control: OutboundControlRecord, confirmed?: OutboundSnapshot): Promise<void>
}

type PgSession = {
  end(): Promise<void>
  on(event: 'error' | 'end', listener: () => void): void
  off(event: 'error' | 'end', listener: () => void): void
  connection: { stream: { destroy(): void } }
}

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
    private readonly invalidateLookup?: (box: Box) => Promise<void>,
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

  async locked<T>(
    id: string,
    organizationId: string,
    operation: (locked: LockedOutboundBox) => Promise<T>,
    recovery?: { invalidateAfterRead?: Box },
  ): Promise<T> {
    const runner = this.dataSource.createQueryRunner('master')
    let session: PgSession | undefined
    let discarded = false
    let invalidation: Promise<void> | undefined
    const disconnected = new AbortController()
    const abort = () => {
      disconnected.abort(new ServiceUnavailableException('Outbound database session ended; application is uncertain'))
    }
    const discard = () => {
      abort()
      if (!session || discarded) return
      discarded = true
      void session.end().catch(() => undefined)
      session.connection.stream.destroy()
    }
    const transact = async (deadline?: AbortSignal) => {
      const signal = deadline ? AbortSignal.any([deadline, disconnected.signal]) : disconnected.signal
      const database = <R>(operation: (bound: AbortSignal) => Promise<R>) =>
        databaseDeadline(async (bound) => {
          const active = AbortSignal.any([signal, bound])
          active.throwIfAborted()
          const result = await operation(active)
          active.throwIfAborted()
          return result
        }, discard)
      let committing = false
      let confirmedBox: Box | undefined
      let committed = false
      let rechecked: Box | undefined
      try {
        session = await runner.connect()
        signal.throwIfAborted()
        session.on('error', abort)
        session.on('end', abort)
        await database(async (active) => {
          await runner.startTransaction()
          active.throwIfAborted()
          await runner.query(`
            SELECT set_config('lock_timeout', '5s', true),
                   set_config('statement_timeout', '5500ms', true),
                   set_config('idle_in_transaction_session_timeout', '40s', true)
          `)
        })
        const box = await database(() => this.find(runner.manager, id, organizationId, true))
        if (recovery?.invalidateAfterRead) rechecked = runner.manager.create(Box, box)
        const result = await operation({
          box,
          manager: runner.manager,
          beforeDispatch: async () => {
            const expiresAt = performance.now() + OUTBOUND_DB_DEADLINE_MS
            // The query runner keeps the same session and row lock for both checks.
            await database(() => this.find(runner.manager, id, organizationId, true))
            return {
              signal,
              check: () => {
                signal.throwIfAborted()
                if (performance.now() >= expiresAt) {
                  throw new ServiceUnavailableException('Outbound database dispatch deadline expired')
                }
              },
            }
          },
          write: async (control, confirmed) => {
            signal.throwIfAborted()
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
            const written = await database(async (active) => {
              await runner.query(`
                SELECT set_config('statement_timeout', '5s', true),
                       set_config('idle_in_transaction_session_timeout', '6s', true)
              `)
              active.throwIfAborted()
              return runner.manager
                .createQueryBuilder()
                .update(Box)
                .set({ ...update, updatedAt: () => BOX_MONOTONIC_UPDATED_AT_SQL })
                .where({ id, organizationId })
                .returning(['updatedAt'])
                .execute()
            })
            if (written.affected !== 1) throw new NotFoundException('Box not found')
            Object.assign(box, update, { updatedAt: (written.raw as { updatedAt: Date }[])[0].updatedAt })
            if (confirmed) confirmedBox = box
          },
        })
        signal.throwIfAborted()
        committing = true
        await database(() => runner.commitTransaction())
        committed = true
        return result
      } catch (cause) {
        // ROLLBACK cannot prove that a preceding COMMIT failed.
        let failure = cause
        if (runner.isTransactionActive && !discarded && !disconnected.signal.aborted) {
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
          session?.off('error', abort)
          session?.off('end', abort)
          await runner.release()
        } finally {
          const known = committed && confirmedBox ? confirmedBox : rechecked
          if (known) invalidation = this.invalidateLookup?.(known)
        }
      }
    }
    try {
      return await (recovery ? databaseDeadline(transact, discard) : transact())
    } finally {
      // Wait outside the database deadline so Redis latency cannot discard a released connection.
      await invalidation
    }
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
