/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { randomInt } from 'node:crypto'
import { performance } from 'node:perf_hooks'
import { DataSource, EntityManager, FindOneOptions, FindOptionsWhere, In, Not } from 'typeorm'
import { Box } from '../entities/box.entity'
import { Runner } from '../entities/runner.entity'
import {
  COMPLETE_CREATE_UNSUPPORTED_REASON,
  CompleteOutboundControlRecord,
  CompleteCreateIntent,
} from '../entities/outbound-control-record'
import { BoxLastActivity } from '../entities/box-last-activity.entity'
import { BoxMigration } from '../entities/box-migration.entity'
import { Checkpoint } from '../entities/checkpoint.entity'
import { CheckpointOperation } from '../entities/checkpoint-operation.entity'
import { BoxCheckpointState } from '../entities/box-checkpoint-state.entity'
import { BoxState } from '../enums/box-state.enum'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { BoxMigrationState } from '../enums/box-migration-state.enum'
import {
  ConflictException,
  Injectable,
  Logger,
  NotFoundException,
  OnModuleDestroy,
  Optional,
  ServiceUnavailableException,
} from '@nestjs/common'
import { BoxConflictError } from '../errors/box-conflict.error'
import { InjectDataSource } from '@nestjs/typeorm'
import { EventEmitter2 } from '@nestjs/event-emitter'
import { BaseRepository } from '../../common/repositories/base.repository'
import { BoxEvents } from '../constants/box-events.constants'
import { BoxStateUpdatedEvent } from '../events/box-state-updated.event'
import { BoxDesiredStateUpdatedEvent } from '../events/box-desired-state-updated.event'
import { BoxInboundModeUpdatedEvent } from '../events/box-inbound-mode-updated.event'
import { BoxOrganizationUpdatedEvent } from '../events/box-organization-updated.event'
import { BoxLookupCacheInvalidationService } from '../services/box-lookup-cache-invalidation.service'
import { BOX_MONOTONIC_UPDATED_AT_SQL, EXEC_SNAPSHOT_PROJECTION } from '../utils/box-monotonic-updated-at'
import { BoxCreationAdmissionUnavailableError, BoxCreationLimitExceededError } from '../errors/box-creation-limit.error'
import { RegistryCredential } from '../../registry/entities/registry-credential.entity'
import { registryProxyHost } from '../../registry/utils/registry-proxy.util'
import { matchingCredential } from '../../registry/utils/matching-credential'
import { parseImageRef, upstreamRefOf } from '../../image/utils/image-ref.util'
import { OutboundPolicy } from '../runner-adapter/network-policy'
import { CompleteOutboundCoordinator } from '../services/complete-outbound.coordinator'
import {
  CompleteCreateOutcome,
  CompleteOutboundStatus,
  OutboundControl,
  runnerOutboundEndpoint,
  sameCompleteOutboundSnapshot,
} from '../runner-adapter/outbound-control'
import { cloudOutboundStatus, OutboundPolicyCoordinator } from '../services/outbound-policy.coordinator'
import {
  completeOutboundRecord,
  OutboundPolicyStore,
  persistedCloudOutbound,
  verifiedCompleteRunner,
} from '../stores/outbound-policy.store'
import { BOX_WARM_POOL_UNASSIGNED_ORGANIZATION } from '../constants/box.constants'
import { TypedConfigService } from '../../config/typed-config.service'
import { WithInstrumentation } from '../../common/decorators/otel.decorator'

// SQLSTATE lock_not_available — a statement waited longer than lock_timeout to
// acquire a lock.
const PG_LOCK_TIMEOUT_CODE = '55P03'
const PG_FOREIGN_KEY_VIOLATION_CODE = '23503'

// Cap how long the proxy auto-start UPDATE waits to acquire the box row's
// write lock. Concurrent start/stop/sync go through updateWhere(), which holds
// a pessimistic_write lock on the same row; there is no global statement/lock
// timeout configured (see app.module.ts datasource `extra`), so without this
// bound a contended row could pin a pooled connection indefinitely. On timeout
// Postgres aborts the statement with SQLSTATE 55P03 and we treat it as a
// race-lost no-op. Aligned with the caller-side wait cap in
// boxlite-proxy.controller.ts (PROXY_START_HINT_TIMEOUT_MS).
const PROXY_START_LOCK_TIMEOUT_MS = 2000

const CREATION_ADMISSION_LOCK_TIMEOUT_MS = 5000
const CREATION_ADMISSION_RETRY_AFTER_SECONDS = 5

// Cross-version protocol: the original two-int key is the shared/exclusive
// compatibility barrier. Parallel releases must share the same lane keys and count.
export const CREATION_ADMISSION_LOCK_NAMESPACE = 0x424f5841 // 'BOXA'
const CREATION_ADMISSION_FIRST_LANE_NAMESPACE = 0x43525000
const CREATION_ADMISSION_LANES = 8

// Facts updates hold an organization's facts row for one short statement, so a
// longer wait means something else holds it. The Box write has already
// committed; give up on the best-effort update rather than delay its response.
const ORGANIZATION_ACTIVITY_LOCK_TIMEOUT_MS = 1000
const ORGANIZATION_ACTIVITY_FLUSH_DELAY_MS = 1000
const ORGANIZATION_ACTIVITY_FLUSH_BATCH_SIZE = 1000

export const BOX_CREATION_LIMIT_EXCLUDED_STATES = [
  BoxState.ERROR,
  BoxState.DESTROYING,
  BoxState.DESTROYED,
  BoxState.ARCHIVING,
  BoxState.ARCHIVED,
]

// A box the migration marker may claim, with the stamp its claim copies.
type ParkedBox = { id: string; updatedAt: Date }

export type BoxNetworkProjection = Pick<Box, 'id' | 'inboundEnabled' | 'outboundEnabled' | 'outboundAllowNet'> & {
  protected: boolean
}

// The fields of a Box before a write that decide its organization's activity.
type OrganizationActivitySource = Pick<Box, 'organizationId' | 'state' | 'desiredState' | 'createdAt'>
type OrganizationActivity = { createdAt: Date | null; modifiedAt: Date | null }
type PendingOrganizationActivity = OrganizationActivity & { organizationId: string }
type AdmissionLockBudget = { remainingMs: number }

@Injectable()
export class BoxRepository extends BaseRepository<Box> implements OnModuleDestroy {
  private readonly logger = new Logger(BoxRepository.name)
  private readonly pendingOrganizationActivity = new Map<string, PendingOrganizationActivity>()
  private organizationActivityFlushTimer?: NodeJS.Timeout
  private organizationActivityFlushing = false
  private organizationActivityFlushStopped = false

  /** Bound background lookups without inheriting waits from the query cache. */
  async findOne({ lockTimeoutMs, ...options }: FindOneOptions<Box> & { lockTimeoutMs?: number }): Promise<Box | null> {
    if (lockTimeoutMs === undefined) return super.findOne(options)
    return this.manager.transaction(async (manager) => {
      await manager.query("SELECT set_config('lock_timeout', $1, true)", [`${lockTimeoutMs}ms`])
      return manager.findOne(Box, { ...options, cache: false })
    })
  }

