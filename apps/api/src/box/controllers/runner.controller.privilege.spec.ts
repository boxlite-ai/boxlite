/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { RunnerController } from './runner.controller'
import { RunnerHealthcheckDto } from '../dto/runner-health.dto'
import { UnauthorizedException } from '@nestjs/common'

describe('RunnerController privilege heartbeat', () => {
  it.each([undefined, false, true])(
    'forwards reported privilege support %s to health persistence',
    async (supportsPrivileged) => {
      const updateRunnerHealth = jest.fn().mockResolvedValue(undefined)
      // Built through the constructor so the class-field logger exists: the
      // healthcheck handback's catch block logs through it on a malformed
      // operator env, and an uninitialized field would crash the test there.
      const controller = new RunnerController({ updateRunnerHealth } as any)
      const report = Object.assign(new RunnerHealthcheckDto(), { appVersion: 'dev', supportsPrivileged })

      await controller.runnerHealthcheck({ runnerId: 'runner-1' } as any, report)

      expect(updateRunnerHealth).toHaveBeenCalledWith(
        'runner-1',
        undefined,
        undefined,
        undefined,
        undefined,
        undefined,
        'dev',
        supportsPrivileged,
        { nestedVirtualizationEnabled: undefined, cpuModel: undefined, cpuFingerprint: undefined },
        null,
      )
    },
  )

  it('forwards a reported data disk identity unchanged', async () => {
    const updateRunnerHealth = jest.fn().mockResolvedValue(undefined)
    const controller = new RunnerController({ updateRunnerHealth } as any)
    const identity = { provider: 'gcp', project: 'p', zone: 'z', diskName: 'disk-1' }
    const report = Object.assign(new RunnerHealthcheckDto(), { appVersion: 'dev', dataDiskRef: identity })

    await controller.runnerHealthcheck({ runnerId: 'runner-1' } as any, report)

    expect(updateRunnerHealth.mock.calls[0][9]).toEqual(identity)
  })

  it('forwards reported capabilities to health persistence', async () => {
    const updateRunnerHealth = jest.fn().mockResolvedValue(undefined)
    const controller = new RunnerController({ updateRunnerHealth } as any)
    const report = Object.assign(new RunnerHealthcheckDto(), { appVersion: 'dev', capabilities: ['filestore'] })

    await controller.runnerHealthcheck({ runnerId: 'runner-1' } as any, report)

    expect(updateRunnerHealth).toHaveBeenCalledWith(
      'runner-1',
      undefined,
      undefined,
      undefined,
      undefined,
      undefined,
      'dev',
      undefined,
      {
        nestedVirtualizationEnabled: undefined,
        capabilities: ['filestore'],
        cpuModel: undefined,
        cpuFingerprint: undefined,
      },
      null,
    )
  })
})

describe('RunnerController authenticated identity', () => {
  const stored = { id: 'runner-1', apiKey: 'svc_current', region: 'region-1' }

  function identityHarness() {
    const findOneFullUncachedOrFail = jest.fn().mockResolvedValue(stored)
    const controller = new RunnerController({ findOneFullUncachedOrFail } as any)
    return { controller, findOneFullUncachedOrFail }
  }

  it('reads the stored row uncached and returns it to the key that authenticated', async () => {
    const { controller, findOneFullUncachedOrFail } = identityHarness()

    await expect(
      controller.getInfoForAuthenticatedRunner({ runnerId: 'runner-1', runner: { apiKey: 'svc_current' } } as any),
    ).resolves.toBe(stored)
    expect(findOneFullUncachedOrFail).toHaveBeenCalledWith('runner-1')
  })

  it('rejects a key rotated in place instead of handing the replacement to the old key', async () => {
    const { controller } = identityHarness()

    await expect(
      controller.getInfoForAuthenticatedRunner({ runnerId: 'runner-1', runner: { apiKey: 'svc_previous' } } as any),
    ).rejects.toBeInstanceOf(UnauthorizedException)
  })
})
