/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { context, SpanKind, trace } from '@opentelemetry/api'
import { AsyncLocalStorageContextManager } from '@opentelemetry/context-async-hooks'
import { HttpInstrumentation } from '@opentelemetry/instrumentation-http'
import { BasicTracerProvider, InMemorySpanExporter, SimpleSpanProcessor } from '@opentelemetry/sdk-trace-base'
import { EventEmitter } from 'node:events'
import { collectAttach } from './mcp-attach'

let outgoing: ((url: string, callback: () => void) => any) | undefined

jest.mock('ws', () => ({
  __esModule: true,
  default: class extends EventEmitter {
    onmessage?: unknown
    onerror?: () => void
    onclose?: () => void

    constructor(url: string) {
      super()
      const request = outgoing?.(url, () => undefined)
      request?.end()
      request?.emit('close')
      queueMicrotask(() => this.onclose?.())
    }

    close(): void {}
  },
}))

describe('collectAttach telemetry', () => {
  const exporter = new InMemorySpanExporter()
  const provider = new BasicTracerProvider({ spanProcessors: [new SimpleSpanProcessor(exporter)] })

  beforeAll(() => {
    context.setGlobalContextManager(new AsyncLocalStorageContextManager().enable())
    trace.setGlobalTracerProvider(provider)
    const instrumentation = new HttpInstrumentation({ requireParentforOutgoingSpans: true })
    instrumentation.setTracerProvider(provider)
    const transport = () => {
      const request = Object.assign(new EventEmitter(), { end: jest.fn(), getHeader: jest.fn(), aborted: false })
      return request
    }
    outgoing = (instrumentation as any)._outgoingRequestFunction('http', transport)
  })

  afterAll(async () => {
    await provider.shutdown()
    trace.disable()
    context.disable()
  })

  it('does not export a ticket after URL normalization', async () => {
    const parent = trace.getTracer('test').startSpan('collect.attach')
    await context.with(trace.setSpan(context.active(), parent), () =>
      collectAttach(
        'ws://runner.local/api/v1/boxes/box-1/executions/../attach?stdin=0&ticket=value-marker',
        'exec-1',
        100,
      ),
    )
    parent.end()

    expect(exporter.getFinishedSpans().filter((span) => span.kind === SpanKind.CLIENT)).toHaveLength(0)
    expect(
      JSON.stringify(exporter.getFinishedSpans().map((span) => ({ attributes: span.attributes, events: span.events }))),
    ).not.toContain('value-marker')
  })
})
