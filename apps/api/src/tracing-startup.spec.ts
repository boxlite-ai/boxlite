/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

describe('OpenTelemetry startup', () => {
  const originalEnabled = process.env.OTEL_ENABLED

  afterEach(() => {
    jest.dontMock('@opentelemetry/sdk-node')
    if (originalEnabled === undefined) delete process.env.OTEL_ENABLED
    else process.env.OTEL_ENABLED = originalEnabled
  })

  function loadTracing() {
    const start = jest.fn()
    jest.doMock('@opentelemetry/sdk-node', () => ({ NodeSDK: jest.fn(() => ({ start })) }))
    jest.isolateModules(() => require('./tracing'))
    return start
  }

  it('registers instrumentations while the tracing module is evaluated', () => {
    process.env.OTEL_ENABLED = 'true'

    expect(loadTracing()).toHaveBeenCalledTimes(1)
  })

  it('does not start the SDK when telemetry is disabled', () => {
    process.env.OTEL_ENABLED = 'false'

    expect(loadTracing()).not.toHaveBeenCalled()
  })
})
