/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { ExecutionContext, INestApplication, ValidationPipe } from '@nestjs/common'
import { Test } from '@nestjs/testing'
import axios from 'axios'
import { CombinedAuthGuard } from '../../auth/combined-auth.guard'
import { AuthenticatedRateLimitGuard } from '../../common/guards/authenticated-rate-limit.guard'
import { RunnerService } from '../services/runner.service'
import { RunnerController } from './runner.controller'

// The direct-call spec pins the controller logic but bypasses the HTTP
// pipeline, so it cannot see what the wire actually answers. This suite
// exists to pin that: the real pipeline answers 200 — not Nest's POST default
// 201, which the endpoint answered before @HttpCode was pinned — and carries
// the curated handback in the response body. Auth is replaced at the
// boundary; everything between the socket and the controller stays real.
describe('POST /runners/healthcheck over HTTP', () => {
  const ENV_KEYS = [
    'BOXLITE_SYSTEM_BASE_IMAGE',
    'BOXLITE_SYSTEM_PYTHON_IMAGE',
    'BOXLITE_SYSTEM_NODE_IMAGE',
    'BOXLITE_SYSTEM_IMAGES',
  ]
  const saved: Record<string, string | undefined> = {}
  const updateRunnerHealth = jest.fn().mockResolvedValue(undefined)
  let app: INestApplication
  let url: string

  beforeAll(async () => {
    const module = await Test.createTestingModule({
      controllers: [RunnerController],
      providers: [{ provide: RunnerService, useValue: { updateRunnerHealth } }],
    })
      .overrideGuard(CombinedAuthGuard)
      .useValue({
        // The healthcheck route has no method-level guard of its own: the
        // api-key strategy inside the real CombinedAuthGuard is what puts
        // the runner context on the request, so this stand-in writes the
        // same request.user shape.
        canActivate: (context: ExecutionContext) => {
          context.switchToHttp().getRequest().user = { runnerId: 'runner-1' } as never
          return true
        },
      })
      .overrideGuard(AuthenticatedRateLimitGuard)
      .useValue({ canActivate: () => true })
      .compile()
    app = module.createNestApplication()
    app.useGlobalPipes(new ValidationPipe({ transform: true }))
    await app.listen(0, '127.0.0.1')
    url = await app.getUrl()
  })

  beforeEach(() => {
    updateRunnerHealth.mockClear()
    // The handback reads the operator env on every answer, so the suite must
    // be isolated from the host: variables a developer legitimately sets
    // would flip the default-set assertion (same keys as the direct-call
    // spec), and deleting them at the end alone would clobber the host's own
    // values.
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

  afterAll(async () => {
    await app?.close()
  })

  it('answers 200 with the curated handback and records the health', async () => {
    const response = await axios.post(`${url}/runners/healthcheck`, { appVersion: 'test' })

    expect(response.status).toBe(200)
    expect(response.data.curatedImageRefs).toEqual(
      expect.arrayContaining([
        'ghcr.io/boxlite-ai/boxlite-agent-base:v0.1.0',
        'ghcr.io/boxlite-ai/boxlite-agent-python:v0.1.0',
        'ghcr.io/boxlite-ai/boxlite-agent-node:v0.1.0',
      ]),
    )
    expect(updateRunnerHealth).toHaveBeenCalledTimes(1)
    expect(updateRunnerHealth.mock.calls[0][0]).toBe('runner-1')
    expect(updateRunnerHealth.mock.calls[0][6]).toBe('test')
  })

  it('rejects a body without the required app version', async () => {
    await expect(axios.post(`${url}/runners/healthcheck`, {})).rejects.toMatchObject({
      response: { status: 400 },
    })
    expect(updateRunnerHealth).not.toHaveBeenCalled()
  })
})
