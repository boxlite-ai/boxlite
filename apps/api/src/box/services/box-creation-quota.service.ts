/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { randomUUID } from 'node:crypto'
import { InjectRedis } from '@nestjs-modules/ioredis'
import { Injectable, Logger } from '@nestjs/common'
import { OnEvent } from '@nestjs/event-emitter'
import { Cron, CronExpression } from '@nestjs/schedule'
import { Redis } from 'ioredis'
import { DataSource, EntityManager, In, MoreThan, Not } from 'typeorm'
import { TypedConfigService } from '../../config/typed-config.service'
import { BoxEvents } from '../constants/box-events.constants'
import { BOX_WARM_POOL_UNASSIGNED_ORGANIZATION } from '../constants/box.constants'
import { isBoxCommerciallyAdmitted } from '../utils/box-admission.util'
import { startFlightWait, trackFlight } from '../../common/utils/singleflight.util'
import { Box } from '../entities/box.entity'
import { BoxState } from '../enums/box-state.enum'
import { BoxCreationAdmission } from '../enums/box-creation-admission.enum'
import { BoxStateUpdatedEvent } from '../events/box-state-updated.event'
import { BoxCreationAdmissionUnavailableError, BoxCreationLimitExceededError } from '../errors/box-creation-limit.error'
import { BoxConflictError } from '../errors/box-conflict.error'
import { LockOwnershipLostError, RedisLockProvider, withRedisLockLease } from '../common/redis-lock.provider'
import { BOX_CREATION_LIMIT_EXCLUDED_STATES } from '../repositories/box.repository'

// The reservation stamp comes from the Redis clock, not the caller's: the
// reservation is compared against the Redis TIME of a reconciliation's
// BEGIN below, so a replica whose local clock skews against Redis cannot
// push a fresh reservation through the grace window by skew alone.
const ACQUIRE = `
local t = redis.call('TIME')
local now = math.floor(t[1] * 1000 + t[2] / 1000)
if redis.call('EXISTS', KEYS[1]) == 0 or redis.call('EXISTS', KEYS[3]) == 0 then
  redis.call('DEL', KEYS[3])
  return {-1, 0}
end
local existingCount = tonumber(redis.call('GET', KEYS[1]))
if existingCount > 0 and redis.call('EXISTS', KEYS[2]) == 0 then
  redis.call('DEL', KEYS[3])
  return {-1, 0}
end
if redis.call('HEXISTS', KEYS[2], ARGV[2]) == 1 then
  return {2, existingCount}
end
local current = redis.call('INCR', KEYS[1])
if current > tonumber(ARGV[1]) then
  redis.call('DECR', KEYS[1])
  return {0, current - 1}
end
local reservation = 'reserved:' .. now .. ':' .. ARGV[3]
redis.call('HSET', KEYS[2], ARGV[2], reservation)
return {1, current, reservation}`

const PIN_WARM = `
if redis.call('HGET', KEYS[1], ARGV[1]) ~= ARGV[2] then return 0 end
redis.call('HSET', KEYS[1], ARGV[1], 'pinned:' .. ARGV[2])
return 1`

// A create-path failure report can race a rescue: the late ERROR event still
// carries the create-path state it transitioned from, while the rescue's
// STARTED event already converted the entry to active: (TRACK_ACTIVE). An
// unconditional HDEL there would delete a live Box's slot and DECR the count
// it still uses, under-counting past the limit. When the reported oldState is
// still a create-path state and the entry carries the active stamp, a later
// rescue owns the slot and the release is skipped; a reservation or a
// steady-state transition (e.g. STARTED -> ERROR) releases as before. A
// skipped release of a genuinely dead Box self-corrects through the next
// reconciliation pass, which reads the current PostgreSQL row.
// RELEASE's rescue-keep skip answers this sentinel instead of 0 so the caller
// can tell "a rescue owns the slot" apart from "nothing to delete". The
// scalar values already in use across the scripts are -1/-2 (ownership/lease
// losses) and the current count or size (>= 0), so -3 is free. Observability
// only: release() logs it, and no caller branches on RELEASE's result.
const RELEASE_RESCUE_KEEP = -3

const RELEASE = `
if ARGV[2] == '${BoxState.UNKNOWN}' or ARGV[2] == '${BoxState.CREATING}' or ARGV[2] == '${BoxState.STARTING}' then
  local value = redis.call('HGET', KEYS[2], ARGV[1])
  if value and string.sub(value, 1, 7) == 'active:' then
    return ${RELEASE_RESCUE_KEEP}
  end
end
local removed = redis.call('HDEL', KEYS[2], ARGV[1])
if removed == 1 and redis.call('EXISTS', KEYS[1]) == 1 then
  return redis.call('DECR', KEYS[1])
end
return 0`

