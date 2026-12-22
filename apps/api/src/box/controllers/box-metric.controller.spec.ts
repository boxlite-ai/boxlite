// SPDX-License-Identifier: AGPL-3.0-only
import { BadRequestException } from '@nestjs/common'
import { BoxMetricController } from './box-metric.controller'
import { RunnerContext } from '../../common/interfaces/runner-context.interface'
import { In, Not } from 'typeorm'
import { BOX_WARM_POOL_UNASSIGNED_ORGANIZATION } from '../constants/box.constants'

describe('Box metric ownership', () => {
  const find = jest.fn()
  const api = new BoxMetricController({ find } as never)
  const runner = { runnerId: 'worker' } as RunnerContext
  const id = 'aB3cD4eF5gH6'
  const assignedAt = new Date('2026-12-21T12:00:00.000Z')

  beforeEach(() => {
    jest.resetAllMocks()
  })

  it('restricts the database lookup to the authenticated assignment, returns assignedAtMs, and excludes warm pool inventory', async () => {
    find.mockResolvedValue([{ id, organizationId: 'org', createdAt: assignedAt }])
    expect(await api.owners(runner, ['internal', id])).toEqual({
      [id]: { organizationId: 'org', assignedAtMs: assignedAt.getTime() },
    })
    expect(find).toHaveBeenCalledWith(
      expect.objectContaining({
        select: { id: true, organizationId: true, createdAt: true },
        where: { id: In([id]), runnerId: 'worker', organizationId: Not(BOX_WARM_POOL_UNASSIGNED_ORGANIZATION) },
      }),
    )
  })

  it('returns empty without querying the database when no public Box IDs are provided', async () => {
    expect(await api.owners(runner, ['internal-only'])).toEqual({})
    expect(find).not.toHaveBeenCalled()
  })

  it('rejects empty, oversized, malformed, or unauthenticated runner batches', async () => {
    await expect(api.owners({ runnerId: '' } as RunnerContext, [id])).rejects.toThrow(BadRequestException)
    await expect(api.owners(runner, [])).rejects.toThrow(BadRequestException)
    await expect(api.owners(runner, Array(129).fill(id))).rejects.toThrow(BadRequestException)
    await expect(api.owners(runner, ['x'.repeat(129)])).rejects.toThrow(BadRequestException)
    await expect(api.owners(runner, [{ id, organizationId: 'forged' }])).rejects.toThrow(BadRequestException)
    expect(find).not.toHaveBeenCalled()
  })
})
