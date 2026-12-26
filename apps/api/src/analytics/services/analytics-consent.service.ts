/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */
import { InjectRedis } from '@nestjs-modules/ioredis'
import { ForbiddenException, Injectable } from '@nestjs/common'
import { metrics } from '@opentelemetry/api'
import Redis from 'ioredis'
import { DataSource } from 'typeorm'
import { TypedConfigService } from '../../config/typed-config.service'
import { analyticsNoticeVersion, type AnalyticsSetting } from '../../../../shared/console-analytics'
import { beforeDeadline, deadlineElapsed } from './analytics-deadline'

export interface AnalyticsSubjects {
  users: string[]
  organizations: string[]
}

type Decision = {
  allowed: boolean | null
  notice_version: number | null
  decided_at: Date | null
  recording: boolean | null
  reports: boolean | null
  signup: boolean | null
}
type ScopedDecision = Decision & {
  since: Date | null
  usage: boolean
  recordable: boolean
  reportable: boolean
  attributable: boolean
}
type Subject = 'creator' | 'grant'
type DatabaseRead = { value: string; expiresAt: number }
export type AnalyticsPurpose = 'signup' | 'product'
const ttlMs = 30_000
const redisDeadlineMs = 1000
const sqlDeadlineMs = 1000
// Only ordinary usage delivery may rely on cached decisions.
export const analyticsConsentCacheKey = (kind: Subject, id: string) =>
  `analytics:consent:v${analyticsNoticeVersion}:s3:${kind}:${id}`

function preference(row?: Decision) {
  const current = row?.allowed === false || (row?.allowed === true && row.notice_version === analyticsNoticeVersion)
  return {
    allowed: current ? row.allowed : null,
    recording: row?.recording ?? true,
    reports: row?.reports ?? true,
    signup: row?.signup ?? true,
    version: analyticsNoticeVersion,
    decidedAt: current ? row.decided_at!.toISOString() : null,
  }
}

function sharedRead<T>(reads: Map<string, Promise<T>>, key: string, read: () => Promise<T>): Promise<T> {
  let pending = reads.get(key)
  if (!pending) {
    pending = read().finally(() => reads.delete(key))
    reads.set(key, pending)
  }
  return pending
}

@Injectable()
export class AnalyticsConsentService {
  private readonly cacheReads = new Map<string, Promise<string | null>>()
  private readonly cacheFills = new Map<string, Promise<void>>()
  private readonly databaseReads = new Map<string, Promise<DatabaseRead | null>>()
  private readonly sqlWaiters: (() => void)[] = []
  private readonly maxColdEvents: number
  private readonly maxSqlReads: number
  private activeSqlReads = 0
  private coldEvents = 0
  private readonly overflow = metrics.getMeter('').createCounter('posthog_consent_backlog_dropped_total', {
    description: 'Analytics events dropped when the per-instance SQL consent backlog is full',
  })

  constructor(
    private readonly db: DataSource,
    @InjectRedis() private readonly redis: Redis,
    config: TypedConfigService,
  ) {
    this.maxColdEvents = config.getOrThrow('posthog.consentBacklogLimit')
    const poolMax = db.options.extra?.max ?? db.options.poolSize ?? 10
    this.maxSqlReads = Math.max(0, Math.min(2, poolMax - 1))
  }

  async preference(userId: string) {
    const [row]: Decision[] = await this.db.query(
      'SELECT allowed, recording, reports, signup, notice_version, decided_at FROM product_analytics_consent WHERE user_id = $1',
      [userId],
    )
    return preference(row)
  }

  /** Older Consoles combine recording and reports. Null means usage alone. */
  decide(userId: string, allowed: boolean | null) {
    return this.save(userId, allowed === false ? 'usage' : 'legacy', allowed === true, 'combined')
  }

  setPreference(userId: string, setting: AnalyticsSetting, enabled: boolean) {
    return this.save(userId, setting, enabled, 'independent')
  }