// A timed-out ACQUIRE may still have committed its reservation server-side
// (the deadline rejects the wait, not the script), while the create it
// answered fails and never persists a row. Reconciliation deliberately leaves
// a fresh row-less reservation alone for the grace window, so the next create
// — a fresh box id reserving a second slot — can falsely 429 near the limit.
// This eval clears the slot only while the hash entry still ends in this
// attempt's own token. The stamp inside the stored reserved:<ts>:<token>
// value is written by the script itself from the Redis clock, so the caller
// cannot reconstruct the full value; the token suffix identifies the attempt
// (randomUUID, longer than any stamp segment) and excludes an entry another
// writer converted or re-reserved, whose trailing token differs.
const RELEASE_OWNED_RESERVATION = `
if redis.call('HEXISTS', KEYS[2], ARGV[1]) == 0 then return 0 end
local value = redis.call('HGET', KEYS[2], ARGV[1])
if string.sub(value, -(string.len(ARGV[2]) + 1)) ~= ':' .. ARGV[2] then return 0 end
redis.call('HDEL', KEYS[2], ARGV[1])
if redis.call('EXISTS', KEYS[1]) == 1 then
  return redis.call('DECR', KEYS[1])
end
return 0`

const RELEASE_OBSERVED = `
if ARGV[2] ~= '' and redis.call('GET', KEYS[3]) ~= ARGV[2] then return -2 end
if redis.call('HGET', KEYS[2], ARGV[1]) ~= ARGV[3] then return 0 end
local removed = redis.call('HDEL', KEYS[2], ARGV[1])
if removed == 1 and redis.call('EXISTS', KEYS[1]) == 1 then
  return redis.call('DECR', KEYS[1])
end
return 0`

// The active stamp is written from the Redis clock, not the caller's local
// clock: reconciliation compares these stamps against a startedAt that the
// BEGIN_RECONCILIATION script returns from the same redis.call('TIME') (a
// read-only command, allowed inside scripts). A replica whose local clock
// skews against the tracking writer's must not read a Box committed after
// the reconciliation began as stale.
const TRACK_ACTIVE = `
local t = redis.call('TIME')
local now = math.floor(t[1] * 1000 + t[2] / 1000)
if redis.call('EXISTS', KEYS[1]) == 0 or redis.call('EXISTS', KEYS[3]) == 0 then
  redis.call('DEL', KEYS[3])
  return -1
end
local current = tonumber(redis.call('GET', KEYS[1]))
if current > 0 and redis.call('EXISTS', KEYS[2]) == 0 then
  redis.call('DEL', KEYS[3])
  return -1
end
if redis.call('HEXISTS', KEYS[2], ARGV[1]) == 1 then
  redis.call('HSET', KEYS[2], ARGV[1], 'active:' .. now)
  return 0
end
redis.call('HSET', KEYS[2], ARGV[1], 'active:' .. now)
redis.call('INCR', KEYS[1])
return 1`

const ENSURE_ACTIVE = `
if ARGV[2] ~= '' and redis.call('GET', KEYS[3]) ~= ARGV[2] then return -2 end
local observedAt = tonumber(ARGV[1])
for index = 3, #ARGV do
  local boxId = ARGV[index]
  local existing = redis.call('HGET', KEYS[2], boxId)
  if existing then
    local existingAt = tonumber(string.match(existing, '^active:(%d+)$') or '0')
    if existingAt < observedAt then
      redis.call('HSET', KEYS[2], boxId, 'active:' .. ARGV[1])
    end
  else
    redis.call('HSET', KEYS[2], boxId, 'active:' .. ARGV[1])
    redis.call('INCR', KEYS[1])
  end
end
return 0`

const BEGIN_RECONCILIATION = `
if ARGV[1] ~= '' and redis.call('GET', KEYS[4]) ~= ARGV[1] then return {-2} end
if redis.call('EXISTS', KEYS[1]) == 0 or redis.call('EXISTS', KEYS[3]) == 0 then
  redis.call('DEL', KEYS[3])
else
  local current = tonumber(redis.call('GET', KEYS[1]))
  if current > 0 and redis.call('EXISTS', KEYS[2]) == 0 then
    redis.call('DEL', KEYS[3])
  end
end
redis.call('SET', KEYS[1], '0', 'NX')
local t = redis.call('TIME')
return {0, math.floor(t[1] * 1000 + t[2] / 1000)}`