  /** Read stable stop candidates without waiting indefinitely on a table lock. */
  async findRunningForStop(organizationIds: string[]): Promise<Pick<Box, 'id' | 'organizationId' | 'createdAt'>[]> {
    return this.manager.transaction(async (manager) => {
      await manager.query("SELECT set_config('lock_timeout', $1, true)", ['500ms'])
      return manager.find(Box, {
        where: {
          state: BoxState.STARTED,
          desiredState: BoxDesiredState.STARTED,
          pending: false,
          organizationId: In(organizationIds),
        },
        select: { id: true, organizationId: true, createdAt: true },
        order: { createdAt: 'ASC', id: 'ASC' },
      })
    })
  }

  async readOutbound(id: string, organizationId: string) {
    return persistedCloudOutbound(await new OutboundPolicyStore(this.dataSource).read(id, organizationId))
  }

  async readNetworkProjections(ids: string[], organizationId: string): Promise<BoxNetworkProjection[]> {
    if (ids.length === 0) return []
    const primary = this.dataSource.createQueryRunner('master')
    try {
      return await primary.manager
        .createQueryBuilder(Box, 'box')
        .select('box.id', 'id')
        .addSelect('box.inboundEnabled', 'inboundEnabled')
        .addSelect('box.outboundEnabled', 'outboundEnabled')
        .addSelect('box.outboundAllowNet', 'outboundAllowNet')
        .addSelect('box.completeOutboundControl IS NOT NULL', 'protected')
        .where('box.organizationId = :organizationId AND box.id IN (:...ids)', { organizationId, ids })
        .getRawMany<BoxNetworkProjection>()
    } finally {
      await primary.release()
    }
  }

  async outboundStatus(id: string, organizationId: string, observe: (box: Box) => Promise<CompleteOutboundStatus>) {
    return cloudOutboundStatus(new OutboundPolicyStore(this.dataSource), id, organizationId, observe)
  }

  completeOutboundCoordinator() {
    return new CompleteOutboundCoordinator(new OutboundPolicyStore(this.dataSource))
  }

  async completeReplacementWork(after: string, before: Date) {
    const primary = this.dataSource.createQueryRunner('master')
    try {
      return await primary.manager
        .createQueryBuilder(Box, 'box')
        .select('box.id', 'id')
        .addSelect('box.organizationId', 'organizationId')
        .where('box.id > :after AND box.updatedAt <= :before', { after, before })
        .andWhere(
          `(box.completeOutboundControl #>> '{pending,kind}' = 'replace'
          OR box.completeOutboundControl ? 'finalization')`,
        )
        .orderBy('box.id')
        .limit(100)
        .getRawMany<{ id: string; organizationId: string }>()
    } finally {
      await primary.release()
    }
  }

  async pendingV0CreateIds(after: string, before: Date): Promise<string[]> {
    const primary = this.dataSource.createQueryRunner('master')
    try {
      const rows = await primary.manager
        .createQueryBuilder(Box, 'box')
        .select('box.id', 'id')
        .where('box.id > :after AND box.createdAt <= :before', { after, before })
        .andWhere(`box.pending AND box."completeOutboundControl" #>> '{pending,transport}' = 'v0'`)
        .orderBy('box.id')
        .limit(100)
        .getRawMany<{ id: string }>()
      return rows.map(({ id }) => id)
    } finally {
      await primary.release()
    }
  }

  async withCompleteCreateRunner<T>(
    runnerId: string,
    prepare: (runner: Runner, leaseId: string) => Promise<T>,
  ): Promise<T> {
    return this.dataSource.transaction(async (manager) => {
      const { runner, leaseId } = await verifiedCompleteRunner(manager, runnerId, undefined, false, true)
      return prepare(runner, leaseId)
    })
  }

  async insertCompleteCreate(
    box: Box,
    pending: CompleteCreateIntent,
    preparation: { runner: Runner; leaseId: string },
    maxCreatedBoxes?: number,
    onPersist?: (manager: EntityManager, box: Box) => Promise<void>,
  ): Promise<Box> {
    if (box.runnerId !== pending.runnerId || !box.pending || box.state !== BoxState.UNKNOWN) {
      throw new ServiceUnavailableException('Invalid complete create reservation')
    }
    try {
      return await this.insert(box, maxCreatedBoxes, onPersist, async (manager) => {
        const { runner, leaseId } = await verifiedCompleteRunner(
          manager,
          pending.runnerId,
          preparation.leaseId,
          false,
          true,
        )
        if (
          runner.id !== preparation.runner.id ||
          runnerOutboundEndpoint(runner) !== runnerOutboundEndpoint(preparation.runner) ||
          runner.apiKey !== preparation.runner.apiKey ||
          runner.apiVersion !== preparation.runner.apiVersion
        ) {
          throw new ServiceUnavailableException('Runner changed after complete outbound preparation')
        }
        const bound = pending.transport === 'v0' ? { ...pending, runnerLeaseId: leaseId } : pending
        box.completeOutboundControl = { version: 2, committed: null, pending: bound }
        completeOutboundRecord(box)
      })
    } finally {
      delete box.completeOutboundControl
    }
  }

  async withCompleteRunner<T>(
    runnerId: string,
    leaseId: string,
    allowExpired: boolean,
    operation: (runner: Runner) => Promise<T>,
  ): Promise<T> {
    return this.dataSource.transaction(async (manager) => {
      const { runner } = await verifiedCompleteRunner(manager, runnerId, leaseId, allowExpired)
      return operation(runner)
    })
  }

  /** Publish only against the exact primary reservation and only after commit. */
  async settleCompleteCreate(
    selected: Box,
    reservation: CompleteOutboundControlRecord,
    result: CompleteCreateOutcome,
  ): Promise<boolean> {
    const owner = reservation.pending
    if (owner?.kind !== 'create' || result.outcome === 'pending' || selected.runnerId !== owner.runnerId) return false
    if (result.outcome === 'installed' && !sameCompleteOutboundSnapshot(owner.candidate.snapshot, result.snapshot)) {
      return false
    }
    const changed = await this.dataSource.transaction(async (manager) => {
      await manager.query("SET LOCAL lock_timeout = '5s'")
      const box = await manager
        .createQueryBuilder(Box, 'box')
        .where('box.id = :id AND box.organizationId = :organizationId AND box.runnerId = :runnerId', {
          id: selected.id,
          organizationId: selected.organizationId,
          runnerId: owner.runnerId,
        })
        .andWhere('box.completeOutboundControl = CAST(:reservation AS jsonb)', {
          reservation: JSON.stringify(reservation),
        })
        .setLock('pessimistic_write')
        .getOne()
      if (!box || !box.pending || box.state !== BoxState.UNKNOWN) return null
      const previous = { ...box }
      const update: Partial<Box> =
        result.outcome === 'installed'
          ? { state: BoxState.STARTED, completeOutboundControl: { version: 2, committed: result.snapshot } }
          : {
              state: box.desiredState === BoxDesiredState.DESTROYED ? BoxState.DESTROYED : BoxState.ERROR,
              runnerId: null,
              recoverable: false,
              errorReason:
                result.failure === 'unsupported' ? COMPLETE_CREATE_UNSUPPORTED_REASON : 'outbound_create_cancelled',
              completeOutboundControl: null,
            }
      Object.assign(box, update)
      box.assertValid()
      const invariantChanges = box.enforceInvariants()
      await manager.update(Box, box.id, { ...update, ...invariantChanges })
      if (previous.state !== box.state) await this.upsertLastActivity(manager, box.id, new Date())
      delete box.completeOutboundControl
      return { box, previous }
    })
    if (!changed) return false
    this.invalidateLookupCacheOnUpdate(changed.box, changed.previous)
    this.emitUpdateEvents(changed.box, changed.previous)
    await this.recordOrganizationActivity(changed.box, changed.previous)
    return true
  }

