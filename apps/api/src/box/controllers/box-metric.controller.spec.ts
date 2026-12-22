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
  beforeEach(() => {
    jest.resetAllMocks()
  })
  it('restricts the database lookup to the authenticated assignment and excludes warm pool inventory', async () => {
    find.mockResolvedValue([{ id, organizationId: 'org' }])
    expect(await api.owners(runner, ['internal', id])).toEqual({ [id]: 'org' })
    expect(find).toHaveBeenCalledWith(
      expect.objectContaining({
        where: { id: In([id]), runnerId: 'worker', organizationId: Not(BOX_WARM_POOL_UNASSIGNED_ORGANIZATION) },
      }),
    )
    await expect(api.owners(runner, Array(129).fill(id))).rejects.toThrow(BadRequestException)
    await expect(api.owners(runner, [{ id, organizationId: 'forged' }])).rejects.toThrow(BadRequestException)
  })
})