const FINISH_RECONCILIATION = `
if ARGV[1] ~= '' and redis.call('GET', KEYS[4]) ~= ARGV[1] then return -2 end
if redis.call('EXISTS', KEYS[1]) == 0 then
  redis.call('DEL', KEYS[3])
  return -1
end
local size = redis.call('HLEN', KEYS[2])
redis.call('SET', KEYS[1], size)
redis.call('SET', KEYS[3], '1')
return size`

const RESERVATION_GRACE_MS = 5 * 60 * 1000
const RECONCILE_BATCH_SIZE = 200
// When a cold-organization repair attempt declines (another replica holds the
// 60s lease), the create polls the bounded acquire while that repair lands
// instead of failing outright. Bounded so a stuck sibling still answers with
// the retryable unavailable error instead of holding creates forever.
const REINITIALIZE_ATTEMPTS = 3
const REINITIALIZE_POLL_MS = 250
// The scheduled pass acquires each organization's reconcile lease outside
// the per-eval deadline, and a connected-but-silent Redis never rejects the
// SET NX: the wait is bounded under the 60s lease TTL so one stuck
// acquisition cannot hang the waitForCompletion cron past its own deadline.
// The cron's catch marks the organization dirty for the next pass.
const RECONCILE_CRON_DEADLINE_MS = 30_000
// The request-path evals (acquire, trackCommitted, release) and the
// cold-organization repair they trigger must outlive no longer than this: a
// connected-but-silent Redis never rejects its commands, and acquire sits on
// the create request path. Aligned with the catalog-epoch read deadline in
// image-resolver.service.ts.
const QUOTA_EVAL_TIMEOUT_MS = 1000
const excludedStates = new Set<BoxState>(BOX_CREATION_LIMIT_EXCLUDED_STATES)

type AdmissionResult = [status: -1 | 0 | 2, count: number] | [status: 1, count: number, reservation: string]
type QuotaKeys = { count: string; boxes: string; ready: string }

@Injectable()
export class BoxCreationQuotaService {
  private readonly logger = new Logger(BoxCreationQuotaService.name)
  private readonly dirtyOrganizations = new Set<string>()
  private readonly reconciliations = new Map<string, Promise<boolean>>()

  constructor(
    @InjectRedis() private readonly redis: Redis,
    private readonly dataSource: DataSource,
    private readonly configService: TypedConfigService,
    private readonly redisLockProvider: RedisLockProvider,
  ) {}

  get enabled(): boolean {
    return this.configService.get('boxCreationQuota.redisEnabled') === true
  }

  async reserveExisting(organizationId: string, boxId: string, limit: number): Promise<void> {
    await this.reserveWarm(organizationId, boxId, limit)
  }

  async reserveWarm(organizationId: string, boxId: string, limit: number): Promise<string> {
    let admission = await this.acquire(organizationId, boxId, limit)
    if (admission[0] === -1) {
      let repairedHere: boolean
      try {
        repairedHere = await this.initializeBounded(organizationId)
      } catch (error) {
        this.dirtyOrganizations.add(organizationId)
        if (error instanceof BoxCreationAdmissionUnavailableError) throw error
        this.logger.warn(`Box creation quota initialization failed for ${organizationId}: ${this.errorMessage(error)}`)
        throw new BoxCreationAdmissionUnavailableError('Box creation quota initialization failed', 5)
      }
      admission = repairedHere
        ? await this.acquire(organizationId, boxId, limit)
        : await this.acquireAfterDeclinedRepair(organizationId, boxId, limit)
    }
    if (admission[0] === -1) {
      this.dirtyOrganizations.add(organizationId)
      throw new BoxCreationAdmissionUnavailableError('Box creation quota is not initialized', 5)
    }
    if (admission[0] === 2) {
      throw new BoxConflictError()
    }
    if (admission[0] === 0) {
      throw new BoxCreationLimitExceededError(admission[1], limit)
    }
    return admission[2]
  }

  async pinWarm(organizationId: string, boxId: string, reservation: string): Promise<void> {
    const pinned = await this.evalBounded<number>(PIN_WARM, 1, this.keys(organizationId).boxes, boxId, reservation)
    if (pinned !== 1) throw new BoxConflictError()
  }

  async releaseWarm(organizationId: string, boxId: string, reservation: string): Promise<void> {
    await this.releaseObserved(organizationId, boxId, reservation)
    await this.releaseObserved(organizationId, boxId, 'pinned:' + reservation)
  }