  private async save(
    userId: string,
    setting: AnalyticsSetting | 'legacy',
    enabled: boolean,
    source: 'combined' | 'independent',
  ) {
    const recording = setting === 'recording' || setting === 'legacy' ? enabled : null
    const reports = setting === 'reports' || setting === 'legacy' ? enabled : null
    const signup = setting === 'signup' || (setting === 'legacy' && !enabled) ? enabled : null
    const allowed = setting === 'usage' && !enabled ? false : reports || null
    // Evaluate against the locked row. Unrelated switches and repeated grants preserve the report time.
    const keepDecision = `($7 IN ('recording', 'signup') OR ($7 = 'reports' AND c.allowed IS FALSE)
      OR ($7 = 'usage' AND (c.allowed IS FALSE) = (excluded.allowed IS FALSE))
      OR (c.allowed, c.notice_version) IS NOT DISTINCT FROM (excluded.allowed, excluded.notice_version))`
    // A combined choice can only narrow permissions on upgraded rows or after an independent save.
    const [row]: Decision[] = await this.db.query(
      `INSERT INTO product_analytics_consent AS c
         (user_id, allowed, notice_version, recording, reports, signup, restrict_legacy_grants)
       VALUES ($1, $2, $3, coalesce($4, true), coalesce($5, true), coalesce($6, true), $9)
       ON CONFLICT (user_id) DO UPDATE SET
         restrict_legacy_grants = c.restrict_legacy_grants OR excluded.restrict_legacy_grants,
         recording = coalesce($4, c.recording), reports = coalesce($5, c.reports), signup = coalesce($6, c.signup),
         allowed = CASE WHEN ${keepDecision} THEN c.allowed ELSE excluded.allowed END,
         notice_version = CASE WHEN ${keepDecision} THEN c.notice_version ELSE excluded.notice_version END,
         decided_at = CASE WHEN ${keepDecision} THEN c.decided_at ELSE clock_timestamp() END
       WHERE CASE $7
         WHEN 'usage' THEN true
         WHEN 'legacy' THEN NOT c.restrict_legacy_grants OR (NOT $8 AND c.allowed IS NOT FALSE)
         ELSE c.allowed IS NOT FALSE OR NOT $8
       END
       RETURNING allowed, recording, reports, signup, notice_version, decided_at`,
      [
        userId,
        allowed,
        allowed === null ? 0 : analyticsNoticeVersion,
        recording,
        reports,
        signup,
        setting,
        enabled,
        source === 'independent',
      ],
    )
    // A saved preference stands even when best-effort cache invalidation fails.
    if (this.redis.status === 'ready') {
      void this.redis.del(analyticsConsentCacheKey('grant', userId)).catch(() => {})
    }
    return row ? preference(row) : this.preference(userId)
  }

  async claimSignupOrganization(userId: string, enteredAt: Date): Promise<string | undefined> {
    const [row]: { id: string }[] = await this.db.query(
      `WITH eligible AS (
         SELECT o.id
         FROM "user" u
         JOIN organization_user m ON m."userId" = u.id AND m."isDefaultForUser"
         JOIN organization o ON o.id = m."organizationId" AND o."createdBy" = u.id
         WHERE u.id = $1 AND u."createdAt" BETWEEN $2 AND CURRENT_TIMESTAMP
           AND $2::timestamptz > CURRENT_TIMESTAMP - INTERVAL '24 hours'
       )
       INSERT INTO product_analytics_consent AS c (user_id, notice_version, signup_claimed, restrict_legacy_grants)
       SELECT $1, 0, true, false FROM eligible
       ON CONFLICT (user_id) DO UPDATE SET signup_claimed = true
       WHERE c.allowed IS NOT FALSE AND c.signup AND NOT c.signup_claimed
       RETURNING (SELECT id FROM eligible) AS id`,
      [userId, enteredAt],
    )
    return row?.id
  }

