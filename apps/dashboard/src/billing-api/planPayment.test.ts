// @vitest-environment jsdom
/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { http, HttpResponse } from 'msw'
import { setupServer } from 'msw/node'
import { toast } from 'sonner'
import { afterAll, afterEach, beforeAll, describe, expect, it, vi } from 'vitest'
import { readPendingPlanUpgrade } from '@/lib/pending-plan-upgrade'
import { clearPaymentWarning, readPaymentWarning, submitPlanPayment } from '@/lib/plan-payment'
import { BillingApiClient } from './billingApiClient'

const server = setupServer()
const selection = { userId: 'owner', organizationId: 'org', planId: 'pro' }
const api = new BillingApiClient('/billing', 'test-token')

beforeAll(() => server.listen({ onUnhandledRequest: 'error' }))
afterEach(() => {
  server.resetHandlers()
  vi.restoreAllMocks()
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

  it('allows a corrected purchase after a definitive validation failure', async () => {
    await expect(purchase('{"message":"Invalid plan"}', 422)).rejects.toThrow('Invalid plan')
    expect(readPaymentWarning(selection)).toBeNull()
    await expect(purchase(null, 204)).resolves.toBeUndefined()
  })

  it('keeps the payment warning while the issuer verifies the payment', async () => {
    const url = 'https://hooks.stripe.com/3d_secure_2/hosted?intent=pi_test'
    await expect(purchase(JSON.stringify({ url }))).resolves.toBe(url)
    expect(readPaymentWarning(selection)?.planId).toBe('pro')
  })
})

describe('plan payment response recovery', () => {
  function currentWarning() {
    const warning = readPaymentWarning(selection)
    if (!warning) throw new Error('Expected a payment warning')
    return warning
  }

  it.each(['{}', 'unreadable'])('does not submit when storage returns %s after a write', async (value) => {
    vi.spyOn(Storage.prototype, 'getItem').mockReturnValue(value)
    const submit = vi.fn()
    await expect(submitPlanPayment(selection, false, submit)).rejects.toThrow('No payment request was sent.')
    expect(submit).not.toHaveBeenCalled()
  })

  it('blocks other plans after a lost response and keeps a newer warning safe from stale review', async () => {
    const submit = vi.fn().mockRejectedValue('offline')
    await expect(submitPlanPayment(selection, false, submit)).rejects.toBe('offline')
    const first = currentWarning()
    await expect(submitPlanPayment({ ...selection, planId: 'team' }, false, submit)).rejects.toThrow(
      'Review your last payment',
    )
    expect(submit).toHaveBeenCalledOnce()
    expect(clearPaymentWarning(first)).toBe(true)

    await expect(submitPlanPayment(selection, false, async () => 'http://example.test/pay')).rejects.toThrow(
      'Invalid payment redirect.',
    )
    expect(clearPaymentWarning(first)).toBe(false)
    expect(currentWarning().attempt).not.toBe(first.attempt)
  })

  it('keeps a bank challenge visible if storage denies removal', async () => {
    await submitPlanPayment(selection, false, async () => 'https://hooks.stripe.com/3d_secure_2/hosted')
    const warning = currentWarning()
    vi.spyOn(Storage.prototype, 'removeItem').mockImplementation(() => {
      throw new Error('Storage denied')
    })
    expect(clearPaymentWarning(warning)).toBe(false)
    expect(readPaymentWarning(selection)).toEqual(warning)
  })

  it('directs the owner back to Plans when the card setup cannot be saved for automatic return', async () => {
    const info = vi.spyOn(toast, 'info').mockReturnValue('info')
    const url = 'https://checkout.stripe.com/c/pay/cs_test'
    const redirect = await submitPlanPayment(selection, true, async () => {
      vi.spyOn(Storage.prototype, 'setItem').mockImplementation(() => {
        throw new Error('Storage full')
      })
      return url
    })
    expect(redirect).toBe(url)
    expect(info).toHaveBeenCalledWith(expect.stringContaining('return to Plans'))
    expect(readPendingPlanUpgrade()).toBeNull()
    expect(readPaymentWarning(selection)).toBeNull()
  })
})