  async releaseExisting(organizationId: string, boxId: string): Promise<void> {
    await this.releaseAfterFailure(organizationId, boxId)
  }

  async run(
    organizationId: string,
    boxId: string,
    limit: number,
    persist: (manager: EntityManager) => Promise<void>,
  ): Promise<void> {
    await this.reserveExisting(organizationId, boxId, limit)

    let persistCompleted = false
    try {
      await this.dataSource.transaction(async (manager) => {
        await persist(manager)
        persistCompleted = true
      })
    } catch (error) {
      if (persistCompleted) {
        this.dirtyOrganizations.add(organizationId)
      } else {
        await this.releaseAfterFailure(organizationId, boxId)
      }
      throw error
    }
  }

  async trackCommitted(organizationId: string, boxId: string): Promise<void> {
    if (!this.enabled || organizationId === BOX_WARM_POOL_UNASSIGNED_ORGANIZATION) return
    const keys = this.keys(organizationId)
    try {
      const tracked = (await this.evalBounded<number>(
        TRACK_ACTIVE,
        3,
        keys.count,
        keys.boxes,
        keys.ready,
        boxId,
      )) as number
      if (tracked === -1) this.dirtyOrganizations.add(organizationId)
    } catch (error) {
      this.dirtyOrganizations.add(organizationId)
      this.logger.warn(`Failed to track committed Box ${boxId} in Redis quota: ${this.errorMessage(error)}`)
    }
  }

  @OnEvent(BoxEvents.STATE_UPDATED)
  async handleBoxStateUpdated(event: BoxStateUpdatedEvent): Promise<void> {
    if (!this.enabled || event.box.organizationId === BOX_WARM_POOL_UNASSIGNED_ORGANIZATION) return
    const wasCounted = !excludedStates.has(event.oldState)
    const isCounted = !excludedStates.has(event.newState)
    if (wasCounted === isCounted) return
    // Only commercially admitted Boxes participate in the quota count: a
    // PENDING/REJECTED Box sliding between counted states on its way to a
    // verdict (or recovering ERROR -> STARTED before admission committed)
    // must not INCR a slot it never reserved.
    if (!isBoxCommerciallyAdmitted(event.box)) return
    // Known race with reconcileOrganization: a count whose Redis entry this
    // removal deletes can be resurrected by an in-flight reconcile that read
    // its PostgreSQL snapshot before the state change (stale ENSURE_ACTIVE).
    // The inflation self-corrects within one reconciliation interval (~1
    // minute) because the next pass reads the current row, so the accepted
    // remedy is this self-heal rather than tombstone fencing in the quota
    // Lua — a false 429 for at most one interval only affects organizations
    // already at their limit, and PostgreSQL stays authoritative.
    try {
      if (isCounted) {
        await this.trackCommitted(event.box.organizationId, event.box.id)
      } else {
        await this.release(event.box.organizationId, event.box.id, event.oldState)
      }
    } catch (error) {
      this.dirtyOrganizations.add(event.box.organizationId)
      this.logger.warn(`Failed to update Redis quota for Box ${event.box.id}: ${this.errorMessage(error)}`)
    }
  }

  // Local singleflight avoids duplicate work within a process; each organization
  // also has a renewable distributed lease so replicas do not repeat full scans.
  @Cron(CronExpression.EVERY_MINUTE, { name: 'box-creation-quota-reconciliation', waitForCompletion: true })
  async reconcileDirty(): Promise<void> {
    if (!this.enabled) return
    const organizations = new Set(this.dirtyOrganizations)
    for (const organizationId of organizations) this.dirtyOrganizations.delete(organizationId)
    try {
      for (const organizationId of await this.readyOrganizations()) organizations.add(organizationId)
    } catch (error) {
      this.logger.warn(`Failed to list initialized Redis quotas: ${this.errorMessage(error)}`)
    }
    for (const organizationId of organizations) {
      try {
        if (!(await this.boundedReconcileWait(organizationId))) this.dirtyOrganizations.add(organizationId)
      } catch (error) {
        this.dirtyOrganizations.add(organizationId)
        this.logger.warn(`Redis quota reconciliation failed for ${organizationId}: ${this.errorMessage(error)}`)
      }
    }
  }

