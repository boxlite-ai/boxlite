/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Injectable, Logger } from '@nestjs/common'
import axios from 'axios'
import { validate as isUuid } from 'uuid'
import { TypedConfigService } from '../config/typed-config.service'
import { CommerceUnavailableError } from './commerce.errors'

// Account creation waits on this call.
const COMMERCE_INTERNAL_TIMEOUT_MS = 5_000

// Nobody waits on this call. A missing answer is asked for again on the next event.
const ORGANIZATION_PLAN_TIMEOUT_MS = 2_000

// Commerce's own format (boxlite-commerce src/referral-codes/policy/referral-code.ts).
// Checking it here keeps a code Commerce would reject from costing a request.
const REFERRAL_CODE_PATTERN = /^[ABCDEFGHJKLMNPQRSTUVWXYZ23456789]{10}$/

export type OrganizationPlanFacts = {
  plan: string
  plan_status: 'none' | 'trialing' | 'active' | 'past_due' | 'canceled'
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
}

/**
 * Server-to-server calls to Commerce, authenticated with the shared service
 * token. Plans come from the billing API base, everything else from the internal
 * base. Both can include a path prefix.
 */
@Injectable()
export class CommerceInternalClient {
  private readonly logger = new Logger(CommerceInternalClient.name)

  constructor(private readonly configService: TypedConfigService) {}

  isConfigured(): boolean {
    return Boolean(this.configService.get('billingApiUrl') && this.configService.get('usageExport.token'))
  }

  /**
   * Resolves a referral code to the organization that issued it.
   *
   * @returns the inviting organization's id, or null when the value cannot be a
   * referral code or Commerce does not know it.
   * @throws CommerceUnavailableError when Commerce cannot answer.
   */
  async resolveReferralCode(rawCode: string): Promise<string | null> {
    const { baseUrl, token } = this.connection()
    const code = rawCode.trim().toUpperCase()
    if (!REFERRAL_CODE_PATTERN.test(code)) {
      return null
    }

    let response: { status: number; data: unknown }
    try {
      response = await axios.get<unknown>(`${baseUrl}/internal/organization`, {
        params: { 'referral-code': code },
        timeout: COMMERCE_INTERNAL_TIMEOUT_MS,
        headers: { authorization: `Bearer ${token}` },
        validateStatus: (status) => status === 200 || status === 404,
      })
    } catch (error) {
      throw this.unavailable('referral code lookup', error)
    }

    if (response.status === 404) {
      return null
    }
    const organizationId = isRecord(response.data) ? response.data.organizationId : undefined
    if (typeof organizationId !== 'string' || !isUuid(organizationId)) {
      this.logger.error('Commerce referral code lookup returned no organization uuid')
      throw new CommerceUnavailableError('Commerce returned a malformed referral code lookup')
    }
    return organizationId
  }

  /**
   * Reads an organization's plan for analytics. An unconverted trial is `trialing`, never `active`.
   *
   * @throws CommerceUnavailableError when Commerce gives no usable answer.
   */
  async organizationPlan(organizationId: string): Promise<OrganizationPlanFacts> {
    const { token } = this.connection()
    const baseUrl = this.configService.get('billingApiUrl')?.replace(/\/+$/, '')
    let data: unknown
    try {
      const response = await axios.get<unknown>(`${baseUrl}/organization/${encodeURIComponent(organizationId)}/plan`, {
        timeout: ORGANIZATION_PLAN_TIMEOUT_MS,
        signal: AbortSignal.timeout(ORGANIZATION_PLAN_TIMEOUT_MS),
        maxRedirects: 0,
        headers: { authorization: `Bearer ${token}` },
      })
      data = response.data
    } catch (error) {
      throw this.unavailable('plan lookup', error)
    }
    const facts = parsePlan(data)
    if (!facts) {
      this.logger.error('Commerce plan lookup returned a malformed plan')
      throw new CommerceUnavailableError('Commerce returned a malformed plan')
    }
    return facts
  }

  private connection(): { baseUrl: string; token: string } {
    const baseUrl = this.configService.get('usageExport.url')
    const token = this.configService.get('usageExport.token')
    if (!this.isConfigured() || !baseUrl || !token) {
      throw new CommerceUnavailableError('Commerce is not configured')
    }
    return { baseUrl, token }
  }

  // An axios error carries the request config, bearer token included, so only
  // the status or transport code may reach the log and the error.
  private unavailable(operation: string, error: unknown): CommerceUnavailableError {
    const message = `Commerce ${operation} is unavailable (${failureReason(error)})`
    this.logger.warn(message)
    return new CommerceUnavailableError(message)
  }
}

function parsePlan(data: unknown): OrganizationPlanFacts | undefined {
  if (!isRecord(data)) return
  // Commerce answers with an empty object for an organization without a plan.
  if (Object.keys(data).length === 0) return { plan: 'none', plan_status: 'none' }
  const { plan } = data
  if (!isRecord(plan) || typeof plan.planName !== 'string' || !plan.planName) return
  const { planName, status, trial } = plan
  if (status === 'canceled' || status === 'past_due') return { plan: planName, plan_status: status }
  if (status !== 'active') return
  if (trial === undefined || trial === null) return { plan: planName, plan_status: 'active' }
  if (!isRecord(trial) || typeof trial.conversionState !== 'string') return
  return { plan: planName, plan_status: trial.conversionState === 'succeeded' ? 'active' : 'trialing' }
}

function failureReason(error: unknown): string {
  if (!isRecord(error)) {
    return 'request failed'
  }
  const response = error.response
  if (isRecord(response) && typeof response.status === 'number') {
    return `HTTP ${response.status}`
  }
  return typeof error.code === 'string' ? error.code : 'transport failure'
}
