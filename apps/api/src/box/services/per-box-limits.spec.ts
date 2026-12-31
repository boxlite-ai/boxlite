/* Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0 */

import { BadRequestException, HttpException } from '@nestjs/common'
import {
  DEFAULT_MAX_NET_BURST_BYTES_PER_BOX,
  type NetworkRateLimitRequest,
  publicNetworkRateLimit,
  requestedNetworkRateLimit,
  resolveCreatedNetworkRateLimit,
  resolveRestoredNetworkRateLimit,
} from './per-box-limits'

const policy = {
  maxNetTxKbpsPerBox: 100_000,
  maxNetRxKbpsPerBox: 200_000,
  maxNetBurstBytesPerBox: 5_242_880,
}
const defaultShaping = {
  requested: {},
  effective: { txKbps: 100_000, rxKbps: 200_000, txBurstBytes: 5_242_880, rxBurstBytes: 5_242_880 },
}

function refusal(run: () => unknown): { status: number; body: unknown } {
  try {
    run()
  } catch (error) {
    if (!(error instanceof HttpException)) throw error
    return { status: error.getStatus(), body: error.getResponse() }
  }
  throw new Error('expected a refusal')
}

describe('network rate limit of a new Box', () => {
  it.each([undefined, {}, { txKbps: 0, rxKbps: 0 }])(
    'inherits both organization ceilings when the request is %j',
    (request) => {
      expect(resolveCreatedNetworkRateLimit(request, true, policy)).toEqual(defaultShaping)
    },
  )

  it('tightens one direction and leaves the other inherited', () => {
    expect(resolveCreatedNetworkRateLimit({ txKbps: 20_000 }, true, policy)).toEqual({
      requested: { txKbps: 20_000 },
      effective: { txKbps: 20_000, rxKbps: 200_000, txBurstBytes: 5_242_880, rxBurstBytes: 5_242_880 },
    })
  })

  it('keeps an explicit value equal to the ceiling as a request', () => {
    expect(resolveCreatedNetworkRateLimit({ rxKbps: 200_000 }, true, policy)?.requested).toEqual({ rxKbps: 200_000 })
  })

  it.each([
    [
      { txKbps: 100_001 },
      'Requested network rate limit exceeds per-box limits: tx_kbps 100001 exceeds the per-box limit of 100000',
    ],
    [
      { rxKbps: 200_001 },
      'Requested network rate limit exceeds per-box limits: rx_kbps 200001 exceeds the per-box limit of 200000',
    ],
    [
      { txKbps: 20_000, rxKbps: 300_000 },
      'Requested network rate limit exceeds per-box limits: rx_kbps 300000 exceeds the per-box limit of 200000',
    ],
  ])('refuses a request above the ceiling %j with HTTP 400', (request, message) => {
    expect(refusal(() => resolveCreatedNetworkRateLimit(request, true, policy))).toEqual({
      status: 400,
      body: { message, code: 'invalid_argument' },
    })
  })

  it.each([
    [{ maxNetTxKbpsPerBox: 0 }, { txKbps: 5_000_000 }, { txKbps: 5_000_000, txBurstBytes: 5_242_880 }],
    [{ maxNetRxKbpsPerBox: 0 }, { rxKbps: 5_000_000 }, { rxKbps: 5_000_000, rxBurstBytes: 5_242_880 }],
  ])(
    'passes a request through an unlimited ceiling %j while the other direction stays inherited',
    (unlimited, request, passedThrough) => {
      expect(resolveCreatedNetworkRateLimit(request, true, { ...policy, ...unlimited })).toEqual({
        requested: request,
        effective: {
          txKbps: 100_000,
          rxKbps: 200_000,
          txBurstBytes: 5_242_880,
          rxBurstBytes: 5_242_880,
          ...passedThrough,
        },
      })
    },
  )

  it('shapes neither direction nor grants a burst when both ceilings are unlimited', () => {
    expect(
      resolveCreatedNetworkRateLimit(undefined, true, { maxNetTxKbpsPerBox: 0, maxNetRxKbpsPerBox: 0 }),
    ).toBeUndefined()
    expect(resolveCreatedNetworkRateLimit({ txKbps: 0 }, true, {})).toBeUndefined()
  })

  it('grants no burst to an unlimited direction', () => {
    expect(resolveCreatedNetworkRateLimit({ rxKbps: 10_000 }, true, { ...policy, maxNetTxKbpsPerBox: 0 })).toEqual({
      requested: { rxKbps: 10_000 },
      effective: { rxKbps: 10_000, rxBurstBytes: 5_242_880 },
    })
  })

  it('takes the burst from the organization policy', () => {
    expect(resolveCreatedNetworkRateLimit(undefined, true, { ...policy, maxNetBurstBytesPerBox: 3_145_728 })).toEqual({
      requested: {},
      effective: { txKbps: 100_000, rxKbps: 200_000, txBurstBytes: 3_145_728, rxBurstBytes: 3_145_728 },
    })
    expect(
      resolveCreatedNetworkRateLimit(undefined, true, { maxNetTxKbpsPerBox: 100_000 })?.effective.txBurstBytes,
    ).toBe(DEFAULT_MAX_NET_BURST_BYTES_PER_BOX)
  })

  it.each([0, -1, 1.5, Number.MAX_SAFE_INTEGER + 1])('treats a burst of %p in the policy as broken', (burst) => {
    expect(() => resolveCreatedNetworkRateLimit(undefined, true, { ...policy, maxNetBurstBytesPerBox: burst })).toThrow(
      'maxNetBurstBytesPerBox',
    )
  })

  describe('without outbound network', () => {
    it('injects nothing and never consults the policy', () => {
      expect(resolveCreatedNetworkRateLimit(undefined, false, { networkUnverified: true })).toBeUndefined()
      expect(resolveCreatedNetworkRateLimit({ txKbps: 0 }, false, {})).toBeUndefined()
    })

    it.each([{ txKbps: 20_000 }, { rxKbps: 1 }, { txKbps: 0, rxKbps: 20_000 }])(
      'refuses an explicit request %j with HTTP 400',
      (request) => {
        expect(refusal(() => resolveCreatedNetworkRateLimit(request, false, policy))).toEqual({
          status: 400,
          body: {
            message: 'advanced.network_rate_limit cannot be set when outbound network is disabled',
            code: 'invalid_argument',
          },
        })
      },
    )
  })

  describe('when the organization policy cannot be verified', () => {
    it.each([undefined, {}, { txKbps: 0 }, { txKbps: 10 }])(
      'refuses every enabled request %j with HTTP 503, including inherited and lowered ones',
      (request) => {
        expect(
          refusal(() => resolveCreatedNetworkRateLimit(request, true, { ...policy, networkUnverified: true })),
        ).toEqual({
          status: 503,
          body: {
            message: 'Could not verify the subscription network policy',
            code: 'upstream_unavailable',
          },
        })
      },
    )
  })
})

