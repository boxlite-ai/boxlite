/* Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0 */

import { boxLimitsConfig } from './configuration'

const defaults = {
  maxNetTxKbpsPerBox: 100_000,
  maxNetRxKbpsPerBox: 200_000,
  maxNetBurstBytesPerBox: 5_242_880,
  maxNetTxPpsPerBox: 15_000,
  maxNetRxPpsPerBox: 25_000,
  maxNetActiveConnectionsPerBox: 1_024,
  maxNetNewCpsPerBox: 100,
  maxNetCpsBurstPerBox: 64,
  networkPhase2Enabled: false,
}

describe('per-Box network limit configuration', () => {
  it('starts from the platform defaults with Phase 2 off', () => {
    expect(boxLimitsConfig({})).toEqual(defaults)
  })

  it('takes every ceiling from the environment, where 0 means unlimited', () => {
    expect(
      boxLimitsConfig({
        BOX_DEFAULT_MAX_NET_TX_KBPS: '0',
        BOX_DEFAULT_MAX_NET_RX_KBPS: '500000',
        BOX_DEFAULT_MAX_NET_BURST_BYTES: '1048576',
        BOX_DEFAULT_MAX_NET_TX_PPS: '0',
        BOX_DEFAULT_MAX_NET_RX_PPS: '0',
        BOX_DEFAULT_MAX_NET_ACTIVE_CONNECTIONS: '2048',
        BOX_DEFAULT_MAX_NET_NEW_CPS: '250',
        BOX_DEFAULT_MAX_NET_CPS_BURST: '128',
        BOX_NETWORK_PHASE2_ENABLED: 'true',
      }),
    ).toEqual({
      ...defaults,
      maxNetTxKbpsPerBox: 0,
      maxNetRxKbpsPerBox: 500_000,
      maxNetBurstBytesPerBox: 1_048_576,
      maxNetTxPpsPerBox: 0,
      maxNetRxPpsPerBox: 0,
      maxNetActiveConnectionsPerBox: 2_048,
      maxNetNewCpsPerBox: 250,
      maxNetCpsBurstPerBox: 128,
      networkPhase2Enabled: true,
    })
  })

  it.each([
    'BOX_DEFAULT_MAX_NET_TX_KBPS',
    'BOX_DEFAULT_MAX_NET_RX_KBPS',
    'BOX_DEFAULT_MAX_NET_TX_PPS',
    'BOX_DEFAULT_MAX_NET_RX_PPS',
    'BOX_DEFAULT_MAX_NET_ACTIVE_CONNECTIONS',
    'BOX_DEFAULT_MAX_NET_NEW_CPS',
    'BOX_DEFAULT_MAX_NET_BURST_BYTES',
    'BOX_DEFAULT_MAX_NET_CPS_BURST',
  ])('refuses to start with a non-integer %s', (name) => {
    expect(() => boxLimitsConfig({ [name]: '1.5' })).toThrow(name)
    expect(() => boxLimitsConfig({ [name]: '-1' })).toThrow(name)
  })

  it.each(['BOX_DEFAULT_MAX_NET_BURST_BYTES', 'BOX_DEFAULT_MAX_NET_CPS_BURST'])(
    'requires %s to be positive',
    (name) => {
      expect(() => boxLimitsConfig({ [name]: '0' })).toThrow(name)
    },
  )

  it.each([
    ['BOX_DEFAULT_MAX_NET_RX_KBPS', 368_934_881_474_191],
    ['BOX_DEFAULT_MAX_NET_TX_PPS', 4_611_686_018_427_387],
  ] as const)('rejects %s beyond the native bucket size', (key, max) => {
    expect(() => boxLimitsConfig({ [key]: String(max + 1) })).toThrow(key)
  })
  it.each(['false', '1', 'TRUE', ''])('keeps Phase 2 off for %j', (value) => {
    expect(boxLimitsConfig({ BOX_NETWORK_PHASE2_ENABLED: value }).networkPhase2Enabled).toBe(false)
  })
})
