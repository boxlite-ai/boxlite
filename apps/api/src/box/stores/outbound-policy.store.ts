import { ConflictException, NotFoundException, ServiceUnavailableException } from '@nestjs/common'
import { DataSource, EntityManager, IsNull, Not, QueryFailedError } from 'typeorm'
import { BOX_MONOTONIC_UPDATED_AT_SQL } from '../utils/box-monotonic-updated-at'
import { Box } from '../entities/box.entity'
import { Runner } from '../entities/runner.entity'
import { RunnerState } from '../enums/runner-state.enum'
import {
  CompleteOutboundControlRecord,
  MAX_OUTBOUND_ATTEMPTS,
  outboundAttempts,
  OutboundControlRecord,
  OutboundPending,
} from '../entities/outbound-control-record'
import {
  completeLegacySnapshot,
  CompleteOutboundSnapshot,
  OutboundSnapshot,
  validCompleteOutboundSnapshot,
  validOutboundObservation,
  validOutboundRevision,
  validOutboundSnapshot,
  validPreparedOutbound,
  validPreparedOutboundCreate,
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
  requireLegacyOutbound(box)
  const result: OutboundSnapshot = {
    revision: outboundRecord(box).revision,
    policy: box.outboundEnabled
      ? { mode: 'enabled', allow_net: box.outboundAllowNet ?? [] }
      : { mode: 'disabled', allow_net: [] },
  }
  if (!validOutboundObservation(result)) throw new ServiceUnavailableException('Stored outbound policy is invalid')
  return result
}

function requireLegacyOutbound(box: Box): void {
  if (box.completeOutboundControl != null) {
    throw new ConflictException({ code: 'complete_policy_required', message: 'Box requires complete outbound control' })
  }
}

/** Call with the Box row locked when making an archive admission decision. */
export function hasCompleteOutboundControl(manager: EntityManager, id: string): Promise<boolean> {
  return manager.existsBy(Box, { id, completeOutboundControl: Not(IsNull()) })
}

/** Take ownership locks before locking a Box or a job. */
export async function lockCompleteRunner(manager: EntityManager, runnerId?: string): Promise<void> {
  if (!runnerId) return
  await manager.query('SELECT id FROM "runner" WHERE id = $1 FOR SHARE', [runnerId])
  await manager.query('SELECT runner_id FROM complete_outbound_runner_enrollment WHERE runner_id = $1 FOR SHARE', [
    runnerId,
  ])
}

export async function verifiedCompleteRunner(
  manager: EntityManager,
  runnerId?: string,
  expectedLease?: string,
  allowExpired = false,
  forNewWork = false,
): Promise<{ runner: Runner; leaseId: string }> {
  if (!runnerId) throw new ServiceUnavailableException('No Runner owns the Box')
  await lockCompleteRunner(manager, runnerId)
  const [enrollment] = await manager.query(
    `SELECT e.lease_id FROM complete_outbound_runner_enrollment e
    JOIN "runner" r ON r.id = e.runner_id
    WHERE e.runner_id = $1
      AND r."apiVersion" IN ('0', '2')
      AND e.runner_key_sha256 = encode(sha256(convert_to(r."apiKey", 'UTF8')), 'hex')
      AND ($2::uuid IS NULL OR e.lease_id = $2) AND ($3 OR e.expires_at > clock_timestamp())
    FOR SHARE OF e`,
    [runnerId, expectedLease ?? null, allowExpired],
  )
  if (!enrollment) throw new ServiceUnavailableException('Runner has no verified complete outbound enrollment')
  const runner = await manager.findOneByOrFail(Runner, { id: runnerId })
  if (
    forNewWork &&
    (runner.state !== RunnerState.READY || runner.unschedulable || runner.draining || runner.completeOutboundFence)
  ) {
    throw new ServiceUnavailableException('Runner is unavailable for new complete outbound work')
  }
  return { runner, leaseId: enrollment.lease_id }
}

