/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */
import { InjectRedis } from '@nestjs-modules/ioredis'
import { Injectable } from '@nestjs/common'
import Redis from 'ioredis'
import { DataSource } from 'typeorm'
import { AnalyticsConsentService } from './analytics-consent.service'
import { beforeDeadline, deadlineElapsed } from './analytics-deadline'

export type AccountFacts = {
  email?: string
  name?: string
  email_verified: boolean
  signed_up_at: string
  sign_in_method?: string
  organization_count: number
  owns_organization: boolean
}

type AccountRow = {
  email: string
  name: string
  emailVerified: boolean
  createdAt: Date
  organizations: number
  owner: boolean
}

const windowSeconds = 24 * 60 * 60
const claimSeconds = 60
const factsDeadlineMs = 1000
const redisDeadlineMs = 1000
export const accountFactsKey = (userId: string) => `analytics:account-facts:${userId}`

/** Keeps PostHog people named without a browser: one delivered event per user and day carries their facts. */
@Injectable()
export class AccountFactsService {
  constructor(
    private readonly db: DataSource,
    @InjectRedis() private readonly redis: Redis,
    private readonly consent: AnalyticsConsentService,
  ) {}

  /** `deliver` reports whether PostHog accepted the event. A refusal lets a later event carry the facts. */
  async attach(userId: string, deliver: (facts?: AccountFacts) => Promise<boolean>): Promise<void> {
    const { claimed, facts } = await this.gather(userId)
    let accepted = false
    try {
      accepted = await deliver(facts)
    } finally {
      if (claimed) {
        if (accepted && facts) await this.extend(userId)
        else await this.release(userId)
      }
    }
  }

  /**
   * The facts when this event is the first in the minute-long claim window and
   * can read them inside the gathering budget. A slow or failed read never
   * blocks the event; the claim is released after delivery unless PostHog
   * accepts the facts, which extends it to the daily window.
   */
  private async gather(userId: string): Promise<{ claimed: boolean; facts?: AccountFacts }> {
    const deadlineAt = Date.now() + factsDeadlineMs
    const key = accountFactsKey(userId)
    let claim: Promise<string | null>
    try {
      claim = this.redis.set(key, '1', 'EX', claimSeconds, 'NX')
    } catch {
      return { claimed: false }
    }
    try {
      const result = await beforeDeadline(claim, deadlineAt)
      if (result === deadlineElapsed) {
        // A claim landing after the deadline must not keep the key for its full minute.
        void claim.then(
          (value) => {
            if (value === 'OK') void this.release(userId)
          },
          () => {},
        )
        return { claimed: false }
      }
      if (result !== 'OK') return { claimed: false }
    } catch {
      return { claimed: false }
    }
    try {
      const facts = await beforeDeadline(
        this.consent.withFreeSqlSlot(() => this.read(userId)),
        deadlineAt,
      )
      if (facts !== deadlineElapsed && facts) return { claimed: true, facts }
    } catch {
      // Release after delivery, so a later event tries again.
    }
    return { claimed: true }
  }

  private async extend(userId: string): Promise<void> {
    try {
      await beforeDeadline(this.redis.expire(accountFactsKey(userId), windowSeconds), Date.now() + redisDeadlineMs)
    } catch {
      // The 60-second claim expires on its own, so a later event retries the facts.
    }
  }

  private async release(userId: string): Promise<void> {
    try {
      await beforeDeadline(this.redis.del(accountFactsKey(userId)), Date.now() + redisDeadlineMs)
    } catch {
      // The 60-second claim expires on its own, so a later event retries the facts.
    }
  }

  private async read(userId: string): Promise<AccountFacts | undefined> {
    const [row]: AccountRow[] = await this.db.query(
      `SELECT u.email, u.name, u."emailVerified", u."createdAt", count(m."organizationId")::int AS organizations,
         coalesce(bool_or(m.role = 'owner'), false) AS owner
       FROM "user" u LEFT JOIN organization_user m ON m."userId" = u.id
       WHERE u.id = $1 GROUP BY u.id`,
      [userId],
    )
    if (!row) return
    // OIDC subjects such as `github|123` start with the sign-in connection.
    const [method, subject] = userId.split('|')
    return {
      ...(row.email && { email: row.email }),
      ...(row.name && { name: row.name }),
      email_verified: row.emailVerified,
      signed_up_at: row.createdAt.toISOString(),
      ...(subject && { sign_in_method: method }),
      organization_count: row.organizations,
      owns_organization: row.owner,
    }
  }
}