  /** Reserve durable intent before applying through the revision-required Runner channel. */
  async replaceOutbound(
    id: string,
    organizationId: string,
    policy: OutboundPolicy,
    control: (box: Box, manager: EntityManager) => Promise<OutboundControl>,
  ): Promise<Box> {
    const store = new OutboundPolicyStore(this.dataSource, (box) => this.invalidateLookupCacheOnUpdate(box, box))
    return new OutboundPolicyCoordinator(store, control).replace(id, organizationId, policy)
  }

  constructor(
    @InjectDataSource() dataSource: DataSource,
    eventEmitter: EventEmitter2,
    private readonly boxLookupCacheInvalidationService: BoxLookupCacheInvalidationService,
    @Optional() private readonly configService?: TypedConfigService,
  ) {
    super(dataSource, eventEmitter, Box)
  }

  @WithInstrumentation('box.repository_insert')
  async insert(
    box: Box,
    maxCreatedBoxes?: number,
    onPersist?: (manager: EntityManager, box: Box) => Promise<void>,
    initialize?: (manager: EntityManager) => Promise<void>,
    afterInsert?: (manager: EntityManager) => Promise<void>,
  ): Promise<Box> {
    const now = new Date()
    if (!box.createdAt) {
      box.createdAt = now
    }
    if (!box.updatedAt) {
      box.updatedAt = now
    }

    box.assertValid()
    box.enforceInvariants()

    // A bare insert needs neither callbacks nor the registry credential lock, so
    // the row and its activity marker go in as one statement and one round trip.
    const combinedInsert = onPersist === undefined && initialize === undefined && afterInsert === undefined
    await this.withCreationAdmission(
      box.organizationId,
      maxCreatedBoxes,
      async (entityManager) => {
        // Provisioning work and ownership must commit with the new Box. Run
        // initialization before insertion so checkpoint use can hold its row lock.
        await initialize?.(entityManager)
        await this.lockRegistryCredential(box, entityManager)
        if (combinedInsert) {
          await this.insertBoxWithActivity(entityManager, box)
        } else {
          await entityManager.insert(Box, box)
        }
        // Resource ownership and admission must commit with the Box itself.
        await onPersist?.(entityManager, box)
        await afterInsert?.(entityManager)
        if (!combinedInsert) await this.upsertLastActivity(entityManager, box.id, box.createdAt)
      },
      combinedInsert,
      combinedInsert && !this.requiresRegistryCredentialLock(box),
    )

    this.invalidateLookupCacheOnInsert(box)
    await this.afterBoxWrite(box)

    return box
  }

  private requiresRegistryCredentialLock(box: Box): boolean {
    const proxy = registryProxyHost()
    return !!proxy && !!box.image?.startsWith(`${proxy}/${box.organizationId}/`)
  }

  private async lockRegistryCredential(box: Box, manager: EntityManager): Promise<void> {
    if (!this.requiresRegistryCredentialLock(box)) return

    const { host, repository } = parseImageRef(upstreamRefOf(box.image))
    try {
      // Shared until the box commits: deletion cannot pass its dependency
      // check while this box is still invisible to other transactions.
      const credentials = await manager
        .getRepository(RegistryCredential)
        .createQueryBuilder('credential')
        .where('credential.organizationId = :organizationId', { organizationId: box.organizationId })
        .andWhere('credential.registryHost = :host', { host })
        .setLock('pessimistic_read')
        .setOnLocked('nowait')
        .getMany()
      if (!matchingCredential(credentials, repository)) {
        throw new ConflictException('Registry credential was removed during box creation; retry the request')
      }
    } catch (error) {
      if ((error as { code?: string }).code === PG_LOCK_TIMEOUT_CODE) {
        throw new ConflictException('Registry credential is being removed; retry box creation')
      }
      throw error
    }
  }

  private async insertBoxWithActivity(entityManager: EntityManager, box: Box): Promise<void> {
    const [insert, parameters] = await entityManager
      .createQueryBuilder()
      .insert()
      .into(Box)
      .values(box)
      .returning(['id', 'createdAt'])
      .getQueryAndParameters()
    await entityManager.query(
      `WITH inserted_box AS (${insert})
       INSERT INTO box_last_activity ("boxId", "lastActivityAt")
       SELECT id, "createdAt" FROM inserted_box
       ON CONFLICT ("boxId") DO UPDATE SET "lastActivityAt"=EXCLUDED."lastActivityAt"`,
      parameters,
    )
  }

  /**
   * @param id - The ID of the box to update.
   * @param params.updateData - The partial data to update.
   *
   * @returns `void` because a raw update is performed.
   */
  async update(id: string, params: { updateData: Partial<Box>; maxCreatedBoxes?: number }, raw: true): Promise<void>
  /**
   * @param id - The ID of the box to update.
   * @param params.updateData - The partial data to update.
   * @param params.entity - Optional pre-fetched box to use instead of fetching from the database.
   *
   * @returns The updated box.
   */
  async update(
    id: string,
    params: { updateData: Partial<Box>; entity?: Box; maxCreatedBoxes?: number },
    raw?: false,
  ): Promise<Box>
  async update(
    id: string,
    params: { updateData: Partial<Box>; entity?: Box; maxCreatedBoxes?: number },
    raw = false,
  ): Promise<Box | void> {
    const { updateData, entity, maxCreatedBoxes } = params

    if (raw) {
      // Even bookkeeping writes must not regress the row's updatedAt below the
      // last monotonic stamp: TypeORM's auto CURRENT_TIMESTAMP would roll it
      // back (e.g. past a GREATEST-stamped T_prev) and the snapshot guard
      // would then reject the next legitimate STOP/DESTROY write-through.
      await this.repository
        .createQueryBuilder()
        .update(Box)
        .set({ ...updateData, updatedAt: () => BOX_MONOTONIC_UPDATED_AT_SQL })
        .where('id = :id', { id })
        .execute()
      return
    }

    const box = entity ?? (await this.findOneBy({ id }))
    if (!box) {
      throw new NotFoundException('Box not found')
    }

    const previousBox = { ...box }

    Object.assign(box, updateData)
    box.assertValid()
    const invariantChanges = box.enforceInvariants()

    await this.withCreationAdmission(box.organizationId, maxCreatedBoxes, async (entityManager) => {
      const setValues: Record<string, unknown> = { ...updateData, ...invariantChanges }
      for (const key of Object.keys(setValues)) {
        if (setValues[key] === undefined) delete setValues[key]
      }
      const result = await entityManager
        .createQueryBuilder()
        .update(Box)
        .set({ ...setValues, updatedAt: () => BOX_MONOTONIC_UPDATED_AT_SQL } as never)
        .where({
          id: previousBox.id,
          state: previousBox.state,
          desiredState: previousBox.desiredState,
          pending: previousBox.pending,
          organizationId: previousBox.organizationId,
        })
        .returning(EXEC_SNAPSHOT_PROJECTION)
        .execute()
      if (!result.affected) {
        throw new BoxConflictError()
      }
      // Hydrate from the RETURNING row: a concurrent optimistic update may
      // have committed between the pre-read and this statement, so the row as
      // of this write is the authoritative projection for the write-through.
      const stampedRow = result.raw?.[0] as Partial<Box> | undefined
      if (stampedRow) Object.assign(box, stampedRow)

      if (
        (previousBox.state !== box.state || previousBox.organizationId !== box.organizationId) &&
        ![BoxState.DESTROYING, BoxState.DESTROYED].includes(box.state)
      ) {
        await this.upsertLastActivity(entityManager, id, box.updatedAt)
      }
    })

    await this.invalidateLookupCacheOnUpdate(box, previousBox)
    this.emitUpdateEvents(box, previousBox)
    await this.afterBoxWrite(box, previousBox)

    return box
  }