export function completeOutboundRecord(box: Box): CompleteOutboundControlRecord | null {
  const control = box.completeOutboundControl
  if (control == null) return null
  const pending = control.pending
  const finalization = control.finalization
  if (
    control.version !== 2 ||
    (control.committed === null ? pending?.kind !== 'create' : !validCompleteOutboundSnapshot(control.committed)) ||
    (pending !== undefined &&
      (!pending ||
        pending.kind !== (control.committed === null ? 'create' : 'replace') ||
        !validOutboundRevision(pending.attemptId) ||
        !pending.runnerId ||
        typeof pending.runnerId !== 'string' ||
        !Number.isSafeInteger(pending.generation) ||
        pending.generation <= 0 ||
        !validPreparedOutbound(pending.candidate) ||
        (pending.kind === 'create' &&
          ((pending.transport !== 'v0' && pending.transport !== 'v2') ||
            (pending.transport === 'v0' && !validOutboundRevision(pending.runnerLeaseId)) ||
            (pending.transport === 'v2' &&
              (!validOutboundRevision(pending.jobId) || !validOutboundRevision(pending.claimId))) ||
            !validOutboundRevision(pending.incarnation) ||
            !validPreparedOutboundCreate(pending.candidate))) ||
        (pending.kind === 'replace' &&
          (!validOutboundRevision(pending.incarnation) ||
            !validOutboundRevision(pending.runnerLeaseId) ||
            typeof pending.previousProtected !== 'boolean' ||
            (pending.restorationRevision !== undefined &&
              (!validOutboundRevision(pending.restorationRevision) ||
                pending.restorationRevision === 'initial' ||
                pending.restorationRevision === pending.candidate.snapshot.revision ||
                pending.restorationRevision === control.committed?.revision)))) ||
        pending.candidate.snapshot.revision === control.committed?.revision)) ||
    (finalization !== undefined &&
      (!finalization ||
        pending !== undefined ||
        !control.committed ||
        typeof finalization.retainProtection !== 'boolean' ||
        typeof finalization.runnerId !== 'string' ||
        !finalization.runnerId ||
        !validOutboundRevision(finalization.runnerLeaseId) ||
        !validOutboundRevision(finalization.attempt?.incarnation) ||
        !validOutboundRevision(finalization.attempt.attempt_id) ||
        !Number.isSafeInteger(finalization.attempt.generation) ||
        finalization.attempt.generation <= 0 ||
        !validCompleteOutboundSnapshot(finalization.attempt.previous) ||
        !validPreparedOutbound(finalization.attempt.candidate)))
  ) {
    throw new ServiceUnavailableException('Stored complete outbound control metadata is invalid')
  }
  return control
}

export function persistedCompleteOutbound(box: Box): CompleteOutboundSnapshot | null {
  const control = completeOutboundRecord(box)
  if (control) return control.committed
  return completeLegacySnapshot(persistedOutbound(box))
}

export type CloudOutboundSnapshot = CompleteOutboundSnapshot & { policy_type: 'legacy' | 'complete' }

export function persistedCloudOutbound(box: Box): CloudOutboundSnapshot | null {
  const snapshot = persistedCompleteOutbound(box)
  if (!snapshot) return null
  const control = box.completeOutboundControl
  const protectedCommit =
    control &&
    (control.pending?.kind !== 'replace' || control.pending.previousProtected) &&
    (control.finalization?.retainProtection ?? true)
  return { ...snapshot, policy_type: protectedCommit ? 'complete' : 'legacy' }
}

export function pendingCompleteOutboundRevision(box: Box): string | undefined {
  const control = completeOutboundRecord(box)
  return control ? control.pending?.candidate.snapshot.revision : outboundRecord(box).pending?.candidate.revision
}

type OutboundBox = {
  box: Box
  manager: EntityManager
}

export type LockedOutboundBox = OutboundBox & {
  beforeDispatch(): Promise<{ signal: AbortSignal; check(): void }>
  write(control: OutboundControlRecord, confirmed?: OutboundSnapshot): Promise<void>
}

type OutboundUpdate = Pick<
  Partial<Box>,
  'outboundControl' | 'outboundEnabled' | 'outboundAllowNet' | 'completeOutboundControl' | 'completeOutboundGeneration'
>

