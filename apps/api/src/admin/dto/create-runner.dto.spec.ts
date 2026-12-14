/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { validate } from 'class-validator'
import { AdminCreateRunnerDto } from './create-runner.dto'

describe('AdminCreateRunnerDto', () => {
  function instance(overrides: Record<string, unknown> = {}) {
    return Object.assign(new AdminCreateRunnerDto(), {
      regionId: 'us',
      name: 'runner-1',
      apiKey: 'runner-key',
      apiVersion: '2',
      ...overrides,
    })
  }

  it('accepts a fully populated runner registration', async () => {
    await expect(validate(instance())).resolves.toHaveLength(0)
  })

  it.each([[undefined], [null], ['']])('rejects %j as the runner api key', async (apiKey) => {
    const errors = await validate(instance({ apiKey }))
    expect(errors.find((error) => error.property === 'apiKey')?.constraints).toHaveProperty('isNotEmpty')
  })

  it.each([['   '], ['runner key']])('rejects whitespace-containing api key %j', async (apiKey) => {
    const errors = await validate(instance({ apiKey }))
    expect(errors.find((error) => error.property === 'apiKey')?.constraints).toHaveProperty('matches')
  })

  it('passes an empty api key through isNotEmpty with the message surfaced to admins', async () => {
    const errors = await validate(instance({ apiKey: '' }))
    expect(errors.find((error) => error.property === 'apiKey')?.constraints?.isNotEmpty).toBe(
      'apiKey should not be empty',
    )
  })
})