  private async withCreationAdmission(
    organizationId: string,
    maxCreatedBoxes: number | undefined,
    persist: (entityManager: EntityManager) => Promise<void>,
    singleInsertWithoutCallbacks = false,
    withoutTransaction = false,
  ): Promise<void> {
    if (maxCreatedBoxes === undefined) {
      return withoutTransaction ? persist(this.dataSource.manager) : this.dataSource.transaction(persist)
    }

    const budget = { remainingMs: CREATION_ADMISSION_LOCK_TIMEOUT_MS }
    if (
      singleInsertWithoutCallbacks &&
      Number.isSafeInteger(maxCreatedBoxes) &&
      maxCreatedBoxes >= CREATION_ADMISSION_LANES
    ) {
      const laneNamespace = CREATION_ADMISSION_FIRST_LANE_NAMESPACE + randomInt(CREATION_ADMISSION_LANES)
      const admitted = await this.dataSource.transaction('READ COMMITTED', async (manager) => {
        // Take the lane first so lane waiters do not hold the shared barrier.
        await this.acquireCreationAdmissionLock(manager, organizationId, budget, laneNamespace)
        await this.acquireCreationAdmissionLock(
          manager,
          organizationId,
          budget,
          CREATION_ADMISSION_LOCK_NAMESPACE,
          'shared',
        )
        const currentCount = await this.countForCreationAdmission(manager, organizationId)
        if (!this.hasParallelCreationHeadroom(currentCount, maxCreatedBoxes)) return false
        await persist(manager)
        return true
      })
      if (admitted) return
      // The no-write transaction has released its locks and connection. Take
      // the exclusive key in a new transaction, never upgrade it in place.
    }

    return this.dataSource.transaction('READ COMMITTED', async (manager) => {
      await this.acquireCreationAdmissionLock(manager, organizationId, budget)
      const currentCount = await this.countForCreationAdmission(manager, organizationId)
      if (currentCount >= maxCreatedBoxes) {
        throw new BoxCreationLimitExceededError(currentCount, maxCreatedBoxes)
      }
      return persist(manager)
    })
  }

  private countForCreationAdmission(manager: EntityManager, organizationId: string): Promise<number> {
    // A separate READ COMMITTED statement sees commits made before lock grant.
    return manager.count(Box, { where: { organizationId, state: Not(In(BOX_CREATION_LIMIT_EXCLUDED_STATES)) } })
  }

  private hasParallelCreationHeadroom(count: number, max: number): boolean {
    // At the count snapshot, other admitted inserts not yet visible still hold
    // their lanes: PostgreSQL makes a commit visible before releasing its lane.
    // Including this insert, at most eight slots are needed beyond the count.
    // This checks the request's resolved limit at admission, not at commit.
    return Number.isSafeInteger(count) && count >= 0 && count <= max - CREATION_ADMISSION_LANES
  }

  /** Read lifecycle state and ownership in one snapshot, without changing ordinary Box projections. */
  async findWithCheckpointState(
    id: string,
    organizationId?: string,
  ): Promise<{
    box: Box
    checkpointState: BoxCheckpointState | null
    outboundCreate: CompleteOutboundControlRecord | null
  }> {
    const primary = this.dataSource.createQueryRunner('master')
    try {
      const { entities, raw } = await primary.manager
        .createQueryBuilder(Box, 'box')
        .leftJoin(BoxCheckpointState, 'checkpoint', 'checkpoint.boxId = box.id')
        .addSelect('box.completeOutboundControl')
        .addSelect('checkpoint.activeJobId', 'checkpoint_job_id')
        .addSelect('checkpoint.sequence', 'checkpoint_sequence')
        .where({ id, ...(organizationId === undefined ? {} : { organizationId }) })
        .getRawAndEntities<{ checkpoint_job_id: string | null; checkpoint_sequence: number | null }>()
      const box = entities[0]
      if (!box) throw new NotFoundException('Box not found')
      const checkpointState =
        raw[0].checkpoint_sequence === null
          ? null
          : { boxId: id, activeJobId: raw[0].checkpoint_job_id, sequence: raw[0].checkpoint_sequence }
      const reservation = completeOutboundRecord(box)
      const outboundCreate = reservation?.pending?.kind === 'create' ? reservation : null
      delete box.completeOutboundControl
      return { box, checkpointState, outboundCreate }
    } finally {
      await primary.release()
    }
  }

