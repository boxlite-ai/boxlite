/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

jest.mock('axios', () => ({
  __esModule: true,
  default: { get: jest.fn() },
}))

import axios from 'axios'
import { CommerceInternalClient } from './commerce-internal.client'
import { CommerceUnavailableError } from './commerce.errors'

const get = axios.get as jest.Mock

const INVITER_ID = '0b5f4d6e-8c1a-4f7b-9e2d-3a6c8b1f0e47'

function makeClient(settings: Record<string, unknown> = {}) {
  const values: Record<string, unknown> = {
    billingApiUrl: 'https://commerce.test/api/billing/',
    'usageExport.token': 'shared-token',
    'usageExport.enabled': false,
    'usageExport.allocationSnapshotEnabled': false,
    'usageExport.url': 'https://commerce.test',
    ...settings,
  }
  const configService = { get: jest.fn((key: string) => values[key]) }
  const client = new CommerceInternalClient(configService as never)
  const logger = (
    client as unknown as { logger: { warn: (message: string) => void; error: (message: string) => void } }
  ).logger
  return {
    client,
    warn: jest.spyOn(logger, 'warn').mockImplementation(() => undefined),
    error: jest.spyOn(logger, 'error').mockImplementation(() => undefined),
  }
}

function httpFailure(status: number) {
  // What axios rejects with: the request config, bearer token included, rides along.
  return Object.assign(new Error(`Request failed with status code ${status}`), {
    response: { status },
    config: { headers: { authorization: 'Bearer shared-token' } },
  })
}

beforeEach(() => {
  get.mockReset()
})