describe('network rate limit of a cold restore', () => {
  const lowered = { maxNetTxKbpsPerBox: 10_000, maxNetRxKbpsPerBox: 200_000, maxNetBurstBytesPerBox: 3_145_728 }

  it('treats a snapshot without a request as a new Box', () => {
    expect(resolveRestoredNetworkRateLimit(null, true, policy)).toEqual(defaultShaping)
  })

  it('caps each lowered direction and keeps the original request for a later restore', () => {
    expect(resolveRestoredNetworkRateLimit({ txKbps: 20_000 }, true, lowered)).toEqual({
      requested: { txKbps: 20_000 },
      effective: { txKbps: 10_000, rxKbps: 200_000, txBurstBytes: 3_145_728, rxBurstBytes: 3_145_728 },
    })
    expect(
      resolveRestoredNetworkRateLimit({ txKbps: 20_000 }, true, { ...policy, maxNetTxKbpsPerBox: 300_000 }),
    ).toEqual({
      requested: { txKbps: 20_000 },
      effective: { txKbps: 20_000, rxKbps: 200_000, txBurstBytes: 5_242_880, rxBurstBytes: 5_242_880 },
    })
  })

  it('follows the ceiling up and down for an inherited direction', () => {
    const inherited = resolveRestoredNetworkRateLimit({}, true, { ...policy, maxNetRxKbpsPerBox: 300_000 })
    expect(inherited).toEqual({
      requested: {},
      effective: { txKbps: 100_000, rxKbps: 300_000, txBurstBytes: 5_242_880, rxBurstBytes: 5_242_880 },
    })
    expect(inherited?.requested).toEqual({})
  })

  it("drops the phase 2 values of an older snapshot and takes them only from today's policy", () => {
    const legacy = { txKbps: 20_000, rxKbps: 0, txPps: 999_999, cpsBurst: 1 } as unknown as NetworkRateLimitRequest
    expect(resolveRestoredNetworkRateLimit(legacy, true, policy)).toEqual({
      requested: { txKbps: 20_000 },
      effective: { txKbps: 20_000, rxKbps: 200_000, txBurstBytes: 5_242_880, rxBurstBytes: 5_242_880 },
    })
  })

  it('refuses a snapshot that asked for bandwidth on a Box without network', () => {
    expect(() => resolveRestoredNetworkRateLimit({ txKbps: 20_000 }, false, policy)).toThrow(BadRequestException)
  })
})