  async reconcileOrganization(organizationId: string, signal?: AbortSignal, fencingToken?: string): Promise<void> {
    const keys = this.keys(organizationId)
    const begun = (await this.bounded(
      this.redis.eval(
        BEGIN_RECONCILIATION,
        4,
        keys.count,
        keys.boxes,
        keys.ready,
        this.leaseKey(organizationId),
        fencingToken ?? '',
      ),
    )) as number[]
    this.assertLeaseOwned(begun[0])
    // The reconciliation clock is Redis's, not this replica's: TRACK_ACTIVE
    // stamps committed Boxes from redis.call('TIME') and the observed-value
    // comparison below reads those stamps, so anchoring startedAt to the
    // local Date.now() of a replica whose clock skews against the tracking
    // writer's would release a Box that finalized after this pass began.
    const startedAt = Number(begun[1])
    signal?.throwIfAborted()
    const boxRepository = this.dataSource.getRepository(Box)
    // Keyset pagination keeps a huge organization from materializing its
    // whole active-box id list in one unbounded query.
    const activeIds = new Set<string>()
    let afterId: string | undefined
    for (;;) {
      signal?.throwIfAborted()
      const page = await boxRepository.find({
        where: {
          organizationId,
          state: Not(In(BOX_CREATION_LIMIT_EXCLUDED_STATES)),
          creationAdmission: BoxCreationAdmission.ADMITTED,
          ...(afterId ? { id: MoreThan(afterId) } : {}),
        },
        select: { id: true },
        order: { id: 'ASC' },
        take: RECONCILE_BATCH_SIZE,
      })
      for (const box of page) activeIds.add(box.id)
      if (page.length < RECONCILE_BATCH_SIZE) break
      afterId = page[page.length - 1].id
    }
    const ids = Array.from(activeIds)
    for (let offset = 0; offset < ids.length; offset += RECONCILE_BATCH_SIZE) {
      const batch = ids.slice(offset, offset + RECONCILE_BATCH_SIZE)
      signal?.throwIfAborted()
      const ensured = (await this.bounded(
        this.redis.eval(
          ENSURE_ACTIVE,
          3,
          keys.count,
          keys.boxes,
          this.leaseKey(organizationId),
          String(startedAt),
          fencingToken ?? '',
          ...batch,
        ),
      )) as number
      this.assertLeaseOwned(ensured)
    }

    const recorded = await this.bounded(this.redis.hgetall(keys.boxes) as Promise<Record<string, string>>)
    for (const [boxId, value] of Object.entries(recorded)) {
      signal?.throwIfAborted()
      if (activeIds.has(boxId)) continue
      if (value.startsWith('pinned:')) {
        // Read after observing the pin. An earlier snapshot can predate admission.
        const claim = await boxRepository.findOneBy({ id: boxId, organizationId })
        if (claim?.creationAdmission === BoxCreationAdmission.REJECTED) {
          await this.releaseObserved(organizationId, boxId, value, fencingToken)
        } else if (claim?.creationAdmission === BoxCreationAdmission.ADMITTED) {
          await this.trackCommitted(organizationId, boxId)
        }
        continue
      }
      const activeAt = Number(value.startsWith('active:') ? value.slice('active:'.length) : 0)
      // The PG snapshot predates this observation; never release a Box that
      // finalized after reconciliation started.
      if (Number.isFinite(activeAt) && activeAt >= startedAt) continue
      if (value.startsWith('reserved:')) {
        const reservedAt = Number(value.slice('reserved:'.length).split(':', 1)[0])
        // ACQUIRE stamps the reservation from the same redis.call('TIME') this
        // pass's BEGIN returned, so the grace comparison never consults the
        // local clock: a replica whose clock skews against Redis cannot age a
        // fresh reservation past the window by skew alone. Aging against
        // startedAt (this pass's begin) rather than a fresh read only widens
        // the grace a little — a reservation held in grace is re-examined on
        // the next pass.
        if (Number.isFinite(reservedAt) && startedAt - reservedAt < RESERVATION_GRACE_MS) {
          const excluded = await boxRepository.exists({
            where: [
              { id: boxId, organizationId, state: In(BOX_CREATION_LIMIT_EXCLUDED_STATES) },
              // A REJECTED admission never commits, so its reservation is
              // dead by definition even while the row still sits in a
              // non-excluded state; without this arm a failed release would
              // hold the slot for the full reservation grace.
              { id: boxId, organizationId, creationAdmission: BoxCreationAdmission.REJECTED },
            ],
          })
          if (!excluded) continue
        }
      }
      await this.releaseObserved(organizationId, boxId, value, fencingToken)
    }
    signal?.throwIfAborted()
    const ready = (await this.bounded(
      this.redis.eval(
        FINISH_RECONCILIATION,
        4,
        keys.count,
        keys.boxes,
        keys.ready,
        this.leaseKey(organizationId),
        fencingToken ?? '',
      ),
    )) as number
    this.assertLeaseOwned(ready)
    if (ready === -1) throw new Error('Redis quota keys disappeared during reconciliation')
  }

