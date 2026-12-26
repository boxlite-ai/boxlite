/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */
import { randomUUID } from 'node:crypto'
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

type Claim = {
  token: string
  facts?: AccountFacts
}

const windowSeconds = 24 * 60 * 60
const claimSeconds = 60
const factsDeadlineMs = 1000
const redisDeadlineMs = 1000
const extendClaimScript = `
if redis.call('get', KEYS[1]) == ARGV[1] then
  return redis.call('expire', KEYS[1], ARGV[2])
end
return 0`
const releaseClaimScript = `
if redis.call('get', KEYS[1]) == ARGV[1] then
  return redis.call('del', KEYS[1])
end
return 0`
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
    const claim = await this.gather(userId)
    let accepted = false
    try {
      accepted = await deliver(claim?.facts)
    } finally {
      if (claim) {
        if (accepted && claim.facts) await this.promote(userId, claim.token)
        else await this.release(userId, claim.token)
      }
    }
  }

  /**
   * The facts when this event owns the minute-long claim and can read them
   * inside the gathering budget. A slow or failed read never blocks the event.
   * The claim stays at 60 seconds until PostHog accepts, so a refused delivery
   * or failed release retries on a later event within a minute.
   */
  private async gather(userId: string): Promise<Claim | undefined> {
    const deadlineAt = Date.now() + factsDeadlineMs
    const key = accountFactsKey(userId)
    const token = randomUUID()
    let claim: Promise<string | null>
    try {
      claim = this.redis.set(key, token, 'EX', claimSeconds, 'NX')
    } catch {
      return
    }
    try {
      const result = await beforeDeadline(claim, deadlineAt)
      if (result === deadlineElapsed) {
        // A claim landing after the deadline is released only while this token still owns the key.
        void claim.then(
          (value) => {
            if (value === 'OK') void this.release(userId, token)
          },
          () => {},
        )
        return
      }
      if (result !== 'OK') return
    } catch {
      return
    }
    try {
      const facts = await beforeDeadline(
        this.consent.withFreeSqlSlot(() => this.read(userId)),
        deadlineAt,
      )
      if (facts !== deadlineElapsed && facts) return { token, facts }
    } catch {
      // Release after delivery, so a later event tries again.
    }
    return { token }
  }

  private async promote(userId: string, token: string): Promise<void> {
    try {
      await beforeDeadline(
        this.redis.eval(extendClaimScript, 1, accountFactsKey(userId), token, windowSeconds),
        Date.now() + redisDeadlineMs,
      )
    } catch {
      // The 60-second claim still expires on its own, so a later event may try the facts again.
    }
  }

  private async release(userId: string, token: string): Promise<void> {
    try {
      await beforeDeadline(
        this.redis.eval(releaseClaimScript, 1, accountFactsKey(userId), token),
        Date.now() + redisDeadlineMs,
      )
    } catch {
      // The stored marker expires on its own, so a later event tries the facts.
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
