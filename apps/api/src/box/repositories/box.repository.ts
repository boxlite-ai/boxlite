/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { randomInt } from 'node:crypto'
import { performance } from 'node:perf_hooks'
import { DataSource, EntityManager, FindOneOptions, FindOptionsWhere, In, LessThan, Not, Raw } from 'typeorm'
import { Box } from '../entities/box.entity'
import { BoxLastActivity } from '../entities/box-last-activity.entity'
import { Runner } from '../entities/runner.entity'
import { BoxMigration } from '../entities/box-migration.entity'
import { Checkpoint } from '../entities/checkpoint.entity'
import { CheckpointOperation } from '../entities/checkpoint-operation.entity'
import { BoxCheckpointState } from '../entities/box-checkpoint-state.entity'
import { BoxState } from '../enums/box-state.enum'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { BoxMigrationState } from '../enums/box-migration-state.enum'
import { ConflictException, Injectable, Logger, NotFoundException, OnModuleDestroy, Optional } from '@nestjs/common'
import { BoxConflictError } from '../errors/box-conflict.error'
import { InjectDataSource } from '@nestjs/typeorm'
import { EventEmitter2 } from '@nestjs/event-emitter'
import { BaseRepository } from '../../common/repositories/base.repository'
import { BoxEvents } from '../constants/box-events.constants'
import { CHECKPOINT_CANCELLED_FOR_DELETION } from '../constants/checkpoint-deletion'
import { BoxStateCause, BoxStateUpdatedEvent } from '../events/box-state-updated.event'
import type { ActorKind } from '../../common/context/actor-kind.enum'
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
import { storedDenies, EXTENDED_OUTBOUND } from '../utils/extended-outbound'
import { canReplayOutbound, OutboundPolicy } from '../runner-adapter/network-policy'
import { BOX_WARM_POOL_UNASSIGNED_ORGANIZATION, BOX_CREATE_TIMEOUT_ERROR_REASON } from '../constants/box.constants'
import { TypedConfigService } from '../../config/typed-config.service'
import { WithInstrumentation } from '../../common/decorators/otel.decorator'
import { type PgTransactionName, withPgOperation } from '../../common/utils/pg-operation'
import type { BoxCreationQuotaService } from '../services/box-creation-quota.service'
import { BoxCreationAdmission } from '../enums/box-creation-admission.enum'
import { requireMayRun } from '../utils/terminal-agent'

// SQLSTATE lock_not_available — a statement waited longer than lock_timeout to
// acquire a lock.
const PG_LOCK_TIMEOUT_CODE = '55P03'
const PG_FOREIGN_KEY_VIOLATION_CODE = '23503'

// Both stop and the parked sweep copy the exact PostgreSQL timestamp.
// Only a completed operation can be replaced by another drain.
const OPEN_MIGRATIONS = `
  INSERT INTO box_migration ("boxId", state, "sourceRunnerId", "updatedAt")
  SELECT id, '${BoxMigrationState.PENDING_EXPORT}', "runnerId", "updatedAt" FROM migration_source
  ON CONFLICT ("boxId") DO UPDATE SET state = EXCLUDED.state, "updatedAt" = EXCLUDED."updatedAt",
    "sourceRunnerId" = EXCLUDED."sourceRunnerId", "operationId" = gen_random_uuid(), "runnerId" = NULL,
    "activeJobId" = NULL, "exportJobId" = NULL, archive = NULL, "arcPath" = '', "targetSequence" = 0, "blockReason" = NULL
  WHERE box_migration.state = '${BoxMigrationState.COMPLETED}' RETURNING "boxId"`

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
// The post-commit lookup-cache invalidation waits on Redis with no client-side
// command deadline, and a connected-but-silent Redis never rejects its command:
// without a local bound the already-committed admission would hold the create
// response until Redis answers. Same deadline style as the catalog-epoch read
// in image-resolver.service.ts; a missed invalidation expires with the cache
// TTL.
const CREATION_ADMISSION_CACHE_WAIT_TIMEOUT_MS = 1000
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

class DrainStartConflict extends ConflictException {
  constructor() {
    super('Box is on a draining runner. Retry after migration or drain cancellation.')
  }
}

// A box the migration marker may claim, with the stamp its claim copies.
type ParkedBox = { id: string }