  /**
   * Returns the account email the one time it may go to HubSpot, or undefined. One statement checks
   * the member's and creator's signup choices and records the claim, so neither a second request nor
   * a refusal saved before it can lead to a send.
   */
  async claimHubSpotSignup(userId: string, organizationId: string): Promise<string | undefined> {
    const [row]: { email: string }[] = await this.db.query(
      `WITH eligible AS (
         SELECT u.email
         FROM "user" u
         JOIN organization_user m ON m."userId" = u.id AND m."organizationId" = $2
         JOIN organization o ON o.id = m."organizationId"
         JOIN "user" owner ON owner.id = o."createdBy"
         LEFT JOIN product_analytics_consent creator ON creator.user_id = o."createdBy"
         WHERE u.id = $1 AND u."emailVerified" AND u.email <> ''
           AND u."createdAt" BETWEEN CURRENT_TIMESTAMP - INTERVAL '24 hours' AND CURRENT_TIMESTAMP
           AND creator.allowed IS NOT FALSE AND creator.signup IS NOT FALSE
       )
       INSERT INTO product_analytics_consent AS c (user_id, notice_version, hubspot_claimed, restrict_legacy_grants)
       SELECT $1, 0, true, false FROM eligible
       ON CONFLICT (user_id) DO UPDATE SET hubspot_claimed = true
       WHERE c.allowed IS NOT FALSE AND c.signup AND NOT c.hubspot_claimed
       RETURNING (SELECT email FROM eligible) AS email`,
      [userId, organizationId],
    )
    return row?.email
  }

  async requireMember(userId: string, organizationId: string) {
    const rows = await this.db.query('SELECT 1 FROM organization_user WHERE "userId" = $1 AND "organizationId" = $2', [
      userId,
      organizationId,
    ])
    if (!rows.length) throw new ForbiddenException('Organization membership required')
  }

  async consolePreference(userId: string, organizationId: string) {
    const [row]: ScopedDecision[] = await this.db.query(
      `SELECT person.allowed, person.notice_version, person.decided_at, person.recording, person.reports, person.signup,
         CASE WHEN person.allowed AND creator.allowed AND person.notice_version = $3 AND creator.notice_version = $3
              THEN greatest(person.decided_at, creator.decided_at) END AS since,
         owner.id IS NOT NULL AND person.allowed IS NOT FALSE AND creator.allowed IS NOT FALSE AS usage,
         person.recording IS NOT FALSE AND creator.recording IS NOT FALSE AS recordable,
         person.reports IS NOT FALSE AND creator.reports IS NOT FALSE AS reportable,
         person.signup IS NOT FALSE AND creator.signup IS NOT FALSE AS attributable
       FROM organization_user member JOIN organization o ON o.id = member."organizationId"
       JOIN "user" actor ON actor.id = member."userId"
       LEFT JOIN "user" owner ON owner.id = o."createdBy"
       LEFT JOIN product_analytics_consent person ON person.user_id = member."userId"
       LEFT JOIN product_analytics_consent creator ON creator.user_id = o."createdBy"
       WHERE member."userId" = $1 AND member."organizationId" = $2`,
      [userId, organizationId, analyticsNoticeVersion],
    )
    if (!row) throw new ForbiddenException('Organization membership required')
    const recordingEnabled = row.usage && row.recordable
    const reportsEnabled = row.usage && row.reportable
    return {
      ...preference(row),
      usage: row.usage,
      recordingEnabled,
      reportsEnabled,
      signupEnabled: row.usage && row.attributable,
      enabledFrom: recordingEnabled && reportsEnabled && row.since ? row.since.toISOString() : null,
    }
  }

