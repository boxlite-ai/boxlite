import { ConflictException, NotFoundException, ServiceUnavailableException } from '@nestjs/common'
import { DataSource, EntityManager, Raw } from 'typeorm'
import { Box } from '../entities/box.entity'
import { BoxConflictError } from '../errors/box-conflict.error'
import { BootstrapIntent, OutboundControlRecord } from '../entities/outbound-control-record'
import { BoxState } from '../enums/box-state.enum'
import { OutboundSnapshot, validOutboundRevision, validOutboundSnapshot } from '../runner-adapter/outbound-control'
import { validManagedControl } from '../runner-adapter/protected-outbound'
import { ProtectedBootReceipt, validBootstrapIntent } from '../runner-adapter/protected-runner'

/** COMMIT may have succeeded; callers must inspect a new primary transaction before recovery. */
export class OutboundCommitUnknown extends Error {
  constructor(cause: unknown) {
    super('Outbound transaction commit was not acknowledged', { cause })
  }
}

export class OutboundConfirmationExpired extends Error {
  constructor() {
    super('Protected launch confirmation expired')
  }
}

export async function primaryClockMs(manager: EntityManager): Promise<number> {
  const [{ milliseconds }] = await manager.query(
    'SELECT floor(extract(epoch FROM clock_timestamp()) * 1000)::double precision AS milliseconds',
  )
  return milliseconds
}

export function outboundRecord(box: Box): OutboundControlRecord {
  const control = box.outboundControl
  if (control == null) return { version: 1, revision: 'initial' }
  const pending = control.pending
  if (
    control.version !== 1 ||
    !validOutboundRevision(control.revision) ||
    (control.bootstrap !== undefined && !validBootstrapIntent(control.bootstrap)) ||
    (control.managed !== undefined && !validManagedControl(control.managed)) ||
    (pending !== undefined &&
      (!pending ||
        !validOutboundRevision(pending.expected) ||
        !validOutboundSnapshot(pending.candidate) ||
        pending.expected === pending.candidate.revision ||
        pending.candidate.revision === 'initial' ||
        typeof pending.runnerId !== 'string' ||
        !pending.runnerId))
  ) {
    throw new ServiceUnavailableException('Stored outbound control metadata is invalid')
  }
  return control
}

export function persistedOutbound(box: Box): OutboundSnapshot {
  const { revision, udp } = outboundRecord(box)
  const result: OutboundSnapshot = {
    revision,
    policy: {
      mode: box.outboundEnabled ? 'enabled' : 'disabled',
      allow_net: box.outboundAllowNet ?? [],
      ...(udp === undefined ? {} : { udp }),
    },
  }
  if (!validOutboundSnapshot(result)) throw new ServiceUnavailableException('Stored outbound policy is invalid')
  return result
}

/** Check ordinary and protected ownership under the same Box row lock. */
export async function lockOrdinaryBox(
  manager: EntityManager,
  id: string,
  runnerId: string,
  allowPreviousRunner = false,
): Promise<void> {
  const box = await manager.findOne(Box, {
    where: { id },
    select: ['id', 'organizationId', 'runnerId', 'prevRunnerId', 'outboundControl'],
    lock: { mode: 'pessimistic_write' },
  })
  if (!box || (box.runnerId !== runnerId && !(allowPreviousRunner && box.prevRunnerId === runnerId))) {
    throw new BoxConflictError()
  }
  const { bootstrap, managed } = outboundRecord(box)
  if (bootstrap || managed) throw new BoxConflictError()
  const [pin] = await manager.query(
    'SELECT 1 FROM outbound_proxy_reference WHERE organization_id = $1 AND box_id = $2 LIMIT 1',
    [box.organizationId, id],
  )
  if (pin) throw new BoxConflictError()
}

