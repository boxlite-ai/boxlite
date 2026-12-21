/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { RunnerHealthcheckDto } from '../dto/runner-health.dto'
import { RunnerController } from './runner.controller'

// The handback catch renders the operator-env failure with
// `error instanceof Error ? error.message : String(error)`. The real
// supportedImages always throws Error instances, so the String fallback
// branch is exercised here with the constants module mocked to throw a bare
// value. babel-jest hoists the jest.mock call above the imports.
jest.mock('../constants/curated-images.constant', () => ({
  supportedImages: () => {
    throw 'config parser returned a non-Error'
  },
}))

describe('RunnerController healthcheck handback with a non-Error env failure', () => {
  it('degrades the handback to empty and still records the health', async () => {
    const updateRunnerHealth = jest.fn().mockResolvedValue(undefined)
    const controller = new RunnerController({ updateRunnerHealth } as any)
    const report = Object.assign(new RunnerHealthcheckDto(), { appVersion: 'dev' })

    const response = await controller.runnerHealthcheck({ runnerId: 'runner-1' } as any, report)

    expect(response.curatedImageRefs).toEqual([])
    expect(updateRunnerHealth).toHaveBeenCalledTimes(1)
  })
})