  /** Explicit deletion fences checkpoint callbacks before the runner removes the target. */
  async deleteCheckpointTarget(selected: Box, selectedState: BoxCheckpointState): Promise<Box> {
    if (!selectedState.activeJobId) throw new ConflictException('Box has no checkpoint operation')
    const pending = await this.manager.findOneBy(CheckpointOperation, {
      boxId: selected.id,
      organizationId: selected.organizationId,
      jobId: selectedState.activeJobId,
    })
    if (!pending) throw new ConflictException('Box has another state change in progress')
    const changed = await this.dataSource.transaction(async (manager) => {
      // Match checkpoint use/deletion and receipt processing: checkpoint first.
      await manager.findOne(Checkpoint, {
        where: { id: pending.checkpointId, organizationId: selected.organizationId },
        lock: { mode: 'pessimistic_write' },
      })
      const box = await manager.findOne(Box, {
        where: { id: selected.id, organizationId: selected.organizationId },
        lock: { mode: 'pessimistic_write' },
      })
      const checkpointState = await manager.findOne(BoxCheckpointState, {
        where: { boxId: selected.id },
        lock: { mode: 'pessimistic_write' },
      })
      if (
        !box ||
        !checkpointState ||
        checkpointState.activeJobId !== pending.jobId ||
        checkpointState.sequence !== pending.sequence ||
        checkpointState.sequence !== selectedState.sequence
      )
        throw new ConflictException('Checkpoint operation changed; retry Box deletion')
      const previous = { ...box }
      const operation = await manager.findOne(CheckpointOperation, {
        where: { id: pending.id, jobId: checkpointState.activeJobId, state: In(['pending', 'failed']) },
        lock: { mode: 'pessimistic_write' },
      })
      if (!operation) throw new ConflictException('Checkpoint operation changed; retry Box deletion')
      operation.state = 'cancelled'
      await manager.save(CheckpointOperation, operation)
      checkpointState.activeJobId = null
      checkpointState.sequence += 1
      await manager.save(BoxCheckpointState, checkpointState)
      const softDelete = Box.getSoftDeleteUpdate(box)
      const state = operation.protectedDisposalConfirmed ? BoxState.DESTROYED : BoxState.ERROR
      const errorReason = operation.protectedDisposalConfirmed
        ? null
        : 'Checkpoint operation cancelled for Box deletion'
      Object.assign(box, softDelete, {
        state,
        recoverable: false,
        errorReason,
      })
      box.assertValid()
      const invariantChanges = box.enforceInvariants()
      // One statement: the save()+re-stamp pair would first overwrite the row's
      // monotonic watermark with a client clock (TypeORM's update-date column)
      // and then floor off that clobbered value, letting updatedAt regress
      // below the previous stamp. getSoftDeleteUpdate is computed once — its
      // name embeds the box name, so a second call after the Object.assign
      // would double-prefix it and break the CI deletion ledger lookup.
      const setValues: Record<string, unknown> = {
        ...softDelete,
        state,
        recoverable: false,
        errorReason,
        ...invariantChanges,
      }
      for (const key of Object.keys(setValues)) {
        if (setValues[key] === undefined) delete setValues[key]
      }
      const stamped = await manager
        .createQueryBuilder()
        .update(Box)
        .set({ ...setValues, updatedAt: () => BOX_MONOTONIC_UPDATED_AT_SQL } as never)
        .where('id = :id', { id: box.id })
        .returning(EXEC_SNAPSHOT_PROJECTION)
        .execute()
      const stampedRow = stamped.raw?.[0] as Partial<Box> | undefined
      if (stampedRow) Object.assign(box, stampedRow)
      await manager.query('DELETE FROM secret_credential WHERE box_id = $1', [box.id])
      return { box, previous }
    })
    await this.invalidateLookupCacheOnUpdate(changed.box, changed.previous)
    this.emitUpdateEvents(changed.box, changed.previous)
    await this.afterBoxWrite(changed.box, changed.previous)
    return changed.box
  }

  // One statement sets the wait cap, takes the lock, and restores the default,
  // so only this lock wait can raise the admission 503. This relies on
  // PostgreSQL evaluating select-list entries in order (ExecBuildProjectionInfo
  // in src/backend/executor/execExpr.c); the docs leave expression order
  // unspecified, so the real-Postgres integration spec checks both halves.
  private async acquireCreationAdmissionLock(
    manager: EntityManager,
    organizationId: string,
    budget: AdmissionLockBudget,
    namespace = CREATION_ADMISSION_LOCK_NAMESPACE,
    mode: 'exclusive' | 'shared' = 'exclusive',
  ): Promise<void> {
    const timeoutMs = Math.ceil(budget.remainingMs)
    if (timeoutMs > 0) {
      const lock = mode === 'shared' ? 'pg_advisory_xact_lock_shared' : 'pg_advisory_xact_lock'
      const startedAt = performance.now()
      try {
        await manager.query(
          `SELECT set_config('lock_timeout', $1, true),
                  ${lock}($2, hashtext($3)),
                  set_config('lock_timeout', (SELECT reset_val FROM pg_settings WHERE name = 'lock_timeout'), true)`,
          [`${timeoutMs}ms`, namespace, organizationId],
        )
        return
      } catch (error) {
        if ((error as { code?: string }).code !== PG_LOCK_TIMEOUT_CODE) throw error
      } finally {
        // Share the budget across lock queries, not pool checkout, count or persist.
        budget.remainingMs -= performance.now() - startedAt
      }
    }
    throw new BoxCreationAdmissionUnavailableError(
      'Box creation admission remained contended; retry the request',
      CREATION_ADMISSION_RETRY_AFTER_SECONDS,
    )
  }

  async requestDestroy(box: Box): Promise<Box> {
    const previousBox = { ...box }
    Object.assign(box, Box.getSoftDeleteUpdate(box))
    box.assertValid()
    const invariantChanges = box.enforceInvariants()
    const runnerRelease = invariantChanges.runnerId === null ? ', "runnerId" = NULL' : ''

    const destroyed = await this.manager.query(
      `WITH destroyed AS (
         UPDATE box
         SET pending = $6,
             "desiredState" = $3,
             name = $2,
             "updatedAt" = ${BOX_MONOTONIC_UPDATED_AT_SQL}${runnerRelease}
         WHERE id = $1
           AND state = $4
           AND pending = $5
         RETURNING id, "runnerId", "updatedAt"
       ), credentials AS (
         DELETE FROM secret_credential
         WHERE box_id IN (SELECT id FROM destroyed)
       )
       SELECT id, "runnerId", "updatedAt" FROM destroyed`,
      [box.id, box.name, BoxDesiredState.DESTROYED, previousBox.state, previousBox.pending, box.pending],
    )
    if (destroyed.length !== 1) throw new BoxConflictError()
    box.runnerId = destroyed[0].runnerId
    box.updatedAt = destroyed[0].updatedAt

    await this.invalidateLookupCacheOnUpdate(box, previousBox)
    this.emitUpdateEvents(box, previousBox)
    await this.afterBoxWrite(box, previousBox)
    return box
  }