type OutboundTransaction = OutboundBox & {
  database<T>(operation: (signal: AbortSignal) => Promise<T>): Promise<T>
  beforeDispatch: LockedOutboundBox['beforeDispatch']
  update(change: OutboundUpdate, confirmed?: boolean): Promise<void>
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

export type LockedCompleteOutboundBox = {
  box: Box
  runner(expectedLease?: string, allowExpired?: boolean): ReturnType<typeof verifiedCompleteRunner>
  write(
    control: CompleteOutboundControlRecord | null,
    generation?: number,
    legacy?: CompleteOutboundSnapshot,
  ): Promise<void>
}

/** All callbacks use a primary connection; a failed transaction is released before another operation starts. */
export class OutboundPolicyStore {
  constructor(
    private readonly dataSource: DataSource,
    private readonly invalidateLookup?: (box: Box) => Promise<void>,
  ) {}

  read(id: string, organizationId: string): Promise<Box>
  read<T>(id: string, organizationId: string, operation: (entry: OutboundBox) => Promise<T>): Promise<T>
  async read<T>(id: string, organizationId: string, operation?: (entry: OutboundBox) => Promise<T>): Promise<T | Box> {
    const runner = this.dataSource.createQueryRunner('master')
    try {
      await runner.connect()
      const box = await this.find(runner.manager, id, organizationId, false)
      return operation ? await operation({ box, manager: runner.manager }) : box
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
    return this.transaction(
      id,
      organizationId,
      async ({ box, manager, beforeDispatch, update }) => {
        requireLegacyOutbound(box)
        return operation({
          box,
          manager,
          beforeDispatch,
          write: async (control, confirmed) => {
            outboundRecord({ outboundControl: control } as Box)
            if (
              confirmed &&
              (!validOutboundSnapshot(confirmed) || control.revision !== confirmed.revision || control.pending)
            ) {
              throw new ServiceUnavailableException('Invalid confirmed outbound transaction')
            }
            await update({ outboundControl: control, ...(confirmed ? this.legacyPolicy(confirmed) : {}) }, !!confirmed)
          },
        })
      },
      { recovery },
    )
  }

  private async transaction<T>(
    id: string,
    organizationId: string,
    operation: (transaction: OutboundTransaction) => Promise<T>,
    { lockRunner = false, recovery }: { lockRunner?: boolean; recovery?: { invalidateAfterRead?: Box } },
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
        const owner = lockRunner
          ? await database(() => runner.manager.findOne(Box, { select: ['runnerId'], where: { id, organizationId } }))
          : undefined
        if (owner) await database(() => lockCompleteRunner(runner.manager, owner.runnerId))
        const box = await database(() => this.find(runner.manager, id, organizationId, true))
        if (lockRunner && owner?.runnerId !== box.runnerId) {
          throw new ServiceUnavailableException('Box Runner changed before locking outbound control')
        }
        if (recovery?.invalidateAfterRead) rechecked = runner.manager.create(Box, box)
        const result = await operation({
          box,
          manager: runner.manager,
          database,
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
          update: async (change, confirmed) => {
            const written = await database(async (active) => {
              await runner.query(`
                SELECT set_config('statement_timeout', '5s', true),
                       set_config('idle_in_transaction_session_timeout', '6s', true)
              `)
              active.throwIfAborted()
              return runner.manager
                .createQueryBuilder()
                .update(Box)
                .set({ ...change, updatedAt: () => BOX_MONOTONIC_UPDATED_AT_SQL })
                .where({ id, organizationId })
                .returning(['updatedAt'])
                .execute()
            })
            if (written.affected !== 1) throw new NotFoundException('Box not found')
            Object.assign(box, change, { updatedAt: (written.raw as { updatedAt: Date }[])[0].updatedAt })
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
        if (cause instanceof QueryFailedError && 'code' in cause.driverError && cause.driverError.code === '25P03') {
          discard()
          failure = new ServiceUnavailableException('Outbound database session ended; application is uncertain', {
            cause,
          })
        }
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

  async lockedComplete<T>(
    id: string,
    organizationId: string,
    admit: boolean,
    operation: (locked: LockedCompleteOutboundBox) => Promise<T>,
  ): Promise<T> {
    return this.transaction(
      id,
      organizationId,
      ({ box, manager, database, update }) =>
        operation({
          box,
          runner: (expectedLease, allowExpired = !admit) =>
            database(() => verifiedCompleteRunner(manager, box.runnerId, expectedLease, allowExpired, admit)),
          write: async (control, generation, legacy) => {
            completeOutboundRecord({ completeOutboundControl: control } as Box)
            if (
              legacy &&
              (control ||
                legacy.admission !== 'legacy' ||
                legacy.policy.deny_net.length ||
                !validOutboundSnapshot({
                  revision: legacy.revision,
                  policy: { mode: legacy.policy.mode, allow_net: legacy.policy.allow_net },
                }))
            ) {
              throw new ServiceUnavailableException('Invalid legacy restoration')
            }
            await update({
              completeOutboundControl: control,
              ...(generation === undefined ? {} : { completeOutboundGeneration: generation }),
              ...(legacy
                ? { outboundControl: { version: 1, revision: legacy.revision }, ...this.legacyPolicy(legacy) }
                : {}),
            })
          },
        }),
      { lockRunner: true },
    )
  }

  private legacyPolicy(snapshot: OutboundSnapshot) {
    return {
      outboundEnabled: snapshot.policy.mode === 'enabled',
      outboundAllowNet: snapshot.policy.allow_net.length ? snapshot.policy.allow_net : null,
    }
  }

  private async find(manager: EntityManager, id: string, organizationId: string, lock: boolean): Promise<Box> {
    const query = manager
      .createQueryBuilder(Box, 'box')
      .addSelect('box.outboundControl')
      .addSelect('box.completeOutboundControl')
      .addSelect('box.completeOutboundGeneration')
      .where('box.id = :id AND box.organizationId = :organizationId', { id, organizationId })
    if (lock) query.setLock('pessimistic_write')
    const box = await query.getOne()
    if (!box) throw new NotFoundException('Box not found')
    if (box.completeOutboundControl == null) persistedOutbound(box)
    else completeOutboundRecord(box)
    return box
  }
}
