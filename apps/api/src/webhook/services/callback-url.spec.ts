/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

import { BadRequestException } from '@nestjs/common'
import type { LookupAddress } from 'node:dns'
import { lookup } from 'node:dns/promises'
import { validateCallbackUrl } from './callback-url'

jest.mock('node:dns/promises', () => ({ lookup: jest.fn() }))

describe('Webhook callback validation', () => {
  const lookupAll: (host: string, options: { all: true }) => Promise<LookupAddress[]> = lookup
  afterEach(() => jest.clearAllMocks())

  it.each([
    'http://example.org/receiver',
    'file:///tmp/events',
    'not a url',
    'https://a:b@example.org/',
    'https://example.org/#key',
    'https://example.org/a b',
    'https://localhost/',
    'https://router.internal/',
    'https://127.0.0.1/',
    'https://0x7f000001/',
    'https://[::1]/',
    'https://[::ffff:192.168.0.4]/',
    'https://169.254.169.254/',
    'https://10.0.0.3/',
    'https://[fc00::1]/',
    'https://example.org/' + 'x'.repeat(2048),
  ])('rejects an unsafe or malformed URL %s', async (url) => {
    await expect(validateCallbackUrl(url)).rejects.toBeInstanceOf(BadRequestException)
    expect(lookup).not.toHaveBeenCalled()
  })

  it('rejects mixed public and internal DNS results and unresolved destinations', async () => {
    jest
      .mocked(lookupAll)
      .mockResolvedValueOnce([
        { family: 4, address: '93.184.216.34' },
        { family: 6, address: '::1' },
      ])
      .mockRejectedValueOnce(new Error('No result'))
    const url = 'https://events.example.org/'
    await expect(validateCallbackUrl(url)).rejects.toBeInstanceOf(BadRequestException)
    await expect(validateCallbackUrl(url)).rejects.toBeInstanceOf(BadRequestException)
  })

  it('normalizes the public origin and retains the exact query and path', async () => {
    jest.mocked(lookupAll).mockResolvedValueOnce([{ family: 4, address: '93.184.216.34' }])
    await expect(validateCallbackUrl('HTTPS://EXAMPLE.ORG:443/a%2Fb?token=A+B&x=1')).resolves.toBe(
      'https://example.org/a%2Fb?token=A+B&x=1',
    )
    expect(lookup).toHaveBeenCalledWith('example.org', { all: true })
  })
})