  /**
   * Partially updates a box in the database and optionally emits a corresponding event based on the changes.
   *
   * Performs the update in a transaction with a pessimistic write lock to ensure consistency.
   *
   * @param id - The ID of the box to update.
   * @param params.updateData - The partial data to update.
   * @param params.whereCondition - The where condition to use for the update.
   *
   * @throws {BoxConflictError} if the box was modified by another operation
   */
  async updateWhere(
    id: string,
    params: {
      updateData: Partial<Box>
      whereCondition: FindOptionsWhere<Box>
      lockTimeoutMs?: number
      beforeLock?: (manager: EntityManager) => Promise<void>
      beforeUpdate?: (manager: EntityManager, box: Box) => Promise<void>
    },
  ): Promise<Box> {
    const { updateData, whereCondition, lockTimeoutMs, beforeLock, beforeUpdate } = params

    const [updatedBox, previousBox] = await this.manager.transaction(async (entityManager) => {
      if (lockTimeoutMs !== undefined) {
        await entityManager.query("SELECT set_config('lock_timeout', $1, true)", [`${lockTimeoutMs}ms`])
      }
      await beforeLock?.(entityManager)
      const whereClause = {
        ...whereCondition,
        id,
      }

      const box = await entityManager.findOne(Box, {
        where: whereClause,
        lock: { mode: 'pessimistic_write' },
        relations: [],
        loadEagerRelations: false,
      })

      if (!box) {
        throw new BoxConflictError()
      }

      await beforeUpdate?.(entityManager, box)
      const previousBox = { ...box }

      Object.assign(box, updateData)
      box.assertValid()
      const invariantChanges = box.enforceInvariants()

      const setValues: Record<string, unknown> = { ...updateData, ...invariantChanges }
      for (const key of Object.keys(setValues)) {
        if (setValues[key] === undefined) delete setValues[key]
      }
      const result = await entityManager
        .createQueryBuilder()
        .update(Box)
        .set({ ...setValues, updatedAt: () => BOX_MONOTONIC_UPDATED_AT_SQL } as never)
        .where('id = :id', { id })
        .returning(['updatedAt'])
        .execute()
      if (box.desiredState === BoxDesiredState.DESTROYED) {
        await entityManager.query('DELETE FROM secret_credential WHERE box_id = $1', [id])
      }
      const stampedRow = (result as { raw?: Array<{ updatedAt: Date }> } | undefined)?.raw?.[0]
      box.updatedAt = stampedRow?.updatedAt ?? box.updatedAt

      if (
        (previousBox.state !== box.state || previousBox.organizationId !== box.organizationId) &&
        ![BoxState.DESTROYING, BoxState.DESTROYED].includes(box.state)
      ) {
        await this.upsertLastActivity(entityManager, id, box.updatedAt)
      }

      return [box, previousBox] as const
    })

    await this.invalidateLookupCacheOnUpdate(updatedBox, previousBox)
    this.emitUpdateEvents(updatedBox, previousBox)
    await this.afterBoxWrite(updatedBox, previousBox)
    return updatedBox
  }

  /**
   * Conditionally transitions a stable stopped Box into a start intent.
   * @throws DB errors other than lock-timeout (not wrapped) — caller decides
   *   whether to swallow.
   */
  async conditionalStartForProxy(boxId: string, organizationId: string): Promise<Box | null> {
    try {
      const updated = await this.manager.transaction(async (entityManager) => {
        // Bound the row-lock wait at the DB level. SET LOCAL scopes the timeout
        // to this transaction only, so it never leaks to other queries sharing
        // the pooled connection. The value is a hardcoded constant — no
        // injection surface — but cannot be a bind parameter (SET takes a
        // literal), hence the interpolation.
        await entityManager.query(`SET LOCAL lock_timeout = '${PROXY_START_LOCK_TIMEOUT_MS}ms'`)

        const result = await entityManager
          .createQueryBuilder()
          .update(Box)
          .set({
            pending: true,
            desiredState: BoxDesiredState.STARTED,
            updatedAt: () => BOX_MONOTONIC_UPDATED_AT_SQL,
          })
          .where('id = :id', { id: boxId })
          .andWhere('"organizationId" = :org', { org: organizationId })
          .andWhere('pending = false')
          .andWhere('state = :s', { s: BoxState.STOPPED })
          .andWhere('"desiredState" = :d', { d: BoxDesiredState.STOPPED })
          .returning('*')
          .execute()

        const raw = (result.raw as Box[])[0]
        if (!raw) return null

        // RETURNING * yields a plain pg row; hydrate it into a real Box so the
        // value honors the Promise<Box> contract and downstream consumers (the
        // caller's events → toBoxDto) get an entity, not a raw row.
        const updated = entityManager.create(Box, raw)

        return updated
      })
      if (updated) {
        await this.invalidateLookupCacheOnUpdate(updated, {
          organizationId: updated.organizationId,
          name: updated.name,
          authToken: updated.authToken,
        })
      }
      return updated
    } catch (err) {
      // Lock wait exceeded lock_timeout: the row is being started/stopped
      // concurrently, so we lost the race. No-op — same semantics as a zero-row
      // match. Any other DB error propagates for the caller to handle.
      if ((err as { code?: string }).code === PG_LOCK_TIMEOUT_CODE) {
        return null
      }
      throw err
    }
  }

  /**
   * Opens a migration on every parked box currently owned by one of `runnerIds`,
   * as a `box_migration` row the later steps drive forward.
   *
   * A box is parked when it is stopped and wants to stay stopped, which is the
   * only shape a migration can move. Boxes already part-way through one are left
   * alone; the row a COMPLETED migration left behind is taken over, so a runner
   * that drains a second time re-migrates what it took back.
   *
   * The lock the select takes has to still be held when the insert copies the
   * stamp it read, so both steps share one transaction.
   *
   * @returns How many boxes were marked.
   */
  async markParkedBoxesForExport(runnerIds: string[]): Promise<number> {
    if (runnerIds.length === 0) {
      return 0
    }

    return this.manager.transaction(async (entityManager) => {
      const parked = await this.lockParkedBoxes(entityManager, runnerIds)
      if (parked.length === 0) {
        return 0
      }

      return this.openMigrations(entityManager, parked)
    })
  }

  /**
   * Locks the parked boxes owned by `runnerIds` and reads the stamp to copy.
   *
   * The box is locked rather than written: the lock is what stops a write landing
   * between the read of `updatedAt` and the insert that copies it, and leaving the
   * row untouched keeps a claim from looking like a change to everything else that
   * watches `box.updatedAt`. The lock lives until the caller's transaction ends.
   *
   * SKIP LOCKED passes over the boxes another transaction is holding right now.
   * Those are the boxes about to break the equality anyway, and blocking on one
   * would hold the tick — and the Redis lock it runs under — open behind someone
   * else's transaction.
   */
  private async lockParkedBoxes(entityManager: EntityManager, runnerIds: string[]): Promise<ParkedBox[]> {
    // A box is claimable when no migration owns it — either no row at all, or the
    // row a finished migration left behind — so COMPLETED reads as "not
    // claimable" here and as "claimable" in the conflict guard on the insert.
    const migrationInFlight = entityManager
      .createQueryBuilder()
      .subQuery()
      .select('1')
      .from(BoxMigration, 'migration')
      .where('migration.boxId = box.id')
      .andWhere('migration.state <> :claimable')

    return entityManager
      .createQueryBuilder(Box, 'box')
      .select('box.id', 'id')
      .addSelect('box.updatedAt', 'updatedAt')
      .where('box.runnerId IN (:...runnerIds)', { runnerIds })
      .andWhere('box.state = :state', { state: BoxState.STOPPED })
      .andWhere('box.desiredState = :desiredState', { desiredState: BoxDesiredState.STOPPED })
      .andWhere('box.pending = false')
      .andWhere('box.completeOutboundControl IS NULL')
      .andWhere(`NOT EXISTS ${migrationInFlight.getQuery()}`)
      .setParameter('claimable', BoxMigrationState.COMPLETED)
      .setLock('pessimistic_write')
      .setOnLocked('skip_locked')
      .getRawMany<ParkedBox>()
  }