  private async acquire(organizationId: string, boxId: string, limit: number): Promise<AdmissionResult> {
    const keys = this.keys(organizationId)
    const token = randomUUID()
    try {
      return (await this.evalBounded<AdmissionResult>(
        ACQUIRE,
        3,
        keys.count,
        keys.boxes,
        keys.ready,
        String(limit),
        boxId,
        token,
      )) as AdmissionResult
    } catch (error) {
      // A deadline failure already answers the caller with the unavailable
      // error and must keep its "not responding" message. The eval itself may
      // have committed the reservation server-side, so a fire-and-forget
      // conditional release repairs the slot without blocking the error.
      if (error instanceof BoxCreationAdmissionUnavailableError) {
        this.releaseTimedOutReservation(organizationId, boxId, token)
        throw error
      }
      this.logger.warn(`Redis box quota is unavailable for ${organizationId}: ${this.errorMessage(error)}`)
      throw new BoxCreationAdmissionUnavailableError('Redis box quota is unavailable', 5)
    }
  }

  /** Release the reservation a timed-out ACQUIRE may have committed
   * server-side. Only an entry still ending in this attempt's own token is
   * cleared, so a newer attempt's reservation (or an entry another writer
   * converted) is never released. The eval is bounded like the acquire it
   * repairs: a still-silent Redis rejects after the deadline, marks the
   * organization dirty, and reconciliation stays the repair path. */
  private releaseTimedOutReservation(organizationId: string, boxId: string, token: string): void {
    const keys = this.keys(organizationId)
    void this.evalBounded<number>(RELEASE_OWNED_RESERVATION, 2, keys.count, keys.boxes, boxId, token).catch((error) => {
      this.dirtyOrganizations.add(organizationId)
      this.logger.warn(`Failed to release the timed-out reservation of Box ${boxId}: ${this.errorMessage(error)}`)
    })
  }

  // The event path passes the transition's oldState: a create-path oldState
  // ({UNKNOWN, CREATING, STARTING}) against an already-converted active: entry
  // means a rescue owns the slot, and RELEASE skips the delete. Failure-path
  // callers (persist rollback, compensation) have no oldState and release
  // unconditionally — their reservation was never tracked active.
  private async release(organizationId: string, boxId: string, oldState?: BoxState): Promise<void> {
    const keys = this.keys(organizationId)
    const released = await this.evalBounded<number>(RELEASE, 2, keys.count, keys.boxes, boxId, oldState ?? '')
    if (released === RELEASE_RESCUE_KEEP) {
      // The skip is the intended self-correcting behavior (the slot is live,
      // reconciliation is the repair path), so it is only made observable: at
      // debug level, a rescue-keep looks identical to a no-op release.
      this.logger.debug(
        `Skipped releasing the Redis quota slot of Box ${boxId} in ${organizationId}: a rescue owns its active entry`,
      )
    }
  }

  /** Bound a request-path eval with a deadline. A connected-but-silent Redis
   * never rejects its eval, so acquire would hang the create request (and
   * trackCommitted/release the caller's committed write) until Redis answers.
   * The deadline rejects the wait, not the script — the eval may still commit
   * server-side — so callers treat a timeout exactly like a failed eval: the
   * organization is marked dirty and reconciliation repairs the count. */
  private async evalBounded<T>(script: string, numKeys: number, ...args: string[]): Promise<T> {
    return (await this.bounded(this.redis.eval(script, numKeys, ...args) as Promise<T>)) as T
  }

  /** Race any raw Redis wait against the same deadline as evalBounded. The
   * reconciliation repair's BEGIN/hgetall/ENSURE_ACTIVE/FINISH commands and the
   * ready-key scan are not evals, and a silent Redis never rejects them: the
   * deadline turns that silent wait into the unavailable error, which the cron
   * caller logs and marks dirty (retried next pass, lease released on the way
   * out) and the create caller answers with the same retryable error as a
   * failed acquire. The deadline rejects the wait, not the command — a
   * rejection that lands after the deadline won must not surface as an
   * unhandled rejection. */
  private bounded<T>(operation: Promise<T>): Promise<T> {
    let timer: ReturnType<typeof setTimeout> | undefined
    const deadline = new Promise<never>((_, reject) => {
      timer = setTimeout(
        () => reject(new BoxCreationAdmissionUnavailableError('Box creation quota is not responding', 5)),
        QUOTA_EVAL_TIMEOUT_MS,
      )
    })
    operation.catch(() => undefined)
    return Promise.race([operation, deadline]).finally(() => clearTimeout(timer))
  }

