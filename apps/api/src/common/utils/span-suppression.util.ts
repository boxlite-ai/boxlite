/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { context, createContextKey, type Attributes, type Context, type Link, type SpanKind } from '@opentelemetry/api'
import { SamplingDecision, type Sampler, type SamplingResult } from '@opentelemetry/sdk-trace-base'

export const SPAN_SUPPRESSION_KEY = createContextKey('boxlite_span_suppression')

export function withoutSpans<T>(fn: () => T): T {
  return context.with(context.active().setValue(SPAN_SUPPRESSION_KEY, true), fn)
}

// `requireParentSpan` in the pg/ioredis instrumentations only checks whether
// `trace.getSpan(context.active())` is undefined, so a non-recording parent
// span still produces exported child DB spans. The sampler is the single
// decision point that covers every span created under the marked context.
export class SpanSuppressingSampler implements Sampler {
  constructor(private readonly inner: Sampler) {}

  shouldSample(
    ctx: Context,
    traceId: string,
    spanName: string,
    spanKind: SpanKind,
    attributes: Attributes,
    links: Link[],
  ): SamplingResult {
    if (ctx.getValue(SPAN_SUPPRESSION_KEY) === true) return { decision: SamplingDecision.NOT_RECORD }
    return this.inner.shouldSample(ctx, traceId, spanName, spanKind, attributes, links)
  }

  toString(): string {
    return `SpanSuppressingSampler{${this.inner.toString()}}`
  }
}
