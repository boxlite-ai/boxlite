/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { BadRequestException } from '@nestjs/common'
import { AuditOpenSearchStorageAdapter } from './audit-opensearch.adapter'

function makeHits(count: number) {
  return Array.from({ length: count }, (_, index) => ({
    _source: {
      id: `log-${index + 1}`,
      actorId: 'user-1',
      actorEmail: 'alice@example.com',
      organizationId: 'org-1',
      action: 'create',
      targetType: 'box',
      targetId: `box-${index + 1}`,
      statusCode: 201,
      createdAt: `2026-12-01T00:00:${String(index).padStart(2, '0')}.000Z`,
    },
  }))
}

describe('AuditOpenSearchStorageAdapter pagination window', () => {
  function createAdapter() {
    const search = jest.fn()
    const count = jest.fn().mockResolvedValue({ body: { count: 10_025 } })
    const configService = { getOrThrow: jest.fn().mockReturnValue('audit-logs') }
    const adapter = new AuditOpenSearchStorageAdapter(configService as any, { search, count } as any)
    return { adapter, search, count }
  }

  it('returns a cursor on page 399 so page 400 switches to search_after before exceeding 10,000 hits', async () => {
    const { adapter, search } = createAdapter()
    search
      .mockResolvedValueOnce({
        body: {
          hits: {
            total: { value: 10_000, relation: 'gte' },
            hits: makeHits(26),
          },
        },
      })
      .mockResolvedValueOnce({
        body: {
          hits: {
            total: { value: 10_000, relation: 'gte' },
            hits: makeHits(26),
          },
        },
      })

    const page399 = await adapter.getOrganizationLogs('org-1', 399, 25, {})
    expect(search).toHaveBeenNthCalledWith(
      1,
      expect.objectContaining({
        body: expect.objectContaining({ from: 9950, size: 26 }),
      }),
    )
    expect(page399.items).toHaveLength(25)
    expect(page399.nextToken).toBeDefined()

    const page400 = await adapter.getOrganizationLogs('org-1', 400, 25, {}, page399.nextToken)
    const secondCallBody = search.mock.calls[1][0].body
    expect(secondCallBody.from).toBeUndefined()
    expect(secondCallBody.size).toBe(26)
    expect(secondCallBody.search_after).toEqual(['2026-12-01T00:00:24.000Z', 'log-25'])
    expect(page400.nextToken).toBeDefined()
  })

  it('rejects offset pagination on page 400 when from + (limit + 1) exceeds 10,000', async () => {
    const { adapter, search } = createAdapter()

    await expect(adapter.getOrganizationLogs('org-1', 400, 25, {})).rejects.toBeInstanceOf(BadRequestException)
    expect(search).not.toHaveBeenCalled()
  })

  it('keeps offset pagination without issuing a cursor while the next page still fits in 10,000 hits', async () => {
    const { adapter, search } = createAdapter()
    search.mockResolvedValueOnce({
      body: {
        hits: {
          total: { value: 10_000, relation: 'gte' },
          hits: makeHits(26),
        },
      },
    })

    const page398 = await adapter.getOrganizationLogs('org-1', 398, 25, {})
    expect(search).toHaveBeenCalledWith(
      expect.objectContaining({
        body: expect.objectContaining({ from: 9925, size: 26 }),
      }),
    )
    expect(page398.nextToken).toBeUndefined()
  })
})
