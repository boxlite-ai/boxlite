/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { context, SpanKind, trace } from '@opentelemetry/api'
import { AsyncLocalStorageContextManager } from '@opentelemetry/context-async-hooks'
import {
  AlwaysOnSampler,
  BasicTracerProvider,
  InMemorySpanExporter,
  SamplingDecision,
  SimpleSpanProcessor,
} from '@opentelemetry/sdk-trace-base'
import { SPAN_SUPPRESSION_KEY, SpanSuppressingSampler, withoutSpans } from './span-suppression.util'

const spanExporter = new InMemorySpanExporter()
const tracerProvider = new BasicTracerProvider({
  sampler: new SpanSuppressingSampler(new AlwaysOnSampler()),
  spanProcessors: [new SimpleSpanProcessor(spanExporter)],
})
const tracer = tracerProvider.getTracer('span-suppression.spec')

function exportedNames(): string[] {
  return spanExporter.getFinishedSpans().map((span) => span.name)
}

describe('withoutSpans', () => {
  beforeAll(() => {
    context.setGlobalContextManager(new AsyncLocalStorageContextManager().enable())
    trace.setGlobalTracerProvider(tracerProvider)
  })
  beforeEach(() => spanExporter.reset())

  it('drops spans started inside the callback, across await points and nested active spans', async () => {
    const result = await withoutSpans(async () => {
      tracer.startSpan('ci.reconcile').end()
      await new Promise((resolve) => setImmediate(resolve))
      tracer.startSpan('ci.reconcile.afterAwait').end()
      await new Promise((resolve) => setTimeout(resolve, 0))
      tracer.startSpan('ci.reconcile.afterTimer').end()
      await tracer.startActiveSpan('ci.reconcile.active', async (span) => {
        tracer.startSpan('ci.reconcile.child').end()
        span.end()
      })
      return 'done'
    })

    expect(result).toBe('done')
    expect(exportedNames()).toEqual([])
  })

  it('keeps spans started outside the callback', () => {
    tracer.startSpan('http.request').end()

    expect(exportedNames()).toEqual(['http.request'])
  })

  it('drops postgresql child spans even when a parent span satisfies requireParentSpan', () => {
    withoutSpans(() => {
      tracer.startActiveSpan('db.transaction', (parent) => {
        expect(trace.getSpan(context.active())).toBe(parent)
        tracer.startSpan('pg.query', { attributes: { 'db.system': 'postgresql' } }).end()
        parent.end()
      })
    })

    expect(exportedNames()).toEqual([])
  })

  it('does not leak the marker once the callback has returned', async () => {
    await withoutSpans(async () => {
      tracer.startSpan('ci.reconcile').end()
    })
    tracer.startSpan('http.request.after').end()

    expect(exportedNames()).toEqual(['http.request.after'])
  })

  it('passes the callback result and thrown errors through unchanged', () => {
    expect(withoutSpans(() => 42)).toBe(42)
    expect(() =>
      withoutSpans(() => {
        throw new Error('boom')
      }),
    ).toThrow('boom')
  })
})

describe('SpanSuppressingSampler', () => {
  it('returns NOT_RECORD when the suppression marker is set on the context', () => {
    const suppressed = context.active().setValue(SPAN_SUPPRESSION_KEY, true)
    const sampler = new SpanSuppressingSampler(new AlwaysOnSampler())

    expect(sampler.shouldSample(suppressed, '', '', SpanKind.INTERNAL, {}, [])).toEqual({
      decision: SamplingDecision.NOT_RECORD,
    })
  })

  it('delegates to the inner sampler when the marker is absent', () => {
    const inner = {
      shouldSample: jest.fn(() => ({ decision: SamplingDecision.RECORD_AND_SAMPLED })),
      toString: () => 'Inner',
    }
    const sampler = new SpanSuppressingSampler(inner as any)
    const attributes = { 'db.system': 'postgresql' }

    expect(sampler.shouldSample(context.active(), 'trace', 'pg.query', SpanKind.CLIENT, attributes, [])).toEqual({
      decision: SamplingDecision.RECORD_AND_SAMPLED,
    })
    expect(inner.shouldSample).toHaveBeenCalledWith(
      context.active(),
      'trace',
      'pg.query',
      SpanKind.CLIENT,
      attributes,
      [],
    )
  })

  it('describes itself using the inner sampler', () => {
    expect(new SpanSuppressingSampler(new AlwaysOnSampler()).toString()).toContain('AlwaysOnSampler')
  })
})
