/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */
import { InjectRedis } from '@nestjs-modules/ioredis'
import { Injectable } from '@nestjs/common'
import Redis from 'ioredis'
import { DataSource } from 'typeorm'
import { CommerceInternalClient, type OrganizationPlanFacts } from '../../commerce/commerce-internal.client'
import { AnalyticsConsentService } from './analytics-consent.service'

export type AccountFacts = {
  email?: string
  name?: string
  email_verified: boolean
  signed_up_at: string
  sign_in_method?: string
  organization_count: number
  owns_organization: boolean
}

export type OrganizationFacts = { name: string; created_at: Date; is_default_for_creator: boolean; use_case?: string }
export type OrganizationRefresh = 'activity' | 'change'

type OrganizationRow = Omit<OrganizationFacts, 'use_case'> & { use_case: string | null }

type AccountRow = {
  email: string
  name: string
  emailVerified: boolean
  createdAt: Date
  organizations: number
  owner: boolean
}

const windowSeconds = 24 * 60 * 60
export const accountFactsKey = (userId: string) => `analytics:account-facts:${userId}`
export const organizationFactsKey = (organizationId: string) => `analytics:organization-facts:${organizationId}`
export const organizationPlanKey = (organizationId: string) => `analytics:organization-plan:${organizationId}`

/** Reads the account and organization properties approved for PostHog. */
@Injectable()
export class AccountFactsService {
  constructor(
    private readonly db: DataSource,
    @InjectRedis() private readonly redis: Redis,
    private readonly consent: AnalyticsConsentService,
    private readonly commerce: CommerceInternalClient,
  ) {}

  /** `deliver` reports whether PostHog accepted the event. A refusal lets a later event carry the facts. */
  async attach(userId: string, deliver: (facts?: AccountFacts) => Promise<boolean>): Promise<void> {
    const facts = await this.claim(userId)
    let accepted = false
    try {
      accepted = await deliver(facts)
    } finally {
      if (facts && !accepted) await this.release(userId)
    }
  }

  /** Hands the organization's current facts to `deliver`, which reports whether PostHog accepted them. */
  identifyOrganization(
    organizationId: string,
    deliver: (facts: OrganizationFacts) => Promise<boolean>,
    trigger: OrganizationRefresh = 'activity',
  ): Promise<void> {
    return this.refresh(trigger, organizationFactsKey(organizationId), async () => {
      const [row]: OrganizationRow[] = await this.consent.withSqlSlot(() =>
        this.db.query(
          `SELECT o.name, o."createdAt" AS created_at, coalesce(m."isDefaultForUser", false) AS is_default_for_creator,
             o.onboarding->>'useCase' AS use_case
           FROM organization o
           LEFT JOIN organization_user m ON m."organizationId" = o.id AND m."userId" = o."createdBy"
           WHERE o.id = $1`,
          [organizationId],
        ),
      )
      if (!row) return false
      // PostHog keeps a property that is left out. Sending null could erase an answer saved after this read.
      const { use_case, ...facts } = row
      return deliver({ ...facts, ...(use_case && { use_case }) })
    })
  }

  /** Like `identifyOrganization`, for the plan. Its own window keeps a billing failure from delaying the name. */
  async identifyPlan(
    organizationId: string,
    deliver: (facts: OrganizationPlanFacts) => Promise<boolean>,
    trigger: OrganizationRefresh = 'activity',
  ): Promise<void> {
    if (!this.commerce.isConfigured()) return
    await this.refresh(trigger, organizationPlanKey(organizationId), async () => {
      // The client has logged the failure. Reporting it undelivered lets a later event ask again.
      const facts = await this.commerce.organizationPlan(organizationId).catch(() => undefined)
      return facts ? deliver(facts) : false
    })
  }

  /** A committed edit bypasses the activity window without moving its next retry. */
  private async refresh(trigger: OrganizationRefresh, key: string, deliver: () => Promise<boolean>): Promise<void> {
    if (trigger === 'activity') return this.consent.deliverOnce(key, windowSeconds, deliver)
    await deliver()
  }

  /** The facts when this event is the first in the window. A failed read never blocks the event. */
  private async claim(userId: string): Promise<AccountFacts | undefined> {
    try {
      if ((await this.redis.set(accountFactsKey(userId), '1', 'EX', windowSeconds, 'NX')) !== 'OK') return
    } catch {
      return
    }
    try {
      const facts = await this.consent.withSqlSlot(() => this.read(userId))
      if (facts) return facts
    } catch {
      // Release below, so a later event tries again.
    }
    await this.release(userId)
  }

  private async release(userId: string): Promise<void> {
    await this.redis.del(accountFactsKey(userId)).catch(() => {})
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