export type LockedOutboundBox = {
  box: Box
  manager: EntityManager
  write(
    control: OutboundControlRecord,
    confirmed?: OutboundSnapshot,
    dueAt?: Date | null,
    state?: BoxState,
    confirmBeforeMs?: number,
  ): Promise<void>
  writeBootstrap(
    intent: BootstrapIntent | undefined,
    state?: BoxState,
    retirement?: ProtectedBootReceipt,
  ): Promise<void>
}

/** All callbacks use a primary connection; a failed transaction is released before another operation starts. */
export class OutboundPolicyStore {
  constructor(private readonly dataSource: DataSource) {}

  async claimManagedWork(limit = 16): Promise<{ id: string; organizationId: string }[]> {
    if (limit <= 0) return []
    const runner = this.dataSource.createQueryRunner('master')
    try {
      return await runner.query(
        `
        WITH due AS (
          SELECT id FROM box WHERE "outboundControlDueAt" <= now()
            AND (("outboundControl" -> 'bootstrap') ? 'generation'
              OR "outboundControl" -> 'managed' ?| ARRAY['pending', 'unbindRelease', 'udpRelease']
              OR COALESCE(("outboundControl" #>> '{managed,retirement,resolved}')::boolean, false) = false
                AND "outboundControl" #> '{managed,retirement}' IS NOT NULL
              OR ("prevRunnerId" IS NOT NULL AND "outboundControl" -> 'managed' IS NOT NULL))
          ORDER BY "outboundControlDueAt", id LIMIT $1 FOR UPDATE SKIP LOCKED
        ), leased AS (
          UPDATE box b SET "outboundControlDueAt" = now() + interval '60 seconds'
          FROM due WHERE b.id = due.id RETURNING b.id, b."organizationId"
        ) SELECT * FROM leased
      `,
        [Math.min(limit, 16)],
      )
    } finally {
      await runner.release()
    }
  }

  async read(id: string, organizationId: string): Promise<Box> {
    const runner = this.dataSource.createQueryRunner('master')
    try {
      return await this.find(runner.manager, id, organizationId)
    } finally {
      await runner.release()
    }
  }

  async readForDiagnostic(id: string, organizationId: string): Promise<Box | undefined> {
    const runner = this.dataSource.createQueryRunner('master')
    try {
      await runner.startTransaction()
      await runner.query('LOCK TABLE box IN ROW SHARE MODE NOWAIT')
      const box = await this.find(runner.manager, id, organizationId, 'pessimistic_read')
      await runner.commitTransaction()
      return box
    } catch (error) {
      if (error instanceof NotFoundException || (error as { code?: string }).code === '55P03') return undefined
      throw error
    } finally {
      if (runner.isTransactionActive) await runner.rollbackTransaction()
      await runner.release()
    }
  }

  async view<T>(
    id: string,
    organizationId: string,
    read: (box: Box, manager: EntityManager) => Promise<T>,
  ): Promise<T> {
    const runner = this.dataSource.createQueryRunner('master')
    try {
      await runner.startTransaction('REPEATABLE READ')
      await runner.query('SET TRANSACTION READ ONLY')
      const result = await read(await this.find(runner.manager, id, organizationId), runner.manager)
      await runner.commitTransaction()
      return result
    } finally {
      if (runner.isTransactionActive) await runner.rollbackTransaction()
      await runner.release()
    }
  }