  /**
   * Opens a migration on each locked box, on a copy of the stamp read under the
   * lock.
   *
   * The conflict guard is what a migration opened since the select survives: the
   * select's view of this table is a statement older than the lock, so a row
   * inserted in between is only visible here, and DO UPDATE takes over the
   * COMPLETED row a finished migration left while leaving a live one alone.
   *
   * @returns How many boxes got a migration — the rows the guard let through.
   */
  private async openMigrations(entityManager: EntityManager, parked: ParkedBox[]): Promise<number> {
    // ON CONFLICT names the row already there by the table's own name, and the
    // guard is written against that name by hand: an object-form condition is
    // built against the builder's alias for the target instead, which is the
    // entity's table path — under a non-default schema that is quoted whole,
    // as "schema.box_migration", a table no clause of the statement has.
    const conflictTarget = entityManager.connection.getMetadata(BoxMigration).tableName

    const claimed = await entityManager
      .createQueryBuilder()
      .insert()
      .into(BoxMigration)
      .values(
        parked.map(({ id, updatedAt }) => ({
          boxId: id,
          state: BoxMigrationState.PENDING_EXPORT,
          updatedAt,
        })),
      )
      .orUpdate(['state', 'updatedAt'], ['boxId'], {
        overwriteCondition: {
          where: `"${conflictTarget}"."state" = :claimable`,
          parameters: { claimable: BoxMigrationState.COMPLETED },
        },
      })
      .returning('"boxId"')
      .execute()

    return (claimed.raw as Array<{ boxId: string }>).length
  }

  /**
   * Upserts the last activity for a box.
   */
  private async upsertLastActivity(entityManager: EntityManager, boxId: string, lastActivityAt: Date): Promise<void> {
    await entityManager.upsert(BoxLastActivity, { boxId, lastActivityAt }, ['boxId'])
  }

  private afterBoxWrite(box: Box, previousBox?: OrganizationActivitySource): Promise<void> {
    const asynchronous = this.configService?.get('boxSync.organizationActivityAsync') !== false
    if (!asynchronous) return this.recordOrganizationActivity(box, previousBox, false)

    const activity = this.committedOrganizationActivity(box, previousBox)
    if (activity) this.bufferOrganizationActivity(activity)
    return Promise.resolve()
  }

  private committedOrganizationActivity(
    box: Box,
    previousBox?: OrganizationActivitySource,
  ): PendingOrganizationActivity | null {
    try {
      const activity = this.organizationActivityOf(box, previousBox)
      return activity ? { organizationId: box.organizationId, ...activity } : null
    } catch (error) {
      this.logger.warn(
        `Failed to record activity of box ${box.id} for organization ${box.organizationId}: ${error instanceof Error ? error.message : String(error)}`,
      )
      return null
    }
  }

  private bufferOrganizationActivity(activity: PendingOrganizationActivity): void {
    const previous = this.pendingOrganizationActivity.get(activity.organizationId)
    const newest = (left: Date | null | undefined, right: Date | null) =>
      !left || (right && right > left) ? right : left
    this.pendingOrganizationActivity.set(activity.organizationId, {
      organizationId: activity.organizationId,
      createdAt: newest(previous?.createdAt, activity.createdAt),
      modifiedAt: newest(previous?.modifiedAt, activity.modifiedAt),
    })

    this.scheduleOrganizationActivityFlush()
  }

  // One flush at a time: a flush in flight holds the schedule, and anything
  // buffered meanwhile is written by the flush this schedules when it finishes.
  private scheduleOrganizationActivityFlush(): void {
    if (
      this.organizationActivityFlushStopped ||
      this.organizationActivityFlushTimer ||
      this.organizationActivityFlushing
    ) {
      return
    }
    this.organizationActivityFlushTimer = setTimeout(() => {
      this.organizationActivityFlushTimer = undefined
      void this.flushOrganizationActivity()
    }, ORGANIZATION_ACTIVITY_FLUSH_DELAY_MS)
    this.organizationActivityFlushTimer.unref()
  }

  private async flushOrganizationActivity(): Promise<void> {
    if (this.organizationActivityFlushing || this.organizationActivityFlushStopped) return
    this.organizationActivityFlushing = true
    try {
      if (this.organizationActivityFlushTimer) {
        clearTimeout(this.organizationActivityFlushTimer)
        this.organizationActivityFlushTimer = undefined
      }
      const updates = [...this.pendingOrganizationActivity.values()].sort((left, right) =>
        left.organizationId.localeCompare(right.organizationId),
      )
      this.pendingOrganizationActivity.clear()
      for (let offset = 0; offset < updates.length; offset += ORGANIZATION_ACTIVITY_FLUSH_BATCH_SIZE) {
        await this.writeOrganizationActivity(
          updates.slice(offset, offset + ORGANIZATION_ACTIVITY_FLUSH_BATCH_SIZE),
          true,
        )
      }
    } finally {
      this.organizationActivityFlushing = false
      if (this.pendingOrganizationActivity.size > 0) this.scheduleOrganizationActivityFlush()
    }
  }

  /** Stops the activity flush timer so shutdown does not fire it against a closed DataSource. */
  onModuleDestroy(): void {
    this.organizationActivityFlushStopped = true
    if (this.organizationActivityFlushTimer) {
      clearTimeout(this.organizationActivityFlushTimer)
      this.organizationActivityFlushTimer = undefined
    }
  }

  /**
   * Advances activation facts after the Box commits. GREATEST keeps late and
   * concurrent retries monotonic. Three attempts bound transient-lock recovery;
   * a final failure or process exit may lose this best-effort activity update.
   */
  private async recordOrganizationActivity(
    box: Box,
    previousBox?: OrganizationActivitySource,
    retry = true,
  ): Promise<void> {
    const activity = this.committedOrganizationActivity(box, previousBox)
    if (activity) await this.writeOrganizationActivity([activity], retry, box.id)
  }