  private async releaseObserved(
    organizationId: string,
    boxId: string,
    observedValue: string,
    fencingToken?: string,
  ): Promise<void> {
    const keys = this.keys(organizationId)
    const released = (await this.bounded(
      this.redis.eval(
        RELEASE_OBSERVED,
        3,
        keys.count,
        keys.boxes,
        this.leaseKey(organizationId),
        boxId,
        fencingToken ?? '',
        observedValue,
      ),
    )) as number
    this.assertLeaseOwned(released)
  }

  private async releaseAfterFailure(organizationId: string, boxId: string): Promise<void> {
    try {
      await this.release(organizationId, boxId)
    } catch (error) {
      this.dirtyOrganizations.add(organizationId)
      this.logger.warn(`Failed to release Redis quota for Box ${boxId}: ${this.errorMessage(error)}`)
    }
  }

  /** Bound the cron's wait on an organization's shared repair. reconcileShared
   * hands back another caller's in-flight promise verbatim, whose own signal
   * governs it — without this race, a repair hanging on a silent Redis would
   * hold every later cron pass past its own deadline. The deadline rejects
   * the wait, not the repair: an in-flight repair is never aborted (it
   * belongs to the caller that started it), and a repair the cron started
   * still carries the timed signal below, so expiry releases its lease. The
   * deadline also retires the stalled entry, so the next pass starts a fresh
   * repair instead of joining one that may never settle — a repair that keeps
   * running past expiry finishes detached, its own finally identity-guarding
   * any replacement, and the catch marks the organization dirty for this
   * pass. */
  private async boundedReconcileWait(organizationId: string): Promise<boolean> {
    const repair = this.reconcileShared(organizationId, AbortSignal.timeout(RECONCILE_CRON_DEADLINE_MS))
    let timer: ReturnType<typeof setTimeout> | undefined
    try {
      return (await Promise.race([
        repair,
        new Promise<never>((_, reject) => {
          timer = setTimeout(() => {
            // Retire the entry on expiry: a repair still pending after its own
            // signal fired is stalled on something that cannot be joined
            // usefully. Without this, single-replica deployments keep joining
            // the same dead promise and return false 429s even after Redis and
            // PostgreSQL recover. The identity check inside reconcileShared's
            // finally protects any replacement from the old repair's late
            // settle.
            this.reconciliations.delete(organizationId)
            reject(new BoxCreationAdmissionUnavailableError('Box creation quota is not responding', 5))
          }, RECONCILE_CRON_DEADLINE_MS)
        }),
      ])) as boolean
    } finally {
      clearTimeout(timer)
    }
  }

  private reconcileShared(organizationId: string, signal?: AbortSignal): Promise<boolean> {
    const current = this.reconciliations.get(organizationId)
    if (current) return current
    const running = this.reconcileWithLease(organizationId, signal).finally(() => {
      // Only a settled repair removes itself: a timed-out caller that cleared
      // the entry must not have its replacement deleted by the old repair's
      // late settle.
      if (this.reconciliations.get(organizationId) === running) this.reconciliations.delete(organizationId)
    })
    this.reconciliations.set(organizationId, running)
    return trackFlight(running)
  }

  /** The repair attempt declined because another replica holds the 60s lease,
   * and the ready marker lands only when that sibling's repair commits. Poll
   * the bounded acquire briefly so a create that would be admitted 250ms later
   * is not failed outright — bounded, so a stuck sibling still answers with
   * the retryable unavailable error instead of holding the request forever. */
  private async acquireAfterDeclinedRepair(
    organizationId: string,
    boxId: string,
    limit: number,
  ): Promise<AdmissionResult> {
    let admission: AdmissionResult = [-1, 0]
    for (let attempt = 0; attempt < REINITIALIZE_ATTEMPTS; attempt++) {
      if (attempt > 0) await new Promise((resolve) => setTimeout(resolve, REINITIALIZE_POLL_MS))
      admission = await this.acquire(organizationId, boxId, limit)
      if (admission[0] !== -1) return admission
    }
    return admission
  }

