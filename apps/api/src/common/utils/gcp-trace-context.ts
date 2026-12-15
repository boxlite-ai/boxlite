/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { TraceFlags, trace, type Context, type TextMapGetter, type TextMapPropagator } from '@opentelemetry/api'

const HEADER = 'x-cloud-trace-context'
const MAX_SPAN_ID = 0xffffffffffffffffn

export class GcpTraceContextExtractor implements TextMapPropagator {
  inject(): void {}

  extract(context: Context, carrier: unknown, getter: TextMapGetter): Context {
    const value = getter.get(carrier, HEADER)
    const header = Array.isArray(value) ? value[0] : value
    if (!header) return context

    const [identity, ...options] = header.split(';')
    const [traceId, decimalSpanId] = identity.split('/')
    if (!/^[0-9a-f]{32}$/.test(traceId) || /^0{32}$/.test(traceId) || !/^[1-9][0-9]*$/.test(decimalSpanId)) {
      return context
    }

    try {
      const spanId = BigInt(decimalSpanId)
      if (spanId > MAX_SPAN_ID) return context
      return trace.setSpan(
        context,
        trace.wrapSpanContext({
          traceId,
          spanId: spanId.toString(16).padStart(16, '0'),
          traceFlags: options.includes('o=1') ? TraceFlags.SAMPLED : TraceFlags.NONE,
          isRemote: true,
        }),
      )
    } catch {
      return context
    }
  }

  fields(): string[] {
    return [HEADER]
  }
}
