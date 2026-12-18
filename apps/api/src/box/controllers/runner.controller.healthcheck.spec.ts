/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { RunnerHealthcheckDto, RunnerHealthcheckResponseDto } from '../dto/runner-health.dto'
import { RunnerController } from './runner.controller'
import { RunnerService } from '../services/runner.service'

describe('RunnerController healthcheck curated image handback', () => {
  const runnerId = 'runner-1'

  function makeController() {
    const runnerService = { updateRunnerHealth: jest.fn().mockResolvedValue(undefined) } as any
    const controller = new RunnerController(runnerService)
    return { controller, runnerService }
  }

  const healthcheck = (): RunnerHealthcheckDto => ({ ...({} as RunnerHealthcheckDto), appVersion: 'v0.0.0-dev' })

  afterEach(() => {
    delete process.env.BOXLITE_SYSTEM_NODE_IMAGE
    delete process.env.BOXLITE_SYSTEM_IMAGES
  })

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
      { nestedVirtualizationEnabled: undefined, capabilities: undefined },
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

  it('still records the healthcheck when the handback is built', async () => {
    const { controller, runnerService } = makeController()

    await controller.runnerHealthcheck({ runnerId } as any, healthcheck())

    expect(runnerService.updateRunnerHealth).toHaveBeenCalledTimes(1)
  })
})