  private async writeOrganizationActivity(
    updates: PendingOrganizationActivity[],
    retry: boolean,
    boxId?: string,
  ): Promise<void> {
    const maxAttempts = retry ? 3 : 1
    const values = updates
      .map((_, index) => {
        const first = index * 3 + 1
        return `($${first}::uuid, $${first + 1}::timestamptz, $${first + 2}::timestamptz)`
      })
      .join(', ')
    const parameters = updates.flatMap((update) => [update.organizationId, update.createdAt, update.modifiedAt])

    for (let attempt = 0; attempt < maxAttempts; attempt++) {
      try {
        await this.manager.transaction(async (entityManager) => {
          // SET takes a literal, so the constant is interpolated rather than bound.
          await entityManager.query(`SET LOCAL lock_timeout = '${ORGANIZATION_ACTIVITY_LOCK_TIMEOUT_MS}ms'`)
          await entityManager.query(
            `INSERT INTO organization_activation_facts AS facts ("organizationId", "lastBoxCreatedAt", "lastBoxModifiedAt")
             VALUES ${values}
             ON CONFLICT ("organizationId") DO UPDATE
             SET "lastBoxCreatedAt" = GREATEST(facts."lastBoxCreatedAt", EXCLUDED."lastBoxCreatedAt"),
               "lastBoxModifiedAt" = GREATEST(facts."lastBoxModifiedAt", EXCLUDED."lastBoxModifiedAt")
             WHERE facts."lastBoxCreatedAt" IS DISTINCT FROM GREATEST(facts."lastBoxCreatedAt", EXCLUDED."lastBoxCreatedAt")
               OR facts."lastBoxModifiedAt" IS DISTINCT FROM GREATEST(facts."lastBoxModifiedAt", EXCLUDED."lastBoxModifiedAt")`,
            parameters,
          )
        })
        return
      } catch (error) {
        if ((error as { code?: string }).code === PG_FOREIGN_KEY_VIOLATION_CODE) {
          if (updates.length > 1) {
            for (const update of updates) await this.writeOrganizationActivity([update], retry)
            return
          }
          // The referenced organization row is gone; retries and backoff cannot restore it.
          this.logger.error({
            event: 'organization.activity.dropped',
            boxId,
            organizationId: updates[0].organizationId,
            organizationCount: updates.length,
            attempt: attempt + 1,
            error: error instanceof Error ? error.message : String(error),
          })
          return
        }
        const message = error instanceof Error ? error.message : String(error)
        if (attempt === maxAttempts - 1) {
          this.logger.error({
            event: 'organization.activity.dropped',
            boxId,
            organizationId: updates.length === 1 ? updates[0].organizationId : undefined,
            organizationCount: updates.length,
            attempt: maxAttempts,
            error: message,
          })
        } else {
          this.logger.warn(`Failed to record Box activity for ${updates.length} organization(s): ${message}`)
        }
        if (attempt < maxAttempts - 1) {
          const delay = 100 * 2 ** attempt + randomInt(100)
          await new Promise<void>((resolve) => {
            const timer = setTimeout(resolve, delay)
            timer.unref()
          })
        }
      }
    }
  }

  /**
   * What a committed Box write contributes to its organization's facts, or null.
   *
   * Creation counts inserts and warm-pool claims; modification counts entering
   * `started` and the first deletion request. Stops, label edits, repeated
   * states, deletion completion and cleanup contribute nothing. Lifecycle times
   * moved between real organizations stay with the source.
   */
  private organizationActivityOf(box: Box, previousBox?: OrganizationActivitySource): OrganizationActivity | null {
    if (box.organizationId === BOX_WARM_POOL_UNASSIGNED_ORGANIZATION) {
      return null
    }
    if (!previousBox) {
      return { createdAt: box.createdAt, modifiedAt: null }
    }
    if (previousBox.organizationId === BOX_WARM_POOL_UNASSIGNED_ORGANIZATION) {
      const claimKeptPoolCreation = box.createdAt.getTime() === previousBox.createdAt.getTime()
      return {
        createdAt: claimKeptPoolCreation ? box.updatedAt : box.createdAt,
        modifiedAt: box.state === BoxState.STARTED ? box.updatedAt : null,
      }
    }
    if (previousBox.organizationId !== box.organizationId) {
      return null
    }
    const started = box.state === BoxState.STARTED && previousBox.state !== BoxState.STARTED
    const deletionRequested =
      box.desiredState === BoxDesiredState.DESTROYED && previousBox.desiredState !== BoxDesiredState.DESTROYED
    return started || deletionRequested ? { createdAt: null, modifiedAt: box.updatedAt } : null
  }

  /**
   * Invalidates the box lookup cache for the inserted box.
   */
  private invalidateLookupCacheOnInsert(box: Box): void {
    try {
      this.boxLookupCacheInvalidationService.invalidateOrgId({
        id: box.id,
        organizationId: box.organizationId,
        name: box.name,
      })
    } catch (error) {
      this.logger.warn(
        `Failed to enqueue box lookup cache invalidation on insert (id, organizationId, name) for ${box.id}: ${error instanceof Error ? error.message : String(error)}`,
      )
    }
  }

  /**
   * Invalidates the box lookup cache for the updated box.
   */
  private invalidateLookupCacheOnUpdate(
    updatedBox: Box,
    previousBox: Pick<Box, 'organizationId' | 'name' | 'authToken'>,
  ): Promise<void> {
    let invalidated = Promise.resolve()
    try {
      invalidated = this.boxLookupCacheInvalidationService.invalidate({
        id: updatedBox.id,
        organizationId: updatedBox.organizationId,
        previousOrganizationId: previousBox.organizationId,
        name: updatedBox.name,
        previousName: previousBox.name,
        runnerId: updatedBox.runnerId,
        state: updatedBox.state,
        desiredState: updatedBox.desiredState,
        pending: updatedBox.pending,
        autoResume: updatedBox.autoResume,
        autoStop: updatedBox.autoStop,
        updatedAt: updatedBox.updatedAt,
      })
    } catch (error) {
      this.logger.warn(
        `Failed to enqueue box lookup cache invalidation on update (id, organizationId, name) for ${updatedBox.id}: ${error instanceof Error ? error.message : String(error)}`,
      )
    }

    try {
      if (updatedBox.authToken !== previousBox.authToken) {
        this.boxLookupCacheInvalidationService.invalidateAuthToken(updatedBox.authToken)
      }
    } catch (error) {
      this.logger.warn(
        `Failed to enqueue box lookup cache invalidation on update (authToken) for ${updatedBox.id}: ${error instanceof Error ? error.message : String(error)}`,
      )
    }
    return invalidated
  }

  /**
   * Emits events based on the changes made to a box.
   */
  private emitUpdateEvents(
    updatedBox: Box,
    previousBox: Pick<Box, 'state' | 'desiredState' | 'inboundEnabled' | 'organizationId'>,
  ): void {
    if (previousBox.state !== updatedBox.state) {
      this.eventEmitter.emit(
        BoxEvents.STATE_UPDATED,
        new BoxStateUpdatedEvent(updatedBox, previousBox.state, updatedBox.state),
      )
    }

    if (previousBox.desiredState !== updatedBox.desiredState) {
      this.eventEmitter.emit(
        BoxEvents.DESIRED_STATE_UPDATED,
        new BoxDesiredStateUpdatedEvent(updatedBox, previousBox.desiredState, updatedBox.desiredState),
      )
    }

    if (previousBox.inboundEnabled !== updatedBox.inboundEnabled) {
      this.eventEmitter.emit(
        BoxEvents.INBOUND_MODE_UPDATED,
        new BoxInboundModeUpdatedEvent(updatedBox, previousBox.inboundEnabled, updatedBox.inboundEnabled),
      )
    }

    if (previousBox.organizationId !== updatedBox.organizationId) {
      this.eventEmitter.emit(
        BoxEvents.ORGANIZATION_UPDATED,
        new BoxOrganizationUpdatedEvent(updatedBox, previousBox.organizationId, updatedBox.organizationId),
      )
    }
  }
}