  async locked<T>(
    id: string,
    organizationId: string | undefined,
    operation: (locked: LockedOutboundBox) => Promise<T>,
  ): Promise<T> {
    const runner = this.dataSource.createQueryRunner('master')
    let committing = false
    try {
      await runner.connect()
      await runner.startTransaction()
      await runner.query("SET LOCAL lock_timeout = '5s'")
      const box = await this.find(runner.manager, id, organizationId, 'pessimistic_write')
      const criteria = { id, organizationId: box.organizationId }
      const result = await operation({
        box,
        manager: runner.manager,
        write: async (control, confirmed, dueAt, state, confirmBeforeMs) => {
          const existing = outboundRecord(box).bootstrap
          if (existing && !existing.generation) {
            throw new ConflictException('Ordinary outbound policy is fenced by protected bootstrap')
          }
          outboundRecord({ outboundControl: control } as Box)
          if (
            confirmed &&
            (!validOutboundSnapshot(confirmed) || control.revision !== confirmed.revision || control.pending)
          ) {
            throw new ServiceUnavailableException('Invalid confirmed outbound transaction')
          }
          const outboundControl = { ...control }
          if (confirmed) {
            if (confirmed.policy.udp === undefined) delete outboundControl.udp
            else outboundControl.udp = confirmed.policy.udp
          }
          const update = {
            outboundControl,
            ...(confirmed
              ? {
                  outboundEnabled: confirmed.policy.mode === 'enabled',
                  outboundAllowNet: confirmed.policy.allow_net.length ? confirmed.policy.allow_net : null,
                }
              : {}),
            ...(state === undefined
              ? {}
              : {
                  state,
                  pending: String(state) !== String(box.desiredState),
                  ...(state === BoxState.STARTED ? { errorReason: null } : {}),
                }),
          }
          const confirmation =
            confirmBeforeMs === undefined
              ? criteria
              : {
                  ...criteria,
                  outboundControl: Raw(
                    (column) => `clock_timestamp() < to_timestamp(:confirmBeforeMs / 1000.0)
                AND ${column} #>> '{bootstrap,key,attempt_id}' = :attemptId`,
                    { confirmBeforeMs, attemptId: existing?.key.attempt_id },
                  ),
                }
          const result = await runner.manager.update(Box, confirmation, update)
          if (result.affected === 0 && confirmBeforeMs !== undefined) throw new OutboundConfirmationExpired()
          if (result.affected !== 1) throw new NotFoundException('Box not found')
          if (dueAt !== undefined) {
            await runner.query('UPDATE box SET "outboundControlDueAt" = $3 WHERE id = $1 AND "organizationId" = $2', [
              id,
              box.organizationId,
              dueAt,
            ])
          }
          Object.assign(box, update)
          if (state !== undefined) box.updatedAt = new Date()
        },
        writeBootstrap: async (bootstrap, state, retirement) => {
          const current = outboundRecord(box)
          if (current.pending) throw new ConflictException('Outbound policy is still pending')
          const update = {
            outboundControl: {
              ...current,
              bootstrap,
              bootstrapGeneration: bootstrap?.key.attempt_id ?? current.bootstrapGeneration,
              bootstrapRetirement: retirement ?? current.bootstrapRetirement,
            },
            ...(state === undefined
              ? {}
              : {
                  state,
                  pending: String(state) !== String(box.desiredState),
                  ...(state === BoxState.STARTED ? { errorReason: null } : {}),
                }),
          }
          const result = await runner.manager.update(Box, criteria, update)
          if (result.affected !== 1) throw new NotFoundException('Box not found')
          Object.assign(box, update)
          if (state !== undefined) box.updatedAt = new Date()
        },
      })
      committing = true
      await runner.commitTransaction()
      return result
    } catch (cause) {
      // ROLLBACK only releases this transaction; it cannot prove a preceding COMMIT failed.
      if (runner.isTransactionActive) await runner.rollbackTransaction().catch(() => undefined)
      if (committing) throw new OutboundCommitUnknown(cause)
      throw cause
    } finally {
      await runner.release()
    }
  }

  private async find(
    manager: EntityManager,
    id: string,
    organizationId: string | undefined,
    lock?: 'pessimistic_read' | 'pessimistic_write',
  ): Promise<Box> {
    const query = manager.createQueryBuilder(Box, 'box').addSelect('box.outboundControl').where('box.id = :id', { id })
    if (organizationId !== undefined) query.andWhere('box.organizationId = :organizationId', { organizationId })
    if (lock) query.setLock(lock)
    if (lock === 'pessimistic_read') query.setOnLocked('nowait')
    const box = await query.getOne()
    if (!box) throw new NotFoundException('Box not found')
    persistedOutbound(box)
    return box
  }
}
