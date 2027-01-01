// @vitest-environment jsdom
/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { http, HttpResponse } from 'msw'
import { setupServer } from 'msw/node'
import { afterAll, afterEach, beforeAll, describe, expect, it } from 'vitest'
import { readPaymentWarning, submitPlanPayment } from '@/lib/plan-payment'
import { BillingApiClient } from './billingApiClient'

const server = setupServer()
const selection = { userId: 'owner', organizationId: 'org', planId: 'pro' }
const api = new BillingApiClient('/billing', 'test-token')

beforeAll(() => server.listen({ onUnhandledRequest: 'error' }))
afterEach(() => {
  server.resetHandlers()
  sessionStorage.clear()
})
afterAll(() => server.close())

describe.each(['upgrade', 'downgrade'] as const)('%s plan payment response', (direction) => {
  function purchase(body: string | null, status = 200) {
    server.use(
      http.post(
        `/billing/organization/org/plan/${direction}`,
        () => new HttpResponse(body, { status, headers: { 'Content-Type': 'application/json' } }),
      ),
    )
    return submitPlanPayment(selection, false, () => api[`${direction}Plan`]('org', 'pro'))
  }

  it.each(['null', '""'])('keeps the payment warning for a JSON %s document', async (body) => {
    await expect(purchase(body)).rejects.toThrow('Invalid plan change response')
    expect(readPaymentWarning(selection)?.planId).toBe('pro')
  })

  it('clears the payment warning for an empty 204', async () => {
    await expect(purchase(null, 204)).resolves.toBeUndefined()
    expect(readPaymentWarning(selection)).toBeNull()
  })

  it('keeps the payment warning while the issuer verifies the payment', async () => {
    const url = 'https://hooks.stripe.com/3d_secure_2/hosted?intent=pi_test'
    await expect(purchase(JSON.stringify({ url }))).resolves.toBe(url)
    expect(readPaymentWarning(selection)?.planId).toBe('pro')
  })
})