describe('CommerceInternalClient', () => {
  describe('isConfigured', () => {
    it('is true with BILLING_API_URL and the shared token', () => {
      expect(makeClient().client.isConfigured()).toBe(true)
    })

    it.each([
      ['BILLING_API_URL', { billingApiUrl: undefined }],
      ['the shared token', { 'usageExport.token': undefined }],
    ])('is false without %s', (_label, settings) => {
      expect(makeClient(settings).client.isConfigured()).toBe(false)
    })
  })

  describe('organizationPlan', () => {
    const ask = (data: unknown) => {
      get.mockResolvedValueOnce({ data })
      return makeClient().client.organizationPlan(INVITER_ID)
    }

    it('asks the billing API for one organization and gives up after two seconds', async () => {
      await ask({ plan: { planName: 'Pro', status: 'active' } })
      const [url, config] = get.mock.calls[0]
      expect(url).toBe(`https://commerce.test/api/billing/organization/${INVITER_ID}/plan`)
      expect(config).toMatchObject({
        timeout: 2_000,
        maxRedirects: 0,
        signal: expect.any(AbortSignal),
        headers: { authorization: 'Bearer shared-token' },
      })
    })

    it.each<[object, { plan: string; plan_status: string }]>([
      [{}, { plan: 'none', plan_status: 'none' }],
      [{ plan: { planName: 'Pro', status: 'active' } }, { plan: 'Pro', plan_status: 'active' }],
      [{ plan: { planName: 'Pro', status: 'active', trial: null } }, { plan: 'Pro', plan_status: 'active' }],
      ...['not_attempted', 'pending', 'failed'].map(
        (conversionState): [object, { plan: string; plan_status: string }] => [
          { plan: { planName: 'Starter', status: 'active', trial: { conversionState } } },
          { plan: 'Starter', plan_status: 'trialing' },
        ],
      ),
      [
        { plan: { planName: 'Starter', status: 'active', trial: { conversionState: 'succeeded' } } },
        { plan: 'Starter', plan_status: 'active' },
      ],
      [
        { plan: { planName: 'Starter', status: 'past_due', trial: { conversionState: 'failed' } } },
        { plan: 'Starter', plan_status: 'past_due' },
      ],
      [{ plan: { planName: 'Pro', status: 'canceled' } }, { plan: 'Pro', plan_status: 'canceled' }],
    ])('reads %j as %j', async (answer, expected) => {
      await expect(ask(answer)).resolves.toEqual(expected)
    })

    it.each([
      null,
      '<html>',
      [],
      { plan: null },
      { message: 'not found' },
      { plan: { status: 'active' } },
      { plan: { planName: '', status: 'active' } },
      { plan: { planName: 'Pro', status: 'paused' } },
      { plan: { planName: 'Pro', status: 'active', trial: {} } },
    ])('rejects the malformed answer %j', async (answer) => {
      await expect(ask(answer)).rejects.toBeInstanceOf(CommerceUnavailableError)
    })

    it.each([401, 404, 500])('reports HTTP %i as unavailable without the token', async (status) => {
      get.mockRejectedValueOnce(httpFailure(status))
      const { client, warn } = makeClient()
      const caught = await client.organizationPlan(INVITER_ID).catch((rejection) => rejection)
      expect(caught).toBeInstanceOf(CommerceUnavailableError)
      expect(JSON.stringify([caught.message, ...warn.mock.calls])).not.toContain('shared-token')
    })
  })

  describe('resolveReferralCode', () => {
    it("looks the normalized code up on Commerce's bare origin with the service token", async () => {
      get.mockResolvedValueOnce({ status: 200, data: { organizationId: INVITER_ID, code: 'ABCD2345EF' } })
      const { client } = makeClient()

      await expect(client.resolveReferralCode(' abcd2345ef ')).resolves.toBe(INVITER_ID)

      expect(get).toHaveBeenCalledTimes(1)
      const [url, config] = get.mock.calls[0]
      // The internal route sits outside the /api/billing prefix BILLING_API_URL carries.
      expect(url).toBe('https://commerce.test/internal/organization')
      expect(config).toMatchObject({
        params: { 'referral-code': 'ABCD2345EF' },
        timeout: 5_000,
        headers: { authorization: 'Bearer shared-token' },
      })
      expect([200, 404].map(config.validateStatus)).toEqual([true, true])
      expect([201, 204, 301, 400, 500].map(config.validateStatus)).toEqual([false, false, false, false, false])
    })

    it.each(['usageExport.enabled', 'usageExport.allocationSnapshotEnabled'])(
      'uses USAGE_EXPORT_URL while %s is on',
      async (flag) => {
        get.mockResolvedValueOnce({ status: 200, data: { organizationId: INVITER_ID } })
        const { client } = makeClient({ [flag]: true, 'usageExport.url': 'https://commerce.internal/prefix' })

        await client.resolveReferralCode('ABCD2345EF')

        expect(get).toHaveBeenCalledWith('https://commerce.internal/prefix/internal/organization', expect.anything())
      },
    )

    it('uses the configured internal base even when export is off', async () => {
      get.mockResolvedValueOnce({ status: 200, data: { organizationId: INVITER_ID } })
      const { client } = makeClient({ 'usageExport.url': 'https://commerce.internal/prefix' })

      await client.resolveReferralCode('ABCD2345EF')

      expect(get).toHaveBeenCalledWith('https://commerce.internal/prefix/internal/organization', expect.anything())
    })

    it.each(['', 'ABCD2345E', 'ABCD2345EFG', 'ABCD2345E0', 'ABCD2345EI', 'ABCD-2345E'])(
      'returns null for %p without asking Commerce',
      async (code) => {
        const { client } = makeClient()

        await expect(client.resolveReferralCode(code)).resolves.toBeNull()
        expect(get).not.toHaveBeenCalled()
      },
    )

    it('returns null when Commerce does not know the code', async () => {
      get.mockResolvedValueOnce({ status: 404, data: { message: 'Referral code not found' } })

      await expect(makeClient().client.resolveReferralCode('ABCD2345EF')).resolves.toBeNull()
    })

    it.each([null, '<html>', {}, { organizationId: 42 }, { organizationId: 'org-a' }])(
      'fails closed when a 200 carries %p instead of an organization uuid',
      async (data) => {
        get.mockResolvedValueOnce({ status: 200, data })
        const { client, error } = makeClient()

        await expect(client.resolveReferralCode('ABCD2345EF')).rejects.toBeInstanceOf(CommerceUnavailableError)
        expect(error).toHaveBeenCalledTimes(1)
      },
    )

    it.each([400, 401, 403, 429, 500, 503])(
      'reports Commerce HTTP %i as unavailable without leaking the token',
      async (status) => {
        get.mockRejectedValueOnce(httpFailure(status))
        const { client, warn, error } = makeClient()

        const caught = await client.resolveReferralCode('ABCD2345EF').catch((rejection) => rejection)

        expect(caught).toBeInstanceOf(CommerceUnavailableError)
        expect(caught.message).toContain(`HTTP ${status}`)
        expect(caught.cause).toBeUndefined()
        expect(warn).toHaveBeenCalledWith(expect.stringContaining(`HTTP ${status}`))
        expect(JSON.stringify([caught.message, ...warn.mock.calls, ...error.mock.calls])).not.toContain('shared-token')
      },
    )

    it('reports a timeout as unavailable', async () => {
      get.mockRejectedValueOnce(Object.assign(new Error('timeout of 5000ms exceeded'), { code: 'ECONNABORTED' }))
      const { client, warn } = makeClient()

      await expect(client.resolveReferralCode('ABCD2345EF')).rejects.toBeInstanceOf(CommerceUnavailableError)
      expect(warn).toHaveBeenCalledWith(expect.stringContaining('ECONNABORTED'))
    })

    it('refuses to run while Commerce is not configured', async () => {
      const { client } = makeClient({ billingApiUrl: undefined })

      await expect(client.resolveReferralCode('ABCD2345EF')).rejects.toBeInstanceOf(CommerceUnavailableError)
      expect(get).not.toHaveBeenCalled()
    })
  })
})
