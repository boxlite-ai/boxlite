/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { BoxliteError } from '@/api/errors'
import axios, { AxiosInstance } from 'axios'
import { z } from 'zod'
import {
  AutomaticTopUp,
  Invoice,
  InvoiceTypeFilter,
  LegacyInvoice,
  OrganizationEmail,
  OrganizationPlan,
  OrganizationTag,
  OrganizationWallet,
  PaginatedInvoices,
  PaginatedPaymentMethods,
  PaginatedWalletTransactions,
  PaymentMethod,
  PaymentUrl,
  Plan,
  PlanTrialEligibility,
  SeriesGranularity,
  UsageFundingBucket,
  UsagePrices,
  WalletTopUpRequest,
} from './types'

/**
 * Fill the three fields a Commerce predating the billing history does not send.
 * Either side may deploy first, and without this the page throws on
 * `undefined.toLowerCase()` and prints NaN in the money column.
 *
 * The defaults are what the older endpoint's payload means: it served
 * settlements only, an issued settlement had already been charged, and the
 * part that reached the card is the total the quota did not absorb.
 */
function settlementDefaults(invoice: LegacyInvoice): Invoice {
  return {
    ...invoice,
    type: invoice.type ?? 'advance_charges',
    paymentStatus: invoice.paymentStatus ?? 'succeeded',
    totalPaidCents: invoice.totalPaidCents ?? Math.max(0, invoice.totalAmountCents - invoice.quotaCoveredCents),
  }
}