describe('Phase 2 protection', () => {
  const phase2 = {
    maxNetTxKbpsPerBox: 100_000,
    maxNetRxKbpsPerBox: 200_000,
    maxNetBurstBytesPerBox: 5_242_880,
    maxNetTxPpsPerBox: 15_000,
    maxNetRxPpsPerBox: 25_000,
    maxNetActiveConnectionsPerBox: 1_024,
    maxNetNewCpsPerBox: 100,
    maxNetCpsBurstPerBox: 64,
  }

  it('is off by default even when the policy carries its values', () => {
    expect(resolveCreatedNetworkRateLimit(undefined, true, phase2)).toEqual(defaultShaping)
  })

  it('comes from the organization policy alone once enabled', () => {
    expect(resolveCreatedNetworkRateLimit({ txKbps: 20_000 }, true, { ...phase2, networkPhase2Enabled: true })).toEqual(
      {
        requested: { txKbps: 20_000 },
        effective: {
          txKbps: 20_000,
          rxKbps: 200_000,
          txBurstBytes: 5_242_880,
          rxBurstBytes: 5_242_880,
          txPps: 15_000,
          rxPps: 25_000,
          maxActiveConnections: 1_024,
          maxNewCps: 100,
          cpsBurst: 64,
        },
      },
    )
  })

  it('sends nothing for a protection the policy sets to unlimited', () => {
    const effective = resolveCreatedNetworkRateLimit(undefined, true, {
      ...phase2,
      networkPhase2Enabled: true,
      maxNetTxPpsPerBox: 0,
      maxNetRxPpsPerBox: 0,
      maxNetNewCpsPerBox: 0,
    })?.effective
    expect(effective).toEqual({ ...defaultShaping.effective, maxActiveConnections: 1_024 })
  })
})

describe('network rate limit projections', () => {
  it('keeps only explicit positive bandwidth as the stored request', () => {
    expect(requestedNetworkRateLimit({ txKbps: 20_000, rxKbps: 0 })).toEqual({ txKbps: 20_000 })
    expect(requestedNetworkRateLimit(undefined)).toEqual({})
  })

  it('exposes only positive bandwidth from an effective policy', () => {
    expect(publicNetworkRateLimit({ txKbps: 20_000, txBurstBytes: 5, maxNewCps: 100 })).toEqual({ txKbps: 20_000 })
    expect(publicNetworkRateLimit({ txPps: 15_000 })).toBeUndefined()
    expect(publicNetworkRateLimit(undefined)).toBeUndefined()
  })
})
