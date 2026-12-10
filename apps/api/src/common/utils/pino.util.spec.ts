/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { workerLogMixin } from './pino.util'

jest.mock('../../config/typed-config.service', () => ({ TypedConfigService: class {} }))

describe('workerLogMixin', () => {
  const original = { ...process.env }

  afterEach(() => {
    process.env = original
  })

  it('adds no field outside a cluster worker', () => {
    delete process.env.WORKER_INDEX
    expect(workerLogMixin()).toEqual({})
  })

  it('names a numeric worker index as a number', () => {
    process.env.WORKER_INDEX = '1'
    expect(workerLogMixin()).toEqual({ worker: 1 })
  })

  it('passes a non-numeric index through unchanged', () => {
    process.env.WORKER_INDEX = 'edge'
    expect(workerLogMixin()).toEqual({ worker: 'edge' })
  })
})
