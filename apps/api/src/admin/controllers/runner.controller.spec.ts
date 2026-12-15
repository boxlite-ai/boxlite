/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Reflector } from '@nestjs/core'
import { SystemActionGuard } from '../../auth/system-action.guard'
import { SystemRole } from '../../user/enums/system-role.enum'
import { validate } from 'class-validator'
import { UpdateDrainDto } from '../dto/runner-drain.dto'
import { AdminRunnerController } from './runner.controller'

jest.mock('uuid', () => ({
  v4: jest.fn(() => 'uuid-test'),
  validate: jest.fn(() => true),
}))

describe('AdminRunnerController', () => {
  function buildController() {
    const runnerService = {
      updateDrainingStatus: jest.fn(),
      drainStatus: jest.fn(),
      findOneFullOrFail: jest.fn().mockResolvedValue({
        id: 'runner-1',
        state: 'ready',
        apiKey: 'runner-secret-key',
      }),
      findAllFull: jest.fn().mockResolvedValue([
        {
          id: 'runner-1',
          state: 'ready',
          apiKey: 'runner-secret-key',
        },
      ]),
      findAllByRegionFull: jest.fn().mockResolvedValue([
        {
          id: 'runner-1',
          state: 'ready',
          apiKey: 'runner-secret-key',
        },
      ]),
    }
    const regionService = {
      findOne: jest.fn(),
    }

    return {
      runnerService,
      controller: new AdminRunnerController(runnerService as any, regionService as any),
    }
  }

  it.each(['updateDrain', 'drainStatus'] as const)('restricts %s to system admins', async (method) => {
    const guard = new SystemActionGuard(new Reflector())
    for (const role of [SystemRole.ADMIN, SystemRole.USER]) {
      const context = {
        getHandler: () => AdminRunnerController.prototype[method],
        getClass: () => AdminRunnerController,
        switchToHttp: () => ({ getRequest: () => ({ user: { role } }) }),
      }
      expect(await guard.canActivate(context as any)).toBe(role === SystemRole.ADMIN)
    }
  })

  it.each([true, false, 'false', null, undefined])('validates the drain switch %p', async (draining) => {
    const errors = await validate(Object.assign(new UpdateDrainDto(), { draining }))
    expect(errors.length === 0).toBe(typeof draining === 'boolean')
  })

  it('cancels and queries the drain for the requested runner', async () => {
    const { controller, runnerService } = buildController()
    runnerService.drainStatus.mockResolvedValue({ draining: false, boxes: [] })
    await controller.updateDrain('runner-1', { draining: false })
    expect(runnerService.updateDrainingStatus).toHaveBeenCalledWith('runner-1', false)
    await expect(controller.drainStatus('runner-1')).resolves.toEqual({ draining: false, boxes: [] })
    expect(runnerService.drainStatus).toHaveBeenCalledWith('runner-1')
  })

  it('redacts runner api keys from list and detail responses', async () => {
    const { controller } = buildController()

    const detail = await controller.getRunnerById('00000000-0000-4000-8000-000000000000')
    const list = await controller.findAll()
    const regionalList = await controller.findAll('us')

    expect(detail).not.toHaveProperty('apiKey')
    expect(list[0]).not.toHaveProperty('apiKey')
    expect(regionalList[0]).not.toHaveProperty('apiKey')
    expect(JSON.stringify({ detail, list, regionalList })).not.toContain('runner-secret-key')
  })
})
