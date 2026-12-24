/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { RunnerHealthcheckDto, RunnerHealthcheckResponseDto } from '../dto/runner-health.dto'
import { RunnerController } from './runner.controller'

// The handback reads the operator env on every answer, so the suite must be
// isolated from the host: variables a developer legitimately sets would flip
// the default-set assertion, and deleting them at the end alone would clobber
// the host's own values.
describe('RunnerController healthcheck curated image handback', () => {
  const runnerId = 'runner-1'
  const ENV_KEYS = [
    'BOXLITE_SYSTEM_BASE_IMAGE',
    'BOXLITE_SYSTEM_PYTHON_IMAGE',
    'BOXLITE_SYSTEM_NODE_IMAGE',
    'BOXLITE_SYSTEM_IMAGES',
  ]
  const saved: Record<string, string | undefined> = {}

  beforeEach(() => {
    for (const k of ENV_KEYS) {
      saved[k] = process.env[k]
      delete process.env[k]
    }
  })

  afterEach(() => {
    for (const k of ENV_KEYS) {
      if (saved[k] === undefined) delete process.env[k]
      else process.env[k] = saved[k]
    }
  })

  function makeController() {
    const runnerService = { updateRunnerHealth: jest.fn().mockResolvedValue(undefined) } as any
    const controller = new RunnerController(runnerService)
    return { controller, runnerService }
  }

  const healthcheck = (): RunnerHealthcheckDto => ({ ...({} as RunnerHealthcheckDto), appVersion: 'v0.0.0-dev' })

  it('hands back the effective curated refs with the defaults', async () => {
    const { controller, runnerService } = makeController()

    const response: RunnerHealthcheckResponseDto = await controller.runnerHealthcheck(
      { runnerId } as any,
      healthcheck(),
    )

    expect(response.curatedImageRefs).toContain('ghcr.io/boxlite-ai/boxlite-agent-node:v0.1.0')
    expect(response.curatedImageRefs).toContain('ghcr.io/boxlite-ai/boxlite-agent-base:v0.1.0')
    expect(response.curatedImageRefs).toContain('ghcr.io/boxlite-ai/boxlite-agent-python:v0.1.0')
    expect(runnerService.updateRunnerHealth).toHaveBeenCalledWith(
      runnerId,
      undefined,
      undefined,
      undefined,
      undefined,
      undefined,
      'v0.0.0-dev',
      undefined,
      {
        nestedVirtualizationEnabled: undefined,
        capabilities: undefined,
        cpuModel: undefined,
        cpuFingerprint: undefined,
      },
      undefined,
    )
  })

  it('forwards reported cpuModel and cpuFingerprint to health persistence', async () => {
    const { controller, runnerService } = makeController()
    const report = Object.assign(new RunnerHealthcheckDto(), {
      appVersion: 'v0.0.0-dev',
      cpuModel: 'Intel(R) Xeon(R) Platinum 8481C',
      cpuFingerprint: 'x86_64:intel:6-143-8:avx512f',
    })

    await controller.runnerHealthcheck({ runnerId } as any, report)

    expect(runnerService.updateRunnerHealth).toHaveBeenCalledWith(
      runnerId,
      undefined,
      undefined,
      undefined,
      undefined,
      undefined,
      'v0.0.0-dev',
      undefined,
      {
        nestedVirtualizationEnabled: undefined,
        capabilities: undefined,
        cpuModel: 'Intel(R) Xeon(R) Platinum 8481C',
        cpuFingerprint: 'x86_64:intel:6-143-8:avx512f',
      },
      undefined,
    )
  })

  it('honours the operator env overrides, including added images', async () => {
    process.env.BOXLITE_SYSTEM_NODE_IMAGE = 'ghcr.io/boxlite-ai/boxlite-agent-node:v9.9.9'
    process.env.BOXLITE_SYSTEM_IMAGES = 'tools=ghcr.io/acme/tools:v3'
    const { controller } = makeController()

    const response = await controller.runnerHealthcheck({ runnerId } as any, healthcheck())

    expect(response.curatedImageRefs).toContain('ghcr.io/boxlite-ai/boxlite-agent-node:v9.9.9')
    expect(response.curatedImageRefs).toContain('ghcr.io/acme/tools:v3')
    expect(response.curatedImageRefs).not.toContain('ghcr.io/boxlite-ai/boxlite-agent-node:v0.1.0')
  })

  // A malformed operator env fails box creation loudly at its own boundary;
  // the healthcheck endpoint records the health either way and must keep its
  // availability contract, so the handback degrades to empty instead of 500.
  it('degrades the handback to empty when the operator env is malformed', async () => {
    process.env.BOXLITE_SYSTEM_IMAGES = 'tools='
    const { controller, runnerService } = makeController()

    const response = await controller.runnerHealthcheck({ runnerId } as any, healthcheck())

    expect(response.curatedImageRefs).toEqual([])
    expect(runnerService.updateRunnerHealth).toHaveBeenCalledTimes(1)
  })
})