  /**
   * Bound the cold-organization repair wait. The repair's raw Redis commands
   * (BEGIN, hgetall, ENSURE_ACTIVE, FINISH) run outside the per-eval deadline,
   * and a silent Redis never rejects them — without this bound every create
   * for the organization joins the same stuck singleflight promise instead of
   * receiving the retryable unavailable error. On expiry the caller's answer
   * is the same one a failed acquire gives; the repair itself is aborted and
   * its lease releases with the abort (the run's own release is a guarded
   * no-op after it), and the shared entry is cleared so the next create starts
   * a fresh repair. The repair may still commit server-side — a mutation past
   * the release loses the new owner's fencing token — and the ready marker it
   * clears (BEGIN/ACQUIRE both DEL it when state is inconsistent) makes the
   * next ACQUIRE re-enter this path, so the state cannot stick half-written.
   */
  private async initializeBounded(organizationId: string): Promise<boolean> {
    const abort = new AbortController()
    const current = this.reconciliations.get(organizationId)
    const repair = this.reconcileShared(organizationId, abort.signal)
    const wait = current && startFlightWait('box.quota_repair_sf_wait', repair)
    let timer: ReturnType<typeof setTimeout> | undefined
    try {
      const repaired = await Promise.race([
        repair,
        new Promise<never>((_, reject) => {
          timer = setTimeout(() => {
            wait?.finish('timeout')
            reject(new BoxCreationAdmissionUnavailableError('Box creation quota is not responding', 5))
          }, QUOTA_EVAL_TIMEOUT_MS)
        }),
      ])
      wait?.finish('success')
      return repaired
    } catch (error) {
      wait?.finish('error')
      if (!(error instanceof BoxCreationAdmissionUnavailableError)) throw error
      abort.abort(error)
      if (this.reconciliations.get(organizationId) === repair) this.reconciliations.delete(organizationId)
      // The entry is gone, so no future caller will observe the repair's
      // rejection; keep a late failure from surfacing as an unhandled one.
      repair.catch((late) =>
        this.logger.warn(
          `Box creation quota repair for ${organizationId} finished after its deadline: ${this.errorMessage(late)}`,
        ),
      )
      throw error
    } finally {
      clearTimeout(timer)
    }
  }

  private async reconcileWithLease(organizationId: string, signal?: AbortSignal): Promise<boolean> {
    const lease = await this.redisLockProvider.acquireLease(this.leaseKey(organizationId), 60, signal)
    // Another replica owns the repair. Keep scheduled dirty work for the next
    // pass; initialization callers still recheck admission after this attempt.
    if (!lease) return false
    // The caller's deadline (the create path's 1s bound or the cron's 30s)
    // aborts the repair only at its next checkpoint, and those checkpoints sit
    // behind unbounded PostgreSQL reads — release the 60s lease right away so
    // a timed-out caller does not lock the organization's repair out for the
    // whole TTL. The run's own release is a guarded no-op after this one, and
    // a repair that keeps mutating past the release loses the next
    // BEGIN/ENSURE_ACTIVE/FINISH to the new owner's fencing token. The run
    // signal combines the caller's deadline with the lease's own loss signal,
    // so a renewal failure stops the repair even when a deadline is supplied.
    const onCallerAbort = () => {
      void lease.release().catch(() => undefined)
    }
    signal?.addEventListener('abort', onCallerAbort, { once: true })
    const runSignal = signal ? AbortSignal.any([signal, lease.signal]) : lease.signal
    try {
      await withRedisLockLease(lease, () => this.reconcileOrganization(organizationId, runSignal, lease.fencingToken))
    } finally {
      signal?.removeEventListener('abort', onCallerAbort)
    }
    return true
  }

  private async readyOrganizations(): Promise<string[]> {
    const organizations = new Set<string>()
    let cursor = '0'
    do {
      const [next, keys] = await this.bounded(
        this.redis.scan(cursor, 'MATCH', 'box:quota:{*}:ready', 'COUNT', 200) as Promise<[string, string[]]>,
      )
      cursor = next
      for (const key of keys) {
        const match = /^box:quota:\{(.+)\}:ready$/.exec(key)
        if (match) organizations.add(decodeURIComponent(match[1]))
      }
    } while (cursor !== '0')
    return Array.from(organizations)
  }

  private keys(organizationId: string): QuotaKeys {
    const prefix = `box:quota:{${encodeURIComponent(organizationId)}}`
    return { count: `${prefix}:count`, boxes: `${prefix}:boxes`, ready: `${prefix}:ready` }
  }

  private leaseKey(organizationId: string): string {
    return `box:quota:{${encodeURIComponent(organizationId)}}:reconcile`
  }

  private assertLeaseOwned(result: unknown): void {
    if (result === -2) throw new LockOwnershipLostError('Redis quota reconciliation lease was lost')
  }

  private errorMessage(error: unknown): string {
    return error instanceof Error ? error.message : String(error)
  }
}