  /** The cached or stored value, or `null` when it cannot be read now. */
  private async subject(
    kind: Subject,
    id: string,
    admitCold: () => boolean,
    purpose: AnalyticsPurpose,
  ): Promise<string | null> {
    // Signup must not reuse a read that started before a withdrawal, even if Redis invalidation failed.
    if (purpose === 'signup') {
      if (!this.maxSqlReads || !admitCold()) return null
      const deadlineAt = Date.now() + sqlDeadlineMs
      const read = await this.boundedSqlRead(this.readDatabase(kind, id, deadlineAt), deadlineAt)
      return read?.value ?? null
    }
    const key = analyticsConsentCacheKey(kind, id)
    const cached = await beforeDeadline(
      sharedRead(this.cacheReads, key, () => this.redis.get(key)),
      Date.now() + redisDeadlineMs,
    )
    if (cached === deadlineElapsed) {
      // Redis is silent: read the stored decision within one deadline and skip the cache fill.
      if (!this.maxSqlReads || !admitCold()) return null
      const deadlineAt = Date.now() + sqlDeadlineMs
      return this.sharedSqlRead(kind, id, undefined, deadlineAt)
    }
    if (cached !== null) return cached
    if (!this.maxSqlReads || !admitCold()) return null
    const deadlineAt = Date.now() + sqlDeadlineMs
    return this.sharedSqlRead(kind, id, key, deadlineAt)
  }

  private async boundedSqlRead<T>(read: Promise<T>, deadlineAt: number): Promise<T | null> {
    const value = await beforeDeadline(read, deadlineAt)
    return value === deadlineElapsed ? null : value
  }

  /** Shares one bounded SQL read per key; joiners still wait only until their own deadline. */
  private async sharedSqlRead(
    kind: Subject,
    id: string,
    key: string | undefined,
    deadlineAt: number,
  ): Promise<string | null> {
    const read = await this.boundedSqlRead(
      sharedRead(this.databaseReads, analyticsConsentCacheKey(kind, id), () => this.readDatabase(kind, id, deadlineAt)),
      deadlineAt,
    )
    if (!read || Date.now() >= read.expiresAt) return null
    if (key) await this.fillCache(key, read.value, read.expiresAt)
    return Date.now() >= read.expiresAt ? null : read.value
  }

  /** Cache filling is best effort: a slow or failed write must not discard the SQL decision. */
  private fillCache(key: string, value: string, expiresAt: number): Promise<void> {
    return sharedRead(this.cacheFills, key, () =>
      beforeDeadline(
        this.redis.set(key, value, 'PXAT', expiresAt, 'NX'),
        Math.min(expiresAt, Date.now() + redisDeadlineMs),
      ).then(
        () => undefined,
        () => undefined,
      ),
    )
  }

  /** Runs `read` in one of the few SQL slots analytics may hold, so requests keep the rest of the pool. */
  async withSqlSlot<T>(read: () => Promise<T>): Promise<T> {
    if (!this.maxSqlReads) throw new Error('The database pool leaves no connection for analytics')
    if (!(await this.acquireSqlSlot(Date.now() + sqlDeadlineMs))) {
      throw new Error('Timed out waiting for an analytics SQL slot')
    }
    try {
      return await read()
    } finally {
      this.handoffSqlSlot()
    }
  }

  /**
   * Takes a SQL slot, waiting for one unless a deadline expires first. An
   * expired waiter is removed from the queue so it cannot occupy a slot later.
   */
  private acquireSqlSlot(deadlineAt: number): Promise<boolean> {
    if (this.activeSqlReads < this.maxSqlReads) {
      this.activeSqlReads++
      return Promise.resolve(true)
    }
    if (deadlineAt <= Date.now()) return Promise.resolve(false)
    return new Promise<boolean>((resolve) => {
      let timer: ReturnType<typeof setTimeout> | undefined
      const grant = () => {
        if (timer) clearTimeout(timer)
        resolve(true)
      }
      timer = setTimeout(
        () => {
          const index = this.sqlWaiters.indexOf(grant)
          if (index >= 0) this.sqlWaiters.splice(index, 1)
          resolve(false)
        },
        Math.max(0, deadlineAt - Date.now()),
      )
      this.sqlWaiters.push(grant)
    })
  }

