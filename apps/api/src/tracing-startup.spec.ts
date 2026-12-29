/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { context, SpanKind } from '@opentelemetry/api'
import { SamplingDecision } from '@opentelemetry/sdk-trace-base'
import type { NodeSDKConfiguration } from '@opentelemetry/sdk-node'

describe('OpenTelemetry startup', () => {
  const originalEnabled = process.env.OTEL_ENABLED

  afterEach(() => {
    jest.dontMock('@opentelemetry/sdk-node')
    if (originalEnabled === undefined) delete process.env.OTEL_ENABLED
    else process.env.OTEL_ENABLED = originalEnabled
  })

  function loadTracing() {
    const start = jest.fn()
    const nodeSdk = jest.fn<{ start: typeof start }, [NodeSDKConfiguration]>(() => ({ start }))
    let util: typeof import('./common/utils/span-suppression.util') | undefined
    jest.doMock('@opentelemetry/sdk-node', () => ({ NodeSDK: nodeSdk }))
    // `isolateModules` returns the jest object, so the util is captured inside the
    // callback, from the isolated registry whose key the production sampler reads.
    jest.isolateModules(() => {
      require('./tracing')
      util = require('./common/utils/span-suppression.util')
    })
    if (!util) throw new Error('span suppression util was not loaded')
    return { start, nodeSdk, util }
  }

  it('registers instrumentations while the tracing module is evaluated', () => {
    process.env.OTEL_ENABLED = 'true'

    expect(loadTracing().start).toHaveBeenCalledTimes(1)
  })

  it('does not start the SDK when telemetry is disabled', () => {
    process.env.OTEL_ENABLED = 'false'

    expect(loadTracing().start).not.toHaveBeenCalled()
  })

  it('configures the SDK with a sampler that drops spans inside the suppression marker', () => {
    process.env.OTEL_ENABLED = 'true'

    const { nodeSdk, util } = loadTracing()
    const sampler = nodeSdk.mock.calls[0][0].sampler
    const marked = context.active().setValue(util.SPAN_SUPPRESSION_KEY, true)

    expect(sampler.shouldSample(marked, '', 'ci.reconcile', SpanKind.INTERNAL, {}, []).decision).toBe(
      SamplingDecision.NOT_RECORD,
    )
    expect(sampler.shouldSample(context.active(), '', 'http.request', SpanKind.SERVER, {}, []).decision).toBe(
      SamplingDecision.RECORD_AND_SAMPLED,
    )
    expect(sampler.toString()).toContain('SpanSuppressingSampler{AlwaysOnSampler}')
  })
})
