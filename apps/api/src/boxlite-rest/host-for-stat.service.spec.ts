/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { HostForStatService } from './host-for-stat.service'

function serviceWith(fetchImpl: jest.Mock, interfaceProvider: jest.Mock = jest.fn().mockReturnValue({})) {
  const service = new HostForStatService()
  Object.assign(service, { fetchImpl, interfaceProvider })
  return service
}

describe('HostForStatService', () => {
  it('uses the public egress address and queries it only once per instance', async () => {
    const fetchImpl = jest
      .fn()
      .mockResolvedValueOnce(new Response('203.0.113.10', { status: 200 }))
      .mockResolvedValueOnce(new Response('not found', { status: 404 }))
    const service = serviceWith(fetchImpl)

    await expect((service as any).get()).resolves.toBe('203.0.113.10')
    await expect((service as any).get()).resolves.toBe('203.0.113.10')

    expect(fetchImpl).toHaveBeenCalledTimes(2)
    expect(fetchImpl).toHaveBeenCalledWith(
      'https://api.ipify.org',
      expect.objectContaining({ signal: expect.any(AbortSignal) }),
    )
  })

  it('uses the instance metadata public address when the egress lookup fails', async () => {
    const fetchImpl = jest
      .fn()
      .mockRejectedValueOnce(new Error('unavailable'))
      .mockResolvedValueOnce(new Response('198.51.100.20', { status: 200 }))
    const service = serviceWith(fetchImpl)

    await expect((service as any).get()).resolves.toBe('198.51.100.20')
    expect(fetchImpl).toHaveBeenCalledWith(
      'http://metadata.google.internal/computeMetadata/v1/instance/network-interfaces/0/access-configs/0/external-ip',
      expect.objectContaining({ headers: { 'Metadata-Flavor': 'Google' } }),
    )
  })

  it('falls back to a non-internal local address when public lookups fail', async () => {
    const fetchImpl = jest.fn().mockRejectedValue(new Error('unavailable'))
    const interfaceProvider = jest.fn().mockReturnValue({
      lo: [{ address: '127.0.0.1', family: 'IPv4', internal: true }],
      eth0: [{ address: '10.0.0.8', family: 'IPv4', internal: false }],
    })
    const service = serviceWith(fetchImpl, interfaceProvider)

    await expect((service as any).get()).resolves.toBe('10.0.0.8')
  })
})