  /** Runs `read` only when a slot is free now; returns `undefined` instead of queueing. */
  async withFreeSqlSlot<T>(read: () => Promise<T>): Promise<T | undefined> {
    if (!this.maxSqlReads || this.activeSqlReads >= this.maxSqlReads) return undefined
    this.activeSqlReads++
    try {
      return await read()
    } finally {
      this.handoffSqlSlot()
    }
  }

  private handoffSqlSlot(): void {
    const next = this.sqlWaiters.shift()
    if (next) next()
    else this.activeSqlReads--
  }

  private async readDatabase(kind: Subject, id: string, deadlineAt: number): Promise<DatabaseRead | null> {
    const sql =
      kind === 'creator'
        ? 'SELECT "createdBy" AS value FROM organization WHERE id = $1'
        : `SELECT CASE WHEN NOT allowed THEN 'off' WHEN NOT signup THEN 'usage' ELSE 'default' END AS value
           FROM "user" u LEFT JOIN product_analytics_consent c ON c.user_id = u.id WHERE u.id = $1`
    if (!(await this.acquireSqlSlot(deadlineAt))) return null
    let queryOwnsSlot = false
    let slotReleased = false
    const releaseSlot = () => {
      if (slotReleased) return
      slotReleased = true
      this.handoffSqlSlot()
    }
    try {
      if (Date.now() >= deadlineAt) return null
      const expiresAt = Date.now() + ttlMs
      const pending = this.db.query(sql, [id]) as Promise<{ value: string | null }[]>
      const read = await beforeDeadline(pending, deadlineAt)
      if (read === deadlineElapsed) {
        // Keep the slot charged to the stalled query until it settles, but stop waiting now.
        queryOwnsSlot = true
        void pending.then(releaseSlot, releaseSlot)
        return null
      }
      const [row] = read
      const value = row?.value ?? ''
      // The query is settled, so another consent read may use the slot during optional Redis work.
      releaseSlot()
      // Cache misses and denials, too. Slow reads must not extend a stale decision's lifetime.
      if (Date.now() >= expiresAt) return null
      return { value, expiresAt }
    } finally {
      if (!queryOwnsSlot) releaseSlot()
    }
  }

  /** Calls `send` once the subjects' choices allow the event for `purpose`. */
  async dispatch(
    subjects: AnalyticsSubjects,
    occurredAt: Date,
    send: () => Promise<void>,
    onSkip?: (reason: string) => void,
    purpose: AnalyticsPurpose = 'product',
  ): Promise<boolean> {
    const skip = (reason: string): false => {
      onSkip?.(reason)
      return false
    }
    const at = occurredAt.getTime()
    if (!Number.isFinite(at) || at > Date.now()) return skip('invalid_event_time')
    if (this.redis.status !== 'ready') return skip('redis_unavailable')
    let cold = false
    const admitCold = () => {
      if (cold) return true
      if (this.coldEvents >= this.maxColdEvents) {
        this.overflow.add(1)
        return false
      }
      this.coldEvents++
      cold = true
      return true
    }
    try {
      const users = new Set(subjects.users)
      for (const org of new Set(subjects.organizations)) {
        const creator = await this.subject('creator', org, admitCold, purpose)
        if (!creator) return skip('organization_creator_unavailable')
        users.add(creator)
      }
      if (!users.size) return skip('no_subjects')
      for (const user of users) {
        const grant = await this.subject('grant', user, admitCold, purpose)
        if (!grant) return skip('consent_unavailable')
        if (grant === 'off' || (purpose === 'signup' && grant === 'usage')) return skip('consent_declined')
      }
    } finally {
      if (cold) this.coldEvents--
    }
    await send()
    return true
  }
}