// URL parsing alone repairs missing slashes, so require an explicit HTTPS authority.
const checkoutUrl = z
  .string()
  .regex(/^https:\/\/[^/?#\\\s][^\\\s]*$/i)
  .pipe(z.url())

function readCheckoutUrl(value: unknown, message = 'Invalid payment redirect.'): string {
  const result = checkoutUrl.safeParse(value)
  if (!result.success) throw new BoxliteError(message)
  return result.data
}

// Mark a zero-length body before Axios decodes a JSON string such as "".
// Only an absent body confirms a plan change without a checkout link.
const planResponse = {
  transformResponse: [
    (body: unknown) => (body === '' ? undefined : body),
    ...[axios.defaults.transformResponse ?? []].flat(),
  ],
}

function planChangeUrl(data: unknown): string | undefined {
  if (data === undefined) return undefined
  return readCheckoutUrl(
    data !== null && typeof data === 'object' && 'url' in data ? data.url : undefined,
    'Invalid plan change response',
  )
}

export class BillingApiClient {
  private axiosInstance: AxiosInstance

  constructor(apiUrl: string, accessToken: string) {
    this.axiosInstance = axios.create({ baseURL: apiUrl })
    this.setAccessToken(accessToken)

    this.axiosInstance.interceptors.response.use(
      (response) => {
        return response
      },
      (error) => {
        const errorMessage = error.response?.data?.message || error.response?.data || error.message || String(error)

        throw BoxliteError.fromString(String(errorMessage), { cause: error })
      },
    )
  }

  public setAccessToken(accessToken: string) {
    this.axiosInstance.defaults.headers.common.Authorization = `Bearer ${accessToken}`
  }

  public async getOrganizationWallet(organizationId: string): Promise<OrganizationWallet> {
    const response = await this.axiosInstance.get(`/organization/${organizationId}/wallet`)
    return response.data
  }

  public async setAutomaticTopUp(organizationId: string, automaticTopUp?: AutomaticTopUp): Promise<void> {
    await this.axiosInstance.put(`/organization/${organizationId}/wallet/automatic-top-up`, automaticTopUp)
  }

  public async getOrganizationTag(
    organizationId: string,
    tag: string,
    signal?: AbortSignal,
  ): Promise<OrganizationTag | null> {
    const query = new URLSearchParams({ tag })
    const response = await this.axiosInstance.get<OrganizationTag>(
      `/organization/${encodeURIComponent(organizationId)}/tags?${query}`,
      { signal, validateStatus: (status) => status === 200 || status === 404 },
    )
    return response.status === 404 ? null : response.data
  }

  public async getOrganizationReferralCode(organizationId: string, signal?: AbortSignal): Promise<string> {
    const { data } = await this.axiosInstance.get<{ code: string }>(
      `/organization/${encodeURIComponent(organizationId)}/referral-code`,
      { signal },
    )
    return data.code
  }

  public async getOrganizationBillingPortalUrl(organizationId: string): Promise<string> {
    const response = await this.axiosInstance.get(`/organization/${organizationId}/portal-url`)
    return response.data
  }

  public async getOrganizationCheckoutUrl(organizationId: string): Promise<string> {
    const response = await this.axiosInstance.get(`/organization/${organizationId}/checkout-url`)
    return readCheckoutUrl(response.data)
  }

  public async redeemCoupon(organizationId: string, couponCode: string): Promise<string> {
    const response = await this.axiosInstance.post(
      `/organization/${organizationId}/redeem-coupon/${encodeURIComponent(couponCode)}`,
    )
    return response.data?.message || 'Coupon redeemed successfully'
  }

  public async getOrganizationPlan(organizationId: string, timeout?: number): Promise<OrganizationPlan | null> {
    const response = await this.axiosInstance.get(
      `/organization/${organizationId}/plan`,
      timeout ? { timeout } : undefined,
    )
    // {} (no `plan` key) means no live plan — the server never sends a bare null.
    const plan = response.data?.plan
    if (!plan) {
      return null
    }
    return {
      ...plan,
      cycleFrom: new Date(plan.cycleFrom),
      cycleTo: new Date(plan.cycleTo),
      ...(plan.dueAt && { dueAt: new Date(plan.dueAt) }),
      ...(plan.trial && {
        trial: {
          ...plan.trial,
          startedAt: new Date(plan.trial.startedAt),
          endsAt: new Date(plan.trial.endsAt),
        },
      }),
    }
  }

  public async getUsageFundingSeries(
    organizationId: string,
    granularity: SeriesGranularity,
    from: Date,
    to: Date,
  ): Promise<UsageFundingBucket[]> {
    const params = new URLSearchParams({ granularity, from: from.toISOString(), to: to.toISOString() })
    const { data } = await this.axiosInstance.get<UsageFundingBucket<string>[]>(
      `/organization/${organizationId}/usage/series?${params}`,
    )
    return data.map(({ from, to, creditFromSubscription, creditFromGrant, creditFromPurchase }) => {
      if (![creditFromSubscription, creditFromGrant, creditFromPurchase].every(Number.isSafeInteger)) {
        throw new BoxliteError('Usage series requires credit amounts for all three sources')
      }
      return { from: new Date(from), to: new Date(to), creditFromSubscription, creditFromGrant, creditFromPurchase }
    })
  }

  /** Either direction can require card verification or issuer authentication. */
  public async upgradePlan(organizationId: string, planId: string): Promise<string | undefined> {
    const response = await this.axiosInstance.post(
      `/organization/${organizationId}/plan/upgrade`,
      { planId },
      planResponse,
    )
    return planChangeUrl(response.data)
  }

  public async downgradePlan(
    organizationId: string,
    planId: string | null,
    timeout?: number,
  ): Promise<string | undefined> {
    const response = await this.axiosInstance.post(
      `/organization/${organizationId}/plan/downgrade`,
      { planId },
      { ...planResponse, timeout },
    )
    return planChangeUrl(response.data)
  }

  public async withdrawPendingPlan(organizationId: string): Promise<void> {
    await this.axiosInstance.delete(`/organization/${organizationId}/plan/pending`)
  }

  /**
   * Commerce caps a page at 100 methods, while the wallet presents one complete
   * saved-card ledger. Bound the walk by the first page's total so a malformed
   * nextPage cannot turn a read into an unbounded request loop.
   */
  public async listAllPaymentMethods(organizationId: string): Promise<PaymentMethod[]> {
    const firstPage = await this.listPaymentMethodsPage(organizationId, 1)
    const paymentMethods = [...firstPage.paymentMethods]

    for (let page = 2; page <= firstPage.meta.totalPages; page += 1) {
      const response = await this.listPaymentMethodsPage(organizationId, page)
      paymentMethods.push(...response.paymentMethods)
    }

    return paymentMethods
  }

  public async setDefaultPaymentMethod(organizationId: string, paymentMethodId: string): Promise<void> {
    await this.axiosInstance.post(`/organization/${organizationId}/payment-methods/${paymentMethodId}/default`)
  }

  /** Removing the default card promotes another saved card server-side. */
  public async removePaymentMethod(organizationId: string, paymentMethodId: string): Promise<void> {
    await this.axiosInstance.delete(`/organization/${organizationId}/payment-methods/${paymentMethodId}`)
  }

  public async listPlans(): Promise<Plan[]> {
    const response = await this.axiosInstance.get('/plan')
    return response.data
  }

  public async getPlanTrialEligibility(organizationId: string): Promise<PlanTrialEligibility[]> {
    const { data } = await this.axiosInstance.get<{ plans: PlanTrialEligibility[] }>(
      `/organization/${encodeURIComponent(organizationId)}/plan/trial-eligibility`,
      { validateStatus: (status) => status === 200 },
    )
    return data.plans
  }

  /**
   * Commerce serves this one anonymously, but it is reached through this client
   * anyway so the dashboard keeps a single billing base URL. The bearer token
   * the client always sends is simply ignored.
   */
  public async getUsagePrices(): Promise<UsagePrices> {
    const response = await this.axiosInstance.get('/usage-prices')
    return response.data
  }

  public async listOrganizationEmails(organizationId: string): Promise<OrganizationEmail[]> {
    const response = await this.axiosInstance.get(`/organization/${organizationId}/email`)
    return response.data.map((email: any) => ({
      ...email,
      verifiedAt: email.verifiedAt ? new Date(email.verifiedAt) : undefined,
    }))
  }

  public async addOrganizationEmail(organizationId: string, email: string): Promise<void> {
    await this.axiosInstance.post(`/organization/${organizationId}/email`, { email })
  }

  public async deleteOrganizationEmail(organizationId: string, email: string): Promise<void> {
    await this.axiosInstance.delete(`/organization/${organizationId}/email`, { data: { email } })
  }

  public async verifyOrganizationEmail(organizationId: string, email: string, token: string): Promise<void> {
    await this.axiosInstance.post(`/organization/${organizationId}/email/verify`, { email, token })
  }

  public async resendOrganizationEmailVerification(organizationId: string, email: string): Promise<void> {
    await this.axiosInstance.post(`/organization/${organizationId}/email/resend`, { email })
  }

  /**
   * Omitting `type` keeps Commerce's default of settlement invoices only, so
   * existing callers are unaffected. Pass `'all'` for a billing history: a
   * document kind added to Commerce later is then included without a dashboard
   * deploy, where an explicit list would drop it silently.
   */
  public async listInvoices(
    organizationId: string,
    page?: number,
    perPage?: number,
    type?: InvoiceTypeFilter,
  ): Promise<PaginatedInvoices> {
    const params = new URLSearchParams()
    if (page !== undefined) {
      params.append('page', page.toString())
    }
    if (perPage !== undefined) {
      params.append('perPage', perPage.toString())
    }
    if (type !== undefined) {
      // An empty list serialises to an empty name and Commerce answers 400.
      // That is the intended outcome: asking for no kinds is a caller bug, and
      // failing loudly beats quietly serving the default set instead.
      params.append('type', typeof type === 'string' ? type : type.join(','))
    }
    const queryString = params.toString()
    const url = `/organization/${organizationId}/invoices${queryString ? `?${queryString}` : ''}`
    const response = await this.axiosInstance.get(url)
    const body = response.data as { items: LegacyInvoice[]; totalItems: number; totalPages: number }
    return { ...body, items: body.items.map(settlementDefaults) }
  }

  public async listWalletTransactions(
    organizationId: string,
    page?: number,
    perPage?: number,
  ): Promise<PaginatedWalletTransactions> {
    const params = new URLSearchParams()
    if (page !== undefined) {
      params.append('page', page.toString())
    }
    if (perPage !== undefined) {
      params.append('perPage', perPage.toString())
    }
    const queryString = params.toString()
    const url = `/organization/${organizationId}/wallet/transactions${queryString ? `?${queryString}` : ''}`
    const response = await this.axiosInstance.get(url)
    return response.data
  }

  public async topUpWallet(organizationId: string, amountCents: number): Promise<PaymentUrl> {
    const response = await this.axiosInstance.post(`/organization/${organizationId}/wallet/top-up`, {
      amountCents,
    } as WalletTopUpRequest)
    return { url: readCheckoutUrl(response.data?.url) }
  }

  private async listPaymentMethodsPage(organizationId: string, page: number): Promise<PaginatedPaymentMethods> {
    const params = new URLSearchParams({ page: page.toString(), perPage: '100' })
    const response = await this.axiosInstance.get(
      `/organization/${organizationId}/payment-methods?${params.toString()}`,
    )
    return response.data
  }
}
