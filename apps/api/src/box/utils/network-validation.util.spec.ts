/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { isValidNetworkAllowEntry, validateNetworkAllowList } from './network-validation.util'

describe('network allow list validation', () => {
  it.each(['api.openai.com', '*.anthropic.com', '192.168.1.1', '10.0.0.0/8'])(
    'accepts supported allow_net entry %s',
    (entry) => {
      expect(isValidNetworkAllowEntry(entry)).toBe(true)
    },
  )

  it.each(['', 'https://api.openai.com', '*example.com', 'api..openai.com', '10.0.0.0/33', '999.0.0.1'])(
    'rejects invalid allow_net entry %s',
    (entry) => {
      expect(isValidNetworkAllowEntry(entry)).toBe(false)
    },
  )

  it('accepts allow_net lists with hostnames, wildcards, IPs, and CIDRs', () => {
    expect(() =>
      validateNetworkAllowList(['api.openai.com', ' *.anthropic.com', '192.168.1.1', '10.0.0.0/8']),
    ).not.toThrow()
  })

  it('counts all 64 rules before normalization', () => {
    const entries = Array(64).fill('*.example.com:443')
    expect(() => validateNetworkAllowList(entries)).not.toThrow()
    expect(() => validateNetworkAllowList([...entries, 'a.com'])).toThrow('more than 64 networks')
    expect(() => validateNetworkAllowList([' '])).toThrow('Invalid network allow list entry')
  })

  it.each(['[2001:db8::/64]:53', '192.0.2.0/24:443', '::ffff:192.0.2.8/96', 'example.org:65535'])(
    'accepts %s',
    (entry) => {
      expect(() => validateNetworkAllowList([entry])).not.toThrow()
      expect(isValidNetworkAllowEntry(entry)).toBe(false)
    },
  )

  it.each(['*.1.2.3.4', '1234.0.1.2', '::ffff:192.0.2.8/95', 'fe80::1%en0', '[::1]:0', 'host:65536'])(
    'rejects %s',
    (entry) => expect(() => validateNetworkAllowList([entry])).toThrow('Invalid network allow list'),
  )

  it('rejects invalid allow_net entries', () => {
    expect(() => validateNetworkAllowList(['api.openai.com', '10.0.0.0/33'])).toThrow(
      'Invalid network allow list entry',
    )
  })
})