// Columns the box table renames away from its property names. RETURNING
// answers in database column names, so these travel under their column keys
// and TypeORM would drop them from the entity — downstream consumers, the
// ADMITTED event's usage opening in particular, would bill a fallback value.
const RETURNING_COLUMN_RENAMES: Record<string, string> = {
  memory_mib: 'memoryMib',
  app_id: 'appId',
  environment_id: 'environmentId',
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

  /** Serialize runtime application and persistence against concurrent box writes. */
  async replaceOutbound(
    id: string,
    organizationId: string,
    policy: OutboundPolicy,
    apply: (box: Box, policy: OutboundPolicy) => Promise<void>,
  ): Promise<Box> {
    let attempted: Pick<Box, 'id' | 'organizationId' | 'name'> | undefined
    const transaction = this.manager.transaction(async (manager) => {
      await manager.query("SET LOCAL lock_timeout = '5s'")
      const box = await manager.findOne(Box, {
        where: { id, organizationId },
        lock: { mode: 'pessimistic_write' },
        loadEagerRelations: false,
      })
      if (!box) throw new NotFoundException('Box not found')
      if (box.state !== BoxState.STARTED || box.desiredState !== BoxDesiredState.STARTED || !box.runnerId) {
        throw new ConflictException('Outbound policy updates require a running box')
      }
      if (box.outboundDenyNet?.length && policy.deny_net === undefined) {
        throw new ConflictException('Specify deny_net explicitly to replace an existing deny list')
      }
      // The first binding and ordinary PUT share this row lock.
      const pins = await manager.query(
        `SELECT 1 FROM job WHERE "resourceType"='BOX' AND type='OUTBOUND_PROXY' AND "resourceId"=$1 LIMIT 1`,
        [box.id],
      )
      if (box.outboundProxyId || pins.length) throw new ProxyCoordinationRequired()
      const previous: OutboundPolicy = {
        mode: box.outboundEnabled ? 'enabled' : 'disabled',
        allow_net: box.outboundAllowNet ?? [],
        ...(policy.deny_net !== undefined || box.outboundDenyNet != null
          ? { deny_net: box.outboundDenyNet ?? [] }
          : {}),
      }
      await apply(box, policy)
      const update = {
        outboundEnabled: policy.mode === 'enabled',
        outboundAllowNet: policy.allow_net.length ? policy.allow_net : null,
        outboundDenyNet: storedDenies(policy.allow_net, policy.deny_net),
      }
      try {
        const stamped = await manager
          .createQueryBuilder()
          .update(Box)
          .set({ ...update, updatedAt: () => BOX_MONOTONIC_UPDATED_AT_SQL })
          .where('id = :id', { id })
          .returning(['updatedAt'])
          .execute()
        const rawUpdatedAt = (stamped.raw as Array<{ updatedAt: Date }>)[0]?.updatedAt
        if (rawUpdatedAt) box.updatedAt = rawUpdatedAt
      } catch (error) {
        try {
          if (
            !canReplayOutbound(previous) ||
            (box.outboundDenyNet == null && previous.allow_net.some((rule) => rule.includes(':')))
          ) {
            throw new Error('Cannot safely replay historical allow rules')
          }
          await apply(box, previous)
        } catch {
          throw new ConflictException(
            'Outbound persistence and rollback failed; live policy is uncertain, retry the complete update',
          )
        }
        throw error
      }
      Object.assign(box, update)
      attempted = { id: box.id, organizationId: box.organizationId, name: box.name }
      return box
    })
    const updated = await transaction.catch(async (error) => {
      if (!attempted) throw error
      // A lost commit acknowledgement cannot authorize an admission snapshot or watermark.
      try {
        await this.boxLookupCacheInvalidationService.invalidateAndWait(attempted)
      } catch {
        this.logger.warn(`Outbound cache invalidation incomplete for box ${id}`)
      }
      throw new ConflictException('Outbound policy commit is uncertain')
    })
    await this.invalidateLookupCacheOnUpdate(updated, updated)
    return updated
  }

  constructor(
    @InjectDataSource() dataSource: DataSource,
    eventEmitter: EventEmitter2,
    private readonly boxLookupCacheInvalidationService: BoxLookupCacheInvalidationService,
    @Optional() private readonly configService?: TypedConfigService,
    private readonly creationQuota?: BoxCreationQuotaService,
  ) {
    super(dataSource, eventEmitter, Box)
  }

  /**
   * Rejected Boxes due for compensation, oldest first, with the cursor the
   * caller must pass back to page past this one. `after` rotates the scan: a
   * page of rows that cannot be cleaned yet (runner outage) must not hide
   * newer rows behind the fixed oldest-first window, so the caller advances
   * the cursor and wraps back to the head when a page comes up short.
   *
   * The cursor carries the raw PostgreSQL timestamp, not a hydrated `Date`:
   * hydration truncates microseconds, and binding that truncated value back
   * as `afterUpdatedAt` re-includes the rows the page just returned whenever
   * they share one millisecond — the scan then repeats the same page forever
   * and starves everything behind it.
   */
  async findRejectedForCompensation(
    limit = 100,
    after?: { updatedAtMicros: string; id: string },
  ): Promise<{ boxes: Box[]; cursor?: { updatedAtMicros: string; id: string } }> {
    const queryBuilder = this.repository
      .createQueryBuilder('box')
      .where('box.creationAdmission = :admission', { admission: BoxCreationAdmission.REJECTED })
      .andWhere('box.state != :destroyed', { destroyed: BoxState.DESTROYED })
    if (after) {
      queryBuilder.andWhere('(box."creationAdmissionUpdatedAt", box.id) > (:afterUpdatedAt::timestamptz, :afterId)', {
        afterUpdatedAt: after.updatedAtMicros,
        afterId: after.id,
      })
    }
    const { entities, raw } = await queryBuilder
      .addSelect(
        // UTC ISO-8601 with all six fractional digits: the exact ordering key
        // PostgreSQL used for this page, no JS rounding.
        `to_char(box."creationAdmissionUpdatedAt" AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"')`,
        'cursor_updated_at',
      )
      .orderBy('box."creationAdmissionUpdatedAt"', 'ASC')
      .addOrderBy('box.id', 'ASC')
      .take(limit)
      .getRawAndEntities<{ cursor_updated_at: string | null }>()
    const lastRaw = raw[raw.length - 1]
    const cursor =
      lastRaw?.cursor_updated_at && entities.length > 0
        ? { updatedAtMicros: lastRaw.cursor_updated_at, id: entities[entities.length - 1].id }
        : undefined
    return { boxes: entities, cursor }
  }

  async countRejectedForCompensation(): Promise<number> {
    return this.repository.count({
      where: { creationAdmission: BoxCreationAdmission.REJECTED, state: Not(BoxState.DESTROYED) },
    })
  }

  async findExpiredPendingAdmission(olderThan: Date, limit = 100): Promise<Box[]> {
    return this.repository.find({
      where: {
        creationAdmission: BoxCreationAdmission.PENDING,
        creationAdmissionUpdatedAt: LessThan(olderThan),
        state: Not(BoxState.DESTROYED),
      },
      order: { creationAdmissionUpdatedAt: 'ASC' },
      take: limit,
    })
  }

  async transitionCreationAdmission(
    id: string,
    from: BoxCreationAdmission,
    to: BoxCreationAdmission,
    reason?: string,
  ): Promise<Box> {
    // The admission write shares the box row with runner callbacks and other
    // pessimistic writers; a bounded lock wait keeps a stuck transaction from
    // pinning a pooled connection on this hot path (see the file-head note on
    // lock timeouts). set_config only spans one connection, so the UPDATE
    // runs inside the same transaction. The ADMITTED commit additionally
    // refuses Boxes a concurrent delete or failure already moved past
    // recovery — quota must not be granted to a Box that can no longer serve.
    // After waiting for startup, READ COMMITTED rechecks eligibility on the
    // locked row. Compute the shared stamp from that version so both writers
    // cannot pick the same 1 ms floor. CREATE_BOX relies on exact equality.
    const admittedGuard =
      to === BoxCreationAdmission.ADMITTED
        ? `AND state NOT IN ('error', 'destroying', 'destroyed', 'archiving', 'archived')
           AND "desiredState" <> 'destroyed'`
        : ''
    const box = await withPgOperation({ name: 'box.admission_finalize_pg_txn' }, () =>
      this.manager.transaction(async (manager) => {
        await manager.query("SELECT set_config('lock_timeout', $1, true)", [`${CREATION_ADMISSION_LOCK_TIMEOUT_MS}ms`])
        const [rows] = (await manager.query(
          `WITH eligible AS (
           SELECT "updatedAt" FROM box
           WHERE box.id = $1 AND "creationAdmission" = $2 ${admittedGuard}
           FOR NO KEY UPDATE
         ), stamp AS (
           SELECT ${BOX_MONOTONIC_UPDATED_AT_SQL} AS stamp FROM eligible
         )
         UPDATE box
         SET "creationAdmission" = $3,
             "creationAdmissionReason" = $4,
             "creationAdmissionUpdatedAt" = stamp.stamp,
             "updatedAt" = stamp.stamp
         FROM stamp
         WHERE box.id = $1 AND box."updatedAt" < stamp.stamp
         RETURNING box.*`,
          [id, from, to, reason ?? null],
        )) as [Record<string, unknown>[], number]
        if (rows.length !== 1) throw new BoxConflictError()
        const row = this.mapRenamedReturningColumns(rows[0] as Record<string, unknown>)
        return manager.create(Box, row)
      }),
    )
    // Invalidate after COMMIT and await it — bounded by a local deadline: a
    // connected-but-silent Redis never rejects the pipeline, and the create
    // handler waits for this to return before answering. A delete issued inside
    // the transaction can be repopulated by a concurrent read that cannot yet
    // see the commit, and a fire-and-forget delete can land after the 201
    // reaches the client — either way the caller's first lookup 409s on a
    // stale pending row. A missed (timed out or failed) invalidation expires
    // with the cache TTL. The full exec projection rides along so the
    // committed write-through replaces the stale snapshot with the admitted
    // one (see the comment above the UPDATE).
    try {
      let timer: ReturnType<typeof setTimeout> | undefined
      try {
        await Promise.race([
          this.boxLookupCacheInvalidationService.invalidateAndWait({
            id: box.id,
            organizationId: box.organizationId,
            name: box.name,
            runnerId: box.runnerId,
            state: box.state,
            desiredState: box.desiredState,
            pending: box.pending,
            autoResume: box.autoResume,
            autoStop: box.autoStop,
            creationAdmission: box.creationAdmission,
            updatedAt: box.updatedAt,
          }),
          new Promise<never>((_, reject) => {
            timer = setTimeout(
              () => reject(new Error('Box lookup cache invalidation timed out')),
              CREATION_ADMISSION_CACHE_WAIT_TIMEOUT_MS,
            )
          }),
        ])
      } finally {
        clearTimeout(timer)
      }
    } catch (error) {
      this.logger.warn(`Post-commit cache invalidation incomplete for box ${box.id}: ${error}`)
    }
    return box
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
    if (combinedInsert && box.organizationId === BOX_WARM_POOL_UNASSIGNED_ORGANIZATION) {
      if (maxCreatedBoxes !== undefined || this.requiresRegistryCredentialLock(box)) throw new BoxConflictError()
      await this.insertPoolBox(box)
    } else if (combinedInsert && maxCreatedBoxes === undefined && this.requiresRegistryCredentialLock(box)) {
      // A speculative create with a proxy-routed image still needs the
      // credential guarantee; fold it into a single autocommit statement
      // (insertBoxWithCredentialLock) instead of paying a transaction.
      await this.insertBoxWithCredentialLock(box)
    } else {
      await this.withCreationAdmission(
        box.organizationId,
        box.id,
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
    }
    if (
      maxCreatedBoxes === undefined &&
      box.creationAdmission === BoxCreationAdmission.ADMITTED &&
      this.creationQuota?.enabled
    ) {
      void this.creationQuota.trackCommitted(box.organizationId, box.id)
    }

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

  // Turn the single-row INSERT into a SELECT so a failed admission check
  // writes neither a Box nor its activity marker.
  private async gatedBoxInsert(box: Box) {
    const manager = this.dataSource.manager
    const [insert, parameters] = await manager
      .createQueryBuilder()
      .insert()
      .into(Box)
      .values(box)
      .returning(['id', 'createdAt'])
      .getQueryAndParameters()
    // The builder answers `INSERT INTO "box"("c1",...) VALUES ($1, ..., DEFAULT, $k) RETURNING ...`:
    // entity-declared columns left undefined carry the DEFAULT token, so the
    // SELECT rewrite maps each token back to its metadata default (bound as a
    // parameter — PostgreSQL casts it to the column type) instead of parsing
    // the column list into one flat placeholder per column. The unit spec
    // below pins this rewrite against representative statements; the
    // integration suites (`registry-credential-deletion.integration.spec.ts`,
    // `box.column-defaults.integration.spec.ts`) build the real builder output
    // and compare both insert paths, so a TypeORM upgrade that changes the
    // shape or the defaults fails CI before production.
    const valuesAt = insert.indexOf(' VALUES (')
    if (valuesAt < 0) throw new Error('Unexpected Box insert statement shape')
    const columns = insert
      .slice(insert.indexOf('(') + 1, insert.indexOf(')'))
      .split(',')
      .map((name) => name.trim().replaceAll('"', ''))
    const valueTokens = insert
      .slice(valuesAt + ' VALUES ('.length, insert.indexOf(')', valuesAt))
      .split(',')
      .map((token) => token.trim())
    const boxMetadata = manager.connection.getMetadata(Box)
    const gatedParameters = [...parameters]
    const selectValues = valueTokens.map((token, index) => {
      if (token.toUpperCase() !== 'DEFAULT') return token
      const column = boxMetadata.columns.find((candidate) => candidate.databaseName === columns[index])
      const fallback = column?.default
      if (fallback === undefined || fallback === null) {
        // Columns declared without a decorator default carry the table's own
        // DEFAULT (NULL for the nullable bookkeeping columns); anything else
        // is a schema the gate cannot express and fails loudly.
        if (!column?.isNullable) {
          throw new Error(`Box insert gating needs a known default for column ${columns[index]}`)
        }
        gatedParameters.push(null)
        return `$${gatedParameters.length}`
      }
      // Scalar defaults bind as parameters (PostgreSQL casts them to the
      // column type); object defaults ride as their JSON text, the same value
      // the transactional path's table DEFAULT stores for jsonb columns — a
      // bare JS array would otherwise reach pg, which serializes it as a
      // Postgres array literal (`{}`) that jsonb reads as an empty object. An
      // SQL-expression default would go in as its literal text, so it fails
      // loudly instead of writing a wrong value.
      if (typeof fallback === 'function' || (typeof fallback === 'string' && /\(\s*\)\s*$/.test(fallback.trim()))) {
        throw new Error(`Box insert gating cannot bind the SQL-expression default of column ${columns[index]}`)
      }
      gatedParameters.push(typeof fallback === 'object' ? JSON.stringify(fallback) : fallback)
      return `$${gatedParameters.length}`
    })
    const gatedInsert = `${insert.slice(0, valuesAt)} SELECT ${selectValues.join(', ')}`
    return { gatedInsert, gatedParameters }
  }

  private async insertPoolBox(box: Box): Promise<void> {
    const { gatedInsert, gatedParameters } = await this.gatedBoxInsert(box)
    const rows = await this.dataSource.manager.query(
      `WITH stock AS (
        ${gatedInsert}
        WHERE EXISTS (SELECT 1 FROM runner WHERE id = $${gatedParameters.length + 1} AND NOT draining AND NOT unschedulable)
        RETURNING id, "createdAt"
      )
      INSERT INTO box_last_activity ("boxId", "lastActivityAt")
      SELECT id, "createdAt" FROM stock RETURNING "boxId"`,
      [...gatedParameters, box.runnerId],
    )
    if (!rows.length) throw new BoxConflictError()
  }

  // A proxy-routed image needs the organization's credential present for as
  // long as the Box it authors is invisible: deletion must fail while the
  // statement runs, and a credential deleted between resolve and insert must
  // not create the Box. Folding the shared lock, the Box row and its activity
  // marker into one autocommit statement keeps both guarantees while holding
  // the lock only for the statement's own duration — the speculative create
  // previously paid a four-round-trip transaction for the same guarantee.
  // bool_or consumes all candidates before insertion. Stopping at the first
  // match could leave the more specific credential unlocked during deletion.
  // The prefix test mirrors matchingCredential(): a credential prefix is ''
  // or ends in '/' (enforced by registry_credential_prefix_shape), so
  // starts_with() is the exact SQL counterpart of String.startsWith and
  // cannot be widened by wildcard characters in a prefix.
  private async insertBoxWithCredentialLock(box: Box): Promise<void> {
    const manager = this.dataSource.manager
    const { gatedInsert, gatedParameters } = await this.gatedBoxInsert(box)
    const { host, repository } = parseImageRef(upstreamRefOf(box.image))
    const credentialPath = `${repository}/`
    const [orgParam, hostParam, pathParam] = [
      gatedParameters.length + 1,
      gatedParameters.length + 2,
      gatedParameters.length + 3,
    ].map((i) => `$${i}`)
    let rows: Array<{ id: string }>
    try {
      rows = (await manager.query(
        `WITH locked_creds AS (
           SELECT "repositoryPrefix"
           FROM "registry_credential"
           WHERE "organizationId" = ${orgParam}
             AND "registryHost" = ${hostParam}
           FOR SHARE NOWAIT
         ),
         inserted_box AS (
           ${gatedInsert}
           WHERE (SELECT bool_or(starts_with(${pathParam}::text, "repositoryPrefix")) FROM locked_creds)
           RETURNING id, "createdAt"
         ),
         activity AS (
           INSERT INTO box_last_activity ("boxId", "lastActivityAt")
           SELECT id, "createdAt" FROM inserted_box
           ON CONFLICT ("boxId") DO UPDATE SET "lastActivityAt"=EXCLUDED."lastActivityAt"
         )
         SELECT id FROM inserted_box`,
        [...gatedParameters, box.organizationId, host, credentialPath],
      )) as Array<{ id: string }>
    } catch (error) {
      if ((error as { code?: string }).code === PG_LOCK_TIMEOUT_CODE) {
        this.logger.warn(
          {
            event: 'box.create.credential_lock_timeout',
            boxId: box.id,
            organizationId: box.organizationId,
            registryHost: host,
          },
          'Registry credential lock timed out during the speculative insert',
        )
        throw new ConflictException('Registry credential is being removed; retry box creation')
      }
      throw error
    }
    if (!rows.length) {
      this.logger.warn(
        {
          event: 'box.create.credential_missing',
          boxId: box.id,
          organizationId: box.organizationId,
          registryHost: host,
        },
        'Registry credential vanished between resolve and insert',
      )
      throw new ConflictException('Registry credential was removed during box creation; retry the request')
    }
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
    params: {
      updateData: Partial<Box>
      entity?: Box
      cause?: BoxStateCause
      maxCreatedBoxes?: number
      whereOrganizationId?: string
      /** Overrides the lifecycle columns the optimistic guard pins. The warm-
       * pool claim needs this because the fallback re-reads the row per
       * attempt: a row tombstoned by cleanup between the pick and the claim
       * would otherwise pin its own pending/destroyed values and be claimed
       * anyway. */
      whereLifecycle?: {
        state: BoxState
        desiredState: BoxDesiredState
        pending: boolean
        runnerId?: string
      }
    },
    raw?: false,
  ): Promise<Box>
  async update(
    id: string,
    params: {
      updateData: Partial<Box>
      entity?: Box
      cause?: BoxStateCause
      maxCreatedBoxes?: number
      /** Claims must only take a Box that is still pool stock: the optimistic
       * guard pins the row to the unassigned organization instead of whatever
       * the (possibly re-read) row currently says. */
      whereOrganizationId?: string
      whereLifecycle?: {
        state: BoxState
        desiredState: BoxDesiredState
        pending: boolean
        runnerId?: string
      }
    },
    raw = false,
  ): Promise<Box | void> {
    const { updateData, entity, maxCreatedBoxes, whereOrganizationId, whereLifecycle } = params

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
      throw new NotFoundException({ message: 'Box not found', code: 'not_found' })
    }

    const previousBox = { ...box }

    Object.assign(box, updateData)
    box.assertValid()
    const invariantChanges = box.enforceInvariants()

    const activityChanged =
      (previousBox.state !== box.state || previousBox.organizationId !== box.organizationId) &&
      ![BoxState.DESTROYING, BoxState.DESTROYED].includes(box.state)
    const hasWhereOverrides = whereOrganizationId !== undefined || whereLifecycle !== undefined
    if (maxCreatedBoxes === undefined && !hasWhereOverrides && activityChanged) {
      // No admission budget, no pinned-lifecycle overrides, and an activity
      // change to record: fold the box write and the last-activity upsert into
      // one CTE roundtrip.
      await this.updateWithLastActivity(previousBox, { ...updateData, ...invariantChanges }, box)
    } else {
      await this.withCreationAdmission(box.organizationId, box.id, maxCreatedBoxes, async (entityManager) => {
        const setValues: Record<string, unknown> = { ...updateData, ...invariantChanges }
        for (const key of Object.keys(setValues)) {
          if (setValues[key] === undefined) delete setValues[key]
        }
        const update = entityManager
          .createQueryBuilder()
          .update(Box)
          .set({ ...setValues, updatedAt: () => BOX_MONOTONIC_UPDATED_AT_SQL } as never)
          .where({
            id: previousBox.id,
            state: whereLifecycle?.state ?? previousBox.state,
            desiredState: whereLifecycle?.desiredState ?? previousBox.desiredState,
            pending: whereLifecycle?.pending ?? previousBox.pending,
            organizationId: whereOrganizationId ?? previousBox.organizationId,
            ...(whereLifecycle?.runnerId && {
              runnerId: whereLifecycle.runnerId,
              inboundEnabled: false,
              id: Raw(
                (alias) => `${alias} = :poolId AND NOT EXISTS
                (SELECT 1 FROM tunnel WHERE box_id = :poolId AND revoked_at IS NULL)`,
                { poolId: previousBox.id },
              ),
            }),
          })
        if (whereOrganizationId === BOX_WARM_POOL_UNASSIGNED_ORGANIZATION) {
          update.andWhere(
            '"runnerId" = :poolRunner AND EXISTS (SELECT 1 FROM runner WHERE id = :poolRunner AND NOT draining AND NOT unschedulable)',
            { poolRunner: previousBox.runnerId },
          )
        }
        const result = await update.returning(EXEC_SNAPSHOT_PROJECTION).execute()
        if (!result.affected) {
          throw new BoxConflictError()
        }
        // Hydrate from the RETURNING row: a concurrent optimistic update may
        // have committed between the pre-read and this statement, so the row as
        // of this write is the authoritative projection for the write-through.
        const stampedRow = result.raw?.[0] as Partial<Box> | undefined
        if (stampedRow) Object.assign(box, stampedRow)
        if (updateData.state === BoxState.DESTROYED && previousBox.runnerId) {
          const [released] = await entityManager.query(
            `WITH released AS (
              DELETE FROM job j WHERE j."resourceType"='BOX' AND j.type='OUTBOUND_PROXY' AND j."resourceId"=$1 AND j."runnerId"=$2
              AND j."completedAt" IS NOT NULL AND j."resultMetadata"::jsonb->>'phase'='stopped'
              AND NOT EXISTS (SELECT 1 FROM job p WHERE p."resourceType"='BOX' AND p.type='OUTBOUND_PROXY'
                 AND p."resourceId"=$1 AND p."completedAt" IS NULL)
              RETURNING j.payload::jsonb->>'pin' AS pin
            ), cleared AS (
              UPDATE box SET "outboundProxyId"=NULL,"outboundProxyUdp"=false FROM released
              WHERE id=$1 AND "outboundProxyId"::text=released.pin RETURNING id
            ) SELECT id FROM cleared`,
            [id, previousBox.runnerId],
          )
          if (released) Object.assign(box, { outboundProxyId: null, outboundProxyUdp: false })
          else if (previousBox.outboundProxyId) throw new BoxConflictError()
        }

        if (activityChanged) {
          await this.upsertLastActivity(entityManager, id, box.updatedAt)
        }
      })
    }
    if (
      maxCreatedBoxes === undefined &&
      previousBox.organizationId === BOX_WARM_POOL_UNASSIGNED_ORGANIZATION &&
      previousBox.organizationId !== box.organizationId &&
      box.creationAdmission === BoxCreationAdmission.ADMITTED &&
      this.creationQuota?.enabled
    ) {
      void this.creationQuota.trackCommitted(box.organizationId, box.id)
    }

    await this.publishCommittedUpdate(box, previousBox, params.cause)
    return box
  }

  async publishCommittedUpdate(
    box: Box,
    previousBox: OrganizationActivitySource & Pick<Box, 'name' | 'authToken' | 'inboundEnabled'>,
    cause?: BoxStateCause,
  ): Promise<void> {
    await this.invalidateLookupCacheOnUpdate(box, previousBox)
    this.emitUpdateEvents(box, previousBox, cause)
    await this.afterBoxWrite(box, previousBox)
  }

  private async withCreationAdmission(
    organizationId: string,
    boxId: string,
    maxCreatedBoxes: number | undefined,
    persist: (entityManager: EntityManager) => Promise<void>,
    singleInsertWithoutCallbacks = false,
    withoutTransaction = false,
  ): Promise<void> {
    if (maxCreatedBoxes === undefined) {
      return withoutTransaction ? persist(this.dataSource.manager) : this.dataSource.transaction(persist)
    }
    if (this.creationQuota?.enabled) {
      return this.creationQuota.run(organizationId, boxId, maxCreatedBoxes, persist)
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
    // Only admitted Boxes consume quota: stranded pending/rejected rows left by
    // a rollback must not permanently consume an organization's PG quota after
    // the legacy path takes over.
    return manager.count(Box, {
      where: {
        organizationId,
        creationAdmission: BoxCreationAdmission.ADMITTED,
        state: Not(In(BOX_CREATION_LIMIT_EXCLUDED_STATES)),
      },
    })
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
  ): Promise<{ box: Box; checkpointState: BoxCheckpointState | null }> {
    const { entities, raw } = await this.repository
      .createQueryBuilder('box')
      .leftJoin(BoxCheckpointState, 'checkpoint', 'checkpoint.boxId = box.id')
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
    return { box, checkpointState }
  }

  /** Explicit deletion fences checkpoint callbacks before the runner removes the target. */
  async deleteCheckpointTarget(selected: Box, selectedState: BoxCheckpointState, actorKind?: ActorKind): Promise<Box> {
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
      Object.assign(box, softDelete, {
        state: BoxState.ERROR,
        recoverable: false,
        failureCode: null,
        errorReason: CHECKPOINT_CANCELLED_FOR_DELETION,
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
        state: BoxState.ERROR,
        recoverable: false,
        failureCode: null,
        errorReason: CHECKPOINT_CANCELLED_FOR_DELETION,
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
    this.emitUpdateEvents(changed.box, changed.previous, { reason: 'checkpoint_cancelled', actorKind })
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

  async requestDestroy(box: Box, poolRunnerId?: string): Promise<Box> {
    const previousBox = { ...box }
    Object.assign(box, Box.getSoftDeleteUpdate(box))
    box.assertValid()
    const invariantChanges = box.enforceInvariants()
    const runnerRelease = invariantChanges.runnerId === null ? ', "runnerId" = NULL' : ''

    const poolGuard = poolRunnerId
      ? `AND "organizationId" = $7 AND "runnerId" = $8 AND "desiredState" <> $3
         AND EXISTS (SELECT 1 FROM runner WHERE id = $8 AND (draining OR unschedulable))`
      : ''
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
           ${poolGuard}
         RETURNING id, "runnerId", "updatedAt"
       ), credentials AS (
         DELETE FROM secret_credential
         WHERE box_id IN (SELECT id FROM destroyed)
       )
       SELECT id, "runnerId", "updatedAt" FROM destroyed`,
      [
        box.id,
        box.name,
        BoxDesiredState.DESTROYED,
        previousBox.state,
        previousBox.pending,
        box.pending,
        ...(poolRunnerId ? [BOX_WARM_POOL_UNASSIGNED_ORGANIZATION, poolRunnerId] : []),
      ],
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
      ownsLock?: () => Promise<boolean>
      warmAdmission?: { organizationId: string; limit: number }
      onPersist?: (manager: EntityManager) => Promise<void>
      transactionSpanName?: PgTransactionName
      cause?: BoxStateCause
      onLocked?: (manager: EntityManager, current: Box) => Promise<void>
    },
  ): Promise<Box> {
    const { updateData, whereCondition, lockTimeoutMs } = params

    const persist = async (entityManager: EntityManager) => {
      if (lockTimeoutMs !== undefined) {
        await entityManager.query("SELECT set_config('lock_timeout', $1, true)", [`${lockTimeoutMs}ms`])
      }
      if (params.warmAdmission) {
        const { organizationId, limit } = params.warmAdmission
        await this.acquireCreationAdmissionLock(entityManager, organizationId, {
          remainingMs: CREATION_ADMISSION_LOCK_TIMEOUT_MS,
        })
        const count = await this.countForCreationAdmission(entityManager, organizationId)
        if (count >= limit) throw new BoxCreationLimitExceededError(count, limit)
      }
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

      // Waiting for this row can outlive the Redis owner without changing any Box fields.
      if (!box || (params.ownsLock && !(await params.ownsLock()))) {
        throw new BoxConflictError()
      }

      if (
        box.state === BoxState.STOPPED &&
        updateData.desiredState === BoxDesiredState.STARTED &&
        (await this.isDraining(entityManager, box.runnerId))
      )
        throw new DrainStartConflict()
      if (box.desiredState !== BoxDesiredState.STARTED && updateData.desiredState === BoxDesiredState.STARTED)
        await requireMayRun(entityManager, box)
      await params.onLocked?.(entityManager, box)
      await params.onPersist?.(entityManager)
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

      const stopped =
        previousBox.state !== BoxState.STOPPED &&
        box.state === BoxState.STOPPED &&
        box.desiredState === BoxDesiredState.STOPPED &&
        !box.pending
      const opened =
        stopped &&
        box.organizationId !== BOX_WARM_POOL_UNASSIGNED_ORGANIZATION &&
        (await this.isDraining(entityManager, box.runnerId)) &&
        (await this.openMigrations(entityManager, [box])) > 0
      return [box, previousBox, opened] as const
    }

    // Post-commit events can start independent billing and activity transactions.
    const [updatedBox, previousBox, openedMigration] = await (params.transactionSpanName
      ? withPgOperation({ name: params.transactionSpanName }, () => this.manager.transaction(persist))
      : this.manager.transaction(persist))

    if (openedMigration) this.eventEmitter.emit(BoxEvents.MIGRATION_OPENED, id)
    await this.invalidateLookupCacheOnUpdate(updatedBox, previousBox)
    this.emitUpdateEvents(updatedBox, previousBox, params.cause)
    await this.afterBoxWrite(updatedBox, previousBox)
    return updatedBox
  }

  private async isDraining(manager: EntityManager, runnerId?: string | null): Promise<boolean> {
    if (!runnerId) return false
    const runner = await manager.findOne(Runner, {
      select: { draining: true },
      where: { id: runnerId },
      lock: { mode: 'pessimistic_read' },
    })
    return !!runner?.draining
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
        // Check the owner returned by the locked write, including a concurrent
        // switch to B. Throwing rolls back the proxy intent and its timestamp.
        if (await this.isDraining(entityManager, raw.runnerId)) throw new DrainStartConflict()
        await requireMayRun(entityManager, raw)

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
      if (err instanceof DrainStartConflict || (err as { code?: string }).code === PG_LOCK_TIMEOUT_CODE) {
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
    const capableSource = entityManager
      .createQueryBuilder()
      .subQuery()
      .select('1')
      .from(Runner, 'source')
      .where('source.id = box."runnerId"')
      .andWhere('source.apiVersion = :apiVersion')
      .andWhere('source.capabilities @> :capabilities')

    return entityManager
      .createQueryBuilder(Box, 'box')
      .select('box.id', 'id')
      .where('box.runnerId IN (:...runnerIds)', { runnerIds })
      .andWhere({ organizationId: Not(BOX_WARM_POOL_UNASSIGNED_ORGANIZATION) })
      .andWhere('box.state = :state', { state: BoxState.STOPPED })
      .andWhere('box.desiredState = :desiredState', { desiredState: BoxDesiredState.STOPPED })
      .andWhere('box.pending = false')
      .andWhere(
        `((box."outboundDenyNet" IS NULL AND COALESCE(cardinality(box."outboundAllowNet"),0) <= 10)
          OR EXISTS ${capableSource.getQuery()})`,
        { apiVersion: '2', capabilities: JSON.stringify([EXTENDED_OUTBOUND]) },
      )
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
    const rows: Array<{ boxId: string }> = await entityManager.query(
      `WITH migration_source AS (SELECT id, "runnerId", "updatedAt" FROM box WHERE id = ANY($1))
       ${OPEN_MIGRATIONS}`,
      [parked.map((box) => box.id)],
    )
    return rows.length
  }

  async completeCreateBox(boxId: string, runnerId: string, updateData: Partial<Box>): Promise<Box | null> {
    const update = this.manager
      .createQueryBuilder()
      .update(Box)
      // Stamp the write with the same DB-monotonic clock as every other Box
      // write: the completion CTE must not regress the row's updatedAt below
      // the last committed stamp, or the exec-snapshot guard would reject the
      // next legitimate write-through. The activity CTE inherits this value.
      .set({ ...updateData, pending: false, updatedAt: () => BOX_MONOTONIC_UPDATED_AT_SQL } as never)
      .where({ id: boxId, runnerId, desiredState: BoxDesiredState.STARTED, pending: true })
      // CREATE_BOX never writes STARTING — only START_BOX does — so STARTING
      // is a state some other operation owns and must stay out of the
      // completion whitelist.
      .andWhere('state IN (:...states)', {
        states: [BoxState.UNKNOWN, BoxState.CREATING],
      })
      // A still-incomplete job on this box's runner means another lifecycle
      // operation owns the row; the verdict must not overwrite its effects.
      // IDX_UNIQUE_INCOMPLETE_JOB indexes exactly this (resourceType,
      // resourceId, runnerId) WHERE "completedAt" IS NULL predicate.
      .andWhere(
        `NOT EXISTS (SELECT 1 FROM job active WHERE active."resourceType" = 'BOX' AND active."resourceId" = "box"."id"::text AND active."runnerId" = "box"."runnerId"::text AND active."completedAt" IS NULL)`,
      )
      .andWhere('EXISTS (SELECT 1 FROM previous_box WHERE previous_box.id = "box"."id")')
      .returning('*')
    const [updateStatement, parameters] = update.getQueryAndParameters()
    const previousIdParameter = parameters.length + 1
    // RETURNING * answers in database column names; app_id, environment_id and
    // memory_mib are the columns this table renames away from its property
    // names, so they travel under their column keys.
    const rows: Array<Partial<Box> & { previousState: BoxState }> = await this.manager.query(
      `WITH previous_box AS (
         SELECT id, state FROM box WHERE id = $${previousIdParameter} FOR UPDATE
       ), updated_box AS (${updateStatement}), activity AS (
         INSERT INTO box_last_activity ("boxId", "lastActivityAt")
         SELECT id, "updatedAt" FROM updated_box
         ON CONFLICT ("boxId") DO UPDATE SET "lastActivityAt" = EXCLUDED."lastActivityAt"
         RETURNING "boxId"
       )
       SELECT updated_box.*, previous_box.state AS "previousState"
       FROM updated_box JOIN previous_box ON previous_box.id = updated_box.id`,
      [...parameters, boxId],
    )
    if (rows.length === 0) return null

    // create() maps by property name, so the renamed columns are handed over
    // explicitly before both snapshots.
    const { previousState, ...row } = rows[0]
    const returned = this.mapRenamedReturningColumns(row)
    const box = this.manager.create(Box, returned)
    const previousBox = this.manager.create(Box, { ...returned, state: previousState, pending: true })
    this.emitUpdateEvents(box, previousBox)
    // Fire-and-forget: the terminal write must not wait on the Redis sweep — a stale lookup entry self-heals within the cache's 10s TTL, and callers needing strict ordering use invalidateAndWait.
    this.invalidateLookupCacheOnUpdate(box, previousBox)
    await this.afterBoxWrite(box, previousBox)
    return box
  }

  /**
   * Writes a CREATE_BOX job's FAILED verdict onto its box in one guarded,
   * atomic statement — the failure-side twin of completeCreateBox.
   *
   * The guard pins the intended outcome, not the state the caller last read:
   * only a row still creating (UNKNOWN or CREATING — CREATE_BOX never writes
   * STARTING — pending, desired STARTED) on the failing job's own runner, and
   * with no still-incomplete job left on that runner, matches. A box an
   * earlier or racing delivery already completed or failed, recovered,
   * destroyed, or moved to another runner matches nothing and answers null
   * instead of being overwritten, so redeliveries are idempotent no-ops.
   * Callers must treat null as "the row moved on" and drop the delivery, like
   * completeCreateBox's.
   *
   * The previous_box CTE is also the concurrency gate: two deliveries targeting
   * the same row serialize on its FOR UPDATE, and the loser re-evaluates the
   * guard against the committed row.
   */
  async failCreateBox(boxId: string, runnerId: string, updateData: Partial<Box>): Promise<Box | null> {
    const update = this.manager
      .createQueryBuilder()
      .update(Box)
      // Stamp the write with the same DB-monotonic clock as every other Box
      // write (see completeCreateBox): the ERROR transition must not regress
      // the row's updatedAt below the last committed stamp, or the
      // exec-snapshot guard would reject the next legitimate write-through.
      // pending:false matches the entity invariant the old optimistic write
      // applied for an ERROR row (enforceInvariants).
      .set({ ...updateData, pending: false, updatedAt: () => BOX_MONOTONIC_UPDATED_AT_SQL } as never)
      .where({ id: boxId, runnerId, desiredState: BoxDesiredState.STARTED, pending: true })
      .andWhere('state IN (:...states)', {
        states: [BoxState.UNKNOWN, BoxState.CREATING],
      })
      // Same fence as completeCreateBox: an unfinished job on this box's
      // runner means another lifecycle operation owns the row, and the verdict
      // must not overwrite its effects. IDX_UNIQUE_INCOMPLETE_JOB indexes
      // exactly this (resourceType, resourceId, runnerId) WHERE "completedAt"
      // IS NULL predicate.
      .andWhere(
        `NOT EXISTS (SELECT 1 FROM job active WHERE active."resourceType" = 'BOX' AND active."resourceId" = "box"."id"::text AND active."runnerId" = "box"."runnerId"::text AND active."completedAt" IS NULL)`,
      )
      .andWhere('EXISTS (SELECT 1 FROM previous_box WHERE previous_box.id = "box"."id")')
      .returning('*')
    const [updateStatement, parameters] = update.getQueryAndParameters()
    const previousIdParameter = parameters.length + 1
    const rows: Array<Partial<Box> & { previousState: BoxState }> = await this.manager.query(
      `WITH previous_box AS (
         SELECT id, state FROM box WHERE id = $${previousIdParameter} FOR UPDATE
       ), updated_box AS (${updateStatement}), activity AS (
         INSERT INTO box_last_activity ("boxId", "lastActivityAt")
         SELECT id, "updatedAt" FROM updated_box
         ON CONFLICT ("boxId") DO UPDATE SET "lastActivityAt" = EXCLUDED."lastActivityAt"
         RETURNING "boxId"
       )
       SELECT updated_box.*, previous_box.state AS "previousState"
       FROM updated_box JOIN previous_box ON previous_box.id = updated_box.id`,
      [...parameters, boxId],
    )
    if (rows.length === 0) return null

    const { previousState, ...row } = rows[0]
    const returned = this.mapRenamedReturningColumns(row)
    const box = this.manager.create(Box, returned)
    const previousBox = this.manager.create(Box, { ...returned, state: previousState, pending: true })
    this.emitUpdateEvents(box, previousBox)
    // Fire-and-forget: the terminal write must not wait on the Redis sweep — a stale lookup entry self-heals within the cache's 10s TTL, and callers needing strict ordering use invalidateAndWait.
    this.invalidateLookupCacheOnUpdate(box, previousBox)
    await this.afterBoxWrite(box, previousBox)
    return box
  }

  /**
   * Starts a box that a startup timeout marked ERROR while its CREATE_BOX job
   * went on to finish on the runner.
   */
  async recoverFromCreateTimeout(boxId: string, daemonVersion?: string): Promise<Box | null> {
    return this.recoverErroredCreatedBox(boxId, { errorReason: BOX_CREATE_TIMEOUT_ERROR_REASON }, daemonVersion)
  }

  /**
   * Starts a box that a reconciliation pass marked ERROR while its CREATE_BOX
   * job went on to finish on the runner. The guard is the marker the sync
   * error write records — the words kept as this control plane's
   * (`runnerReported` false; a transport or store error answering the runner,
   * not the runner's own report of a failed create) — so a create the runner
   * really failed matches nothing and answers null, whatever it claimed.
   */
  async recoverFromReconciliationError(boxId: string, daemonVersion?: string): Promise<Box | null> {
    return this.recoverErroredCreatedBox(boxId, { runnerReported: false }, daemonVersion)
  }

  /**
   * One guarded statement behind both rescues: a box that moved on — different
   * state, desired state, or error guard — matches nothing and answers null
   * instead of being started from a stale decision. Events, cache invalidation,
   * and organization activity run exactly as in completeCreateBox, because this
   * STARTED transition is what opens the box's usage period.
   */
  private async recoverErroredCreatedBox(
    boxId: string,
    errorGuard: { errorReason?: string; runnerReported?: boolean },
    daemonVersion?: string,
  ): Promise<Box | null> {
    const update = this.manager
      .createQueryBuilder()
      .update(Box)
      // Same DB-monotonic stamp as every other Box write (see completeCreateBox):
      // the rescue's STARTED transition is what opens the usage period, and an
      // unstamped write would regress updatedAt below the error write's stamp.
      .set({
        state: BoxState.STARTED,
        errorReason: null,
        failureCode: null,
        pending: false,
        // The rescue retires the error markers with the reason: a STARTED row
        // carries neither a stale recoverability claim nor the control-plane
        // words the guard matched on.
        recoverable: false,
        runnerReported: false,
        ...(daemonVersion ? { daemonVersion } : {}),
        updatedAt: () => BOX_MONOTONIC_UPDATED_AT_SQL,
      } as never)
      .where({
        id: boxId,
        state: BoxState.ERROR,
        desiredState: BoxDesiredState.STARTED,
        // A commercially rejected Box never held a quota slot, and starting it
        // here would count one (HEXISTS on an absent reservation answers
        // BoxConflictError); its rejection is final.
        creationAdmission: Not(BoxCreationAdmission.REJECTED),
        ...errorGuard,
      })
      .returning('*')
    const [updateStatement, parameters] = update.getQueryAndParameters()
    // RETURNING * answers in database column names; the guarded UPDATE pins
    // the previous state to ERROR, so no previous_box CTE is needed to know it.
    const rows: Array<Partial<Box>> = await this.manager.query(
      `WITH updated_box AS (${updateStatement}), activity AS (
         INSERT INTO box_last_activity ("boxId", "lastActivityAt")
         SELECT id, "updatedAt" FROM updated_box
         ON CONFLICT ("boxId") DO UPDATE SET "lastActivityAt" = EXCLUDED."lastActivityAt"
         RETURNING "boxId"
       )
       SELECT updated_box.* FROM updated_box`,
      parameters,
    )
    if (rows.length === 0) return null

    // The guarded UPDATE pins the previous state to ERROR, so no previous_box
    // CTE is needed to know it.
    const returned = this.mapRenamedReturningColumns(rows[0] as Record<string, unknown>)
    const box = this.manager.create(Box, returned)
    const previousBox = this.manager.create(Box, { ...returned, state: BoxState.ERROR, pending: true })
    this.emitUpdateEvents(box, previousBox)
    this.invalidateLookupCacheOnUpdate(box, previousBox)
    await this.afterBoxWrite(box, previousBox)
    return box
  }

  /** Reconciles an admitted ERROR box to STARTED or STOPPED, refreshing updatedAt/activity, cache, events, and org activity in order. */
  async reconcileFromError(
    boxId: string,
    expectedDesiredState: BoxDesiredState,
    runnerId: string,
    targetState: BoxState.STARTED | BoxState.STOPPED,
  ): Promise<Box | null> {
    if (expectedDesiredState === BoxDesiredState.DESTROYED) return null
    const targetDesiredState = targetState === BoxState.STARTED ? BoxDesiredState.STARTED : BoxDesiredState.STOPPED
    const [updateStatement, parameters] = this.manager
      .createQueryBuilder()
      .update(Box)
      .set({
        state: targetState,
        desiredState: targetDesiredState,
        pending: false,
        errorReason: null,
        failureCode: null,
        recoverable: false,
        runnerReported: false,
        updatedAt: () => BOX_MONOTONIC_UPDATED_AT_SQL,
      } as never)
      .where({
        id: boxId,
        state: BoxState.ERROR,
        desiredState: expectedDesiredState,
        pending: false,
        runnerId,
        creationAdmission: BoxCreationAdmission.ADMITTED,
      })
      .returning('*')
      .getQueryAndParameters()
    const rows: Array<Partial<Box>> = await this.manager.query(
      `WITH updated_box AS (${updateStatement}), activity AS (
         INSERT INTO box_last_activity ("boxId", "lastActivityAt")
         SELECT id, "updatedAt" FROM updated_box
         ON CONFLICT ("boxId") DO UPDATE SET "lastActivityAt" = EXCLUDED."lastActivityAt"
         RETURNING "boxId"
       )
       SELECT updated_box.* FROM updated_box`,
      parameters,
    )
    if (rows.length === 0) return null

    const returned = this.mapRenamedReturningColumns(rows[0] as Record<string, unknown>)
    const box = this.manager.create(Box, returned)
    const previousBox = this.manager.create(Box, {
      ...returned,
      state: BoxState.ERROR,
      desiredState: expectedDesiredState,
      pending: false,
    })
    await this.invalidateLookupCacheOnUpdate(box, previousBox)
    this.emitUpdateEvents(box, previousBox)
    await this.afterBoxWrite(box, previousBox)
    return box
  }

  /** Copy a RETURNING row with the box table's renamed columns (see
   * RETURNING_COLUMN_RENAMES) mapped back to their property names, so entity
   * hydration cannot silently drop them. */
  private mapRenamedReturningColumns(row: Record<string, unknown>): Record<string, unknown> {
    const mapped = { ...row }
    for (const [column, property] of Object.entries(RETURNING_COLUMN_RENAMES)) {
      if (column in mapped) {
        mapped[property] = mapped[column]
        delete mapped[column]
      }
    }
    return mapped
  }

  private async updateWithLastActivity(
    previousBox: Pick<Box, 'id' | 'state' | 'desiredState' | 'pending' | 'organizationId' | 'runnerId'>,
    updateData: Partial<Box>,
    box: Box,
  ): Promise<void> {
    const setValues: Record<string, unknown> = { ...updateData }
    for (const key of Object.keys(setValues)) {
      if (setValues[key] === undefined) delete setValues[key]
    }
    const update = this.manager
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
    const stopped =
      previousBox.state !== BoxState.STOPPED &&
      box.state === BoxState.STOPPED &&
      box.desiredState === BoxDesiredState.STOPPED &&
      !box.pending
    if (stopped) update.andWhere('"runnerId" IS NOT DISTINCT FROM :source', { source: previousBox.runnerId ?? null })
    const [updateStatement, parameters] = update.getQueryAndParameters()
    const checkDrain = stopped && previousBox.runnerId && box.organizationId !== BOX_WARM_POOL_UNASSIGNED_ORGANIZATION
    // Read the new stamp from RETURNING. A drain begun after the statement
    // snapshot is covered by the parked sweep and the start-side guard.
    const migration = checkDrain
      ? `, migration_source AS (
         SELECT b.id, b."runnerId", b."updatedAt" FROM updated_box b
         JOIN runner r ON r.id = b."runnerId" WHERE r.draining
       ), opened AS (${OPEN_MIGRATIONS})`
      : ''
    const rows = (await this.manager.query(
      `WITH updated_box AS (${updateStatement}), activity AS (
         INSERT INTO box_last_activity ("boxId", "lastActivityAt")
         SELECT id, "updatedAt" FROM updated_box
         ON CONFLICT ("boxId") DO UPDATE SET "lastActivityAt" = EXCLUDED."lastActivityAt"
         RETURNING "boxId"
       )
       ${migration}
       SELECT updated_box.*${checkDrain ? ', EXISTS(SELECT 1 FROM opened) AS opened' : ''} FROM updated_box`,
      parameters,
    )) as Array<Partial<Box> & { opened?: boolean }>
    if (rows.length === 0) throw new BoxConflictError()
    const { opened, ...stamped } = rows[0]
    Object.assign(box, stamped)
    if (opened) this.eventEmitter.emit(BoxEvents.MIGRATION_OPENED, box.id)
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
      invalidated = this.boxLookupCacheInvalidationService.invalidateAndWait({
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
        creationAdmission: updatedBox.creationAdmission,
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
    cause?: BoxStateCause,
  ): void {
    if (previousBox.state !== updatedBox.state) {
      this.eventEmitter.emit(
        BoxEvents.STATE_UPDATED,
        new BoxStateUpdatedEvent(updatedBox, previousBox.state, updatedBox.state, cause),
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

export class ProxyCoordinationRequired extends ConflictException {
  constructor() {
    super('An outbound proxy owns this Box')
  }
}
