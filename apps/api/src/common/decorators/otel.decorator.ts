/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import {
  trace,
  context,
  metrics,
  SpanStatusCode,
  SpanKind,
  ROOT_CONTEXT,
  propagation,
  Histogram,
  Attributes,
  Context as TelemetryContext,
} from '@opentelemetry/api'
import { applyDecorators } from '@nestjs/common'
import { performance } from 'node:perf_hooks'
import {
  classifyHttpOutcome,
  extractRequestId,
  getRequestExecMode,
  isExecReplay,
  recordHttpRequestCompleted,
  resolveHttpOperation,
  type ExecMode,
  type HttpOperation,
} from '../utils/http-telemetry.util'
import { requestTiming } from '../utils/request-timing.util'

type ResponseInstrumentationResponse = {
  once(event: string, listener: (...args: any[]) => void): unknown
  off(event: string, listener: (...args: any[]) => void): unknown
  writableFinished: boolean
  headersSent: boolean
  destroyed: boolean
  closed: boolean
  statusCode: number
}

// Lazy initialization to ensure SDK is started before getting tracer/meter
const getTracer = () => trace.getTracer('')
const getMeter = () => metrics.getMeter('')

const executionHistograms = new Map<string, Histogram>()

export const HTTP_DURATION_BUCKETS_SECONDS: number[] = [
  0.005, 0.01, 0.025, 0.05, 0.075, 0.1, 0.25, 0.5, 0.75, 1, 2.5, 5, 7.5, 10, 30, 60, 120, 300,
]
export const STAGE_DURATION_BUCKETS_MS: number[] = HTTP_DURATION_BUCKETS_SECONDS.map((s) => s * 1000)

/**
 * Configuration options for span instrumentation
 */
export interface SpanConfig {
  /**
   * Custom name for the span. If not provided, uses `ClassName.methodName` format
   */
  name?: string
  /**
   * Additional attributes to attach to the span
   */
  attributes?: Record<string, string>
  /**
   * Include exception messages and stack traces on failed spans (default: true)
   */
  recordErrorDetails?: boolean
}

/**
 * Configuration options for metric instrumentation
 */
export interface MetricConfig {
  /**
   * Custom name for the metric. If not provided, uses `ClassName.methodName` format
   */
  name?: string
  /**
   * Description for the metrics being collected
   */
  description?: string
  /**
   * Additional labels to attach to the metrics
   */
  labels?: Record<string, string>
}

/**
 * Configuration options for the combined instrumentation decorator
 */
export interface InstrumentationConfig {
  /**
   * Custom name for the span and metric. If not provided, uses `ClassName.methodName` format
   */
  name?: string
  /**
   * Description for the metrics being collected
   */
  description?: string
  /**
   * Additional labels/attributes to attach to spans and metrics
   */
  labels?: Record<string, string>
  /**
   * Enable trace collection (default: true)
   */
  enableTraces?: boolean
  /**
   * Enable metrics collection (default: true)
   */
  enableMetrics?: boolean
  /**
   * Include exception messages and stack traces on failed spans (default: true)
   */
  recordErrorDetails?: boolean
}

/**
 * Converts a string to snake_case for Prometheus-friendly metric names
 */
function toSnakeCase(str: string): string {
  return str
    .replace(/([A-Z])/g, '_$1')
    .toLowerCase()
    .replace(/^_/, '')
    .replace(/\./g, '_')
}

/**
 * Decorator for instrumenting methods with OpenTelemetry spans (traces only)
 *
 * @param config - Configuration object or string name for the span
 *
 */
export function WithSpan(config?: string | SpanConfig) {
  return (target: object, propertyKey: string | symbol, descriptor: PropertyDescriptor) => {
    const originalMethod = descriptor.value
    const methodName = String(propertyKey)

    descriptor.value = async function (...args: any[]) {
      const cfg: SpanConfig = typeof config === 'string' ? { name: config } : config || {}
      const { name, attributes = {}, recordErrorDetails = true } = cfg

      const spanName = name || `${target.constructor.name}.${methodName}`

      const allAttributes = {
        component: target.constructor.name,
        method: methodName,
        ...attributes,
      }

      const span = getTracer().startSpan(
        spanName,
        {
          attributes: allAttributes,
        },
        context.active(),
      )

      return context.with(trace.setSpan(context.active(), span), async () => {
        try {
          const result = await originalMethod.apply(this, args)
          span.setStatus({ code: SpanStatusCode.OK })
          return result
        } catch (error) {
          if (recordErrorDetails) {
            span.setStatus({
              code: SpanStatusCode.ERROR,
              message: error instanceof Error ? error.message : String(error),
            })
            span.recordException(error instanceof Error ? error : new Error(String(error)))
          } else {
            span.setStatus({ code: SpanStatusCode.ERROR })
          }
          throw error
        } finally {
          span.end()
        }
      })
    }
  }
}

/**
 * Decorator for instrumenting methods with OpenTelemetry metrics (metrics only)
 *
 * Collects two metrics:
 * - Counter: `{name}_executions` - tracks number of executions with status (success/error)
 * - Histogram: `{name}_duration` - tracks execution duration in milliseconds
 *
 * @param config - Configuration object or string name for the metric
 *
 */
export function WithMetric(config?: string | MetricConfig) {
  return (target: object, propertyKey: string | symbol, descriptor: PropertyDescriptor) => {
    const originalMethod = descriptor.value
    const methodName = String(propertyKey)

    descriptor.value = async function (...args: any[]) {
      const cfg: MetricConfig = typeof config === 'string' ? { name: config } : config || {}
      const { name, description, labels = {} } = cfg

      const metricName = toSnakeCase(name || `${target.constructor.name}.${methodName}`)
      const allLabels = {
        component: target.constructor.name,
        method: methodName,
        ...labels,
      }

      // Get or create histogram for this method
      if (!executionHistograms.has(metricName)) {
        executionHistograms.set(
          metricName,
          getMeter().createHistogram(`${metricName}_duration`, {
            description: description || `Duration of executions for ${metricName}`,
            unit: 'ms',
            advice: { explicitBucketBoundaries: STAGE_DURATION_BUCKETS_MS },
          }),
        )
      }
      const histogram = executionHistograms.get(metricName)
      if (!histogram) {
        throw new Error(`Histogram not found for metric: ${metricName}`)
      }

      const startTime = performance.now()

      let status: 'success' | 'error' = 'success'
      try {
        const result = await originalMethod.apply(this, args)
        return result
      } catch (error) {
        status = 'error'
        throw error
      } finally {
        const duration = performance.now() - startTime
        histogram.record(duration, { ...allLabels, status })
      }
    }
  }
}

/**
 * Decorator for instrumenting methods with both OpenTelemetry traces and metrics
 *
 * This decorator composes @WithSpan and @WithMetric to provide both trace and metric collection.
 * You can selectively enable/disable traces or metrics using the config options.
 *
 * @param config - Configuration object or string name for the instrumentation
 */
export function WithInstrumentation(config?: string | InstrumentationConfig): MethodDecorator {
  const cfg: InstrumentationConfig = typeof config === 'string' ? { name: config } : config || {}
  const { enableTraces = true, enableMetrics = true, name, description, labels, recordErrorDetails } = cfg

  const decorators: MethodDecorator[] = []

  if (enableTraces) {
    decorators.push(WithSpan({ name, attributes: labels, recordErrorDetails }))
  }

  if (enableMetrics) {
    decorators.push(WithMetric({ name, description, labels }))
  }

  return applyDecorators(...decorators)
}

export type TimedOperation = {
  ctx: TelemetryContext
  setAttributes: (attributes: Attributes) => void
  finish: (status?: 'success' | 'error' | 'timeout', error?: unknown, attributes?: Attributes) => void
}

export function startTimedOperation(
  name: string,
  attributes: Attributes = {},
  metricAttributes: Record<string, string> = {},
  parent: TelemetryContext = context.active(),
  emitMetric = true,
  kind = SpanKind.INTERNAL,
): TimedOperation {
  return startOperation(name, attributes, metricAttributes, parent, emitMetric, false, kind)
}

export function startTimedEvent(
  name: string,
  attributes: Attributes = {},
  metricAttributes: Record<string, string> = {},
  parent: TelemetryContext = context.active(),
  emitMetric = true,
): TimedOperation {
  return startOperation(name, attributes, metricAttributes, parent, emitMetric, true, SpanKind.INTERNAL)
}

export async function runTimedOperation<T>(
  name: string,
  attributes: Record<string, string>,
  fn: () => Promise<T>,
): Promise<T> {
  const operation = startTimedOperation(name, attributes, attributes)
  try {
    const result = await context.with(operation.ctx, fn)
    operation.finish('success')
    return result
  } catch (error) {
    operation.finish('error', error)
    throw error
  }
}

function startOperation(
  name: string,
  attributes: Attributes,
  metricAttributes: Record<string, string>,
  parent: TelemetryContext,
  emitMetric: boolean,
  asEvent: boolean,
  kind: SpanKind,
): TimedOperation {
  const metricName = toSnakeCase(name)
  let histogram = emitMetric ? executionHistograms.get(metricName) : undefined
  if (emitMetric && !histogram) {
    histogram = getMeter().createHistogram(`${metricName}_duration`, {
      unit: 'ms',
      advice: { explicitBucketBoundaries: STAGE_DURATION_BUCKETS_MS },
    })
    executionHistograms.set(metricName, histogram)
  }
  const span = asEvent ? undefined : getTracer().startSpan(name, { attributes, kind }, parent)
  const eventAttributes = { ...attributes }
  const startedAt = performance.now()
  let finished = false

  return {
    ctx: span ? trace.setSpan(parent, span) : parent,
    setAttributes: (attributes) => {
      if (span) span.setAttributes(attributes)
      else Object.assign(eventAttributes, attributes)
    },
    finish: (status = 'success', error, attributes = {}) => {
      if (finished) return
      finished = true
      const duration = performance.now() - startedAt
      if (span) {
        span.setAttributes(attributes)
        if (status === 'success') {
          span.setStatus({ code: SpanStatusCode.OK })
        } else {
          span.setStatus({
            code: SpanStatusCode.ERROR,
            message: error instanceof Error ? error.message : error === undefined ? status : String(error),
          })
          if (error !== undefined) span.recordException(error instanceof Error ? error : new Error(String(error)))
        }
        span.end()
      } else {
        trace.getSpan(parent)?.addEvent(name, {
          ...eventAttributes,
          ...attributes,
          status,
          duration_ms: duration,
          ...(error !== undefined
            ? {
                'exception.type': error instanceof Error ? error.constructor.name : typeof error,
                'exception.message': error instanceof Error ? error.message : String(error),
              }
            : {}),
        })
      }
      histogram?.record(duration, { ...metricAttributes, status })
    },
  }
}

type RequestInstrumentationRequest = {
  headers: Record<string, string | string[] | undefined>
  method?: string
  url?: string
  originalUrl?: string
  httpVersion?: string
  baseUrl?: string
  route?: { path?: unknown }
  socket?: { encrypted?: boolean }
}

let serverRequestHistogram: Histogram | undefined
let serverPreRouteHistogram: Histogram | undefined

function getServerRequestHistogram(): Histogram {
  return (serverRequestHistogram ??= getMeter().createHistogram('http.server.request.duration', {
    description: 'Duration of inbound HTTP requests',
    unit: 's',
    advice: { explicitBucketBoundaries: HTTP_DURATION_BUCKETS_SECONDS },
  }))
}

export function recordHttpServerRequestTelemetry(input: {
  method: string
  scheme: 'http' | 'https'
  durationMs: number
  route?: string
  operation?: HttpOperation
  execMode?: ExecMode
  execReplayed?: boolean
  statusCode?: number
  disconnected?: boolean
  error?: unknown
  requestId?: string
  spanContext?: TelemetryContext
  attachFailure?: { stage: string; reason: string }
}): Attributes {
  const disconnected = input.disconnected === true
  const execMode = input.operation === 'box.exec' ? (input.execMode ?? 'unknown') : undefined
  const errorType =
    input.error instanceof Error
      ? input.error.name
      : disconnected
        ? 'client_disconnect'
        : input.statusCode !== undefined && input.statusCode >= 500
          ? String(input.statusCode)
          : undefined
  const completionAttributes: Attributes = {
    ...(input.statusCode !== undefined ? { 'http.response.status_code': input.statusCode } : {}),
    ...(input.route ? { 'http.route': input.route } : {}),
    ...(input.operation ? { 'http.operation': input.operation } : {}),
    ...(execMode ? { 'boxlite.exec.mode': execMode, 'boxlite.exec.replayed': input.execReplayed ?? false } : {}),
    ...(errorType ? { 'error.type': errorType } : {}),
  }
  const metricAttributes: Attributes = {
    'http.request.method': input.method,
    'url.scheme': input.scheme,
    ...completionAttributes,
  }
  getServerRequestHistogram().record(input.durationMs / 1000, metricAttributes)
  if (input.operation && input.route) {
    const outcome = classifyHttpOutcome(input.statusCode, disconnected, input.error !== undefined)
    // Only the WebSocket open event supplies 101. A normal HTTP response did not establish an attach.
    const failedUpgrade = input.operation === 'box.attach' && input.statusCode !== 101 && outcome === 'success'
    recordHttpRequestCompleted({
      method: input.method,
      route: input.route,
      operation: input.operation,
      durationMs: input.durationMs,
      statusCode: input.statusCode,
      outcome: failedUpgrade ? 'server_error' : outcome,
      execMode,
      execReplayed: input.execReplayed,
      requestId: input.requestId,
      spanContext: input.spanContext,
      attachFailure: input.attachFailure,
    })
  }
  return metricAttributes
}

export function withRequestInstrumentation(
  request: RequestInstrumentationRequest,
  response: ResponseInstrumentationResponse,
  next: () => void,
): void {
  const method = request.method || 'GET'
  const parent = propagation.extract(ROOT_CONTEXT, request.headers)
  const timing = requestTiming(request)
  const preRouteDurationMs = Math.max(0, performance.now() - timing.monotonicStart)
  const scheme = request.socket?.encrypted ? 'https' : 'http'
  const span = getTracer().startSpan(
    method,
    {
      kind: SpanKind.SERVER,
      startTime: timing.requestedAt,
      attributes: {
        'http.request.method': method,
        'http.request.pre_route.duration_ms': preRouteDurationMs,
        'url.scheme': scheme,
        ...(request.httpVersion ? { 'network.protocol.version': request.httpVersion } : {}),
      },
    },
    parent,
  )
  const spanContext = trace.setSpan(parent, span)
  // A child of the SERVER span: an unpropagated request must not emit two
  // unrelated traceIds for the same connection.
  const preRouteSpan = getTracer().startSpan(
    'http.request_pre_route',
    {
      kind: SpanKind.INTERNAL,
      startTime: timing.requestedAt,
      attributes: {
        'http.request.method': method,
        'http.request.pre_route.duration_ms': preRouteDurationMs,
      },
    },
    spanContext,
  )
  preRouteSpan.end()
  getServerRequestHistogram()
  const preRouteHistogram = (serverPreRouteHistogram ??= getMeter().createHistogram('http.server.pre_route.duration', {
    description: 'Duration from the Node request event to Express request instrumentation',
    unit: 's',
    advice: { explicitBucketBoundaries: [0.005, 0.01, 0.025, 0.05, 0.075, 0.1, 0.25, 0.5, 1] },
  }))
  // Measured from the request's ingress stamp rather than this middleware's
  // own start: the metric must cover Node→Express dispatch the way the SERVER
  // span's startTime does, or pre-route latency vanishes from the histogram.
  // When nothing stamped ingress, requestTiming answers this middleware's
  // clock and the duration is unchanged.
  const startedAt = timing.monotonicStart
  let finished = false

  const finish = (error?: unknown, disconnected = false) => {
    if (finished) return
    finished = true
    response.off('finish', onFinish)
    response.off('close', onClose)
    response.off('error', onError)

    const expressRoute =
      typeof request.route?.path === 'string' ? `${request.baseUrl ?? ''}${request.route.path}` : undefined
    const resolved = resolveHttpOperation(method, expressRoute, request.originalUrl ?? request.url)
    const route = resolved?.route ?? expressRoute
    const headersSent = response.headersSent || response.writableFinished
    const failed = error !== undefined || disconnected || (headersSent && response.statusCode >= 500)
    const metricAttributes = recordHttpServerRequestTelemetry({
      method,
      scheme,
      durationMs: Math.max(0, performance.now() - startedAt),
      route,
      operation: resolved?.operation,
      execMode: getRequestExecMode(request),
      execReplayed: isExecReplay(request),
      statusCode: headersSent ? response.statusCode : undefined,
      disconnected,
      error,
      requestId: extractRequestId(request.headers),
      spanContext,
    })
    span.setAttributes(metricAttributes)
    if (route) span.updateName(`${method} ${route}`)
    if (failed) {
      const failure = error instanceof Error ? error : disconnected ? new Error('client disconnected') : undefined
      span.setStatus({
        code: SpanStatusCode.ERROR,
        message: failure?.message ?? `HTTP ${response.statusCode}`,
      })
      if (failure) span.recordException(failure)
    } else if (response.statusCode < 400) {
      span.setStatus({ code: SpanStatusCode.OK })
    }
    span.end()
    preRouteHistogram.record(preRouteDurationMs / 1000, metricAttributes)
  }
  const onFinish = () => finish()
  const onClose = () => finish(undefined, !response.writableFinished)
  const onError = (error: unknown) => finish(error)

  response.once('finish', onFinish)
  response.once('close', onClose)
  response.once('error', onError)
  try {
    context.with(trace.setSpan(parent, span), next)
  } catch (error) {
    finish(error)
    throw error
  }
}

export async function withResponseInstrumentation<T>(
  name: string,
  response: ResponseInstrumentationResponse,
  operation: () => Promise<T> | T,
  attributes: Record<string, string> = {},
): Promise<T> {
  const metricName = toSnakeCase(name)
  let histogram = executionHistograms.get(metricName)
  if (!histogram) {
    histogram = getMeter().createHistogram(`${metricName}_duration`, {
      unit: 'ms',
      advice: { explicitBucketBoundaries: STAGE_DURATION_BUCKETS_MS },
    })
    executionHistograms.set(metricName, histogram)
  }

  const span = getTracer().startSpan(name, { attributes }, context.active())
  const startedAt = performance.now()
  let finished = false

  const finish = (status: 'success' | 'error', error?: unknown) => {
    if (finished) return
    finished = true
    response.off('finish', onFinish)
    response.off('close', onClose)
    response.off('error', onError)

    if (error !== undefined || status === 'error') {
      span.setStatus({
        code: SpanStatusCode.ERROR,
        message: error instanceof Error ? error.message : error === undefined ? undefined : String(error),
      })
      if (error !== undefined) span.recordException(error instanceof Error ? error : new Error(String(error)))
    } else {
      span.setStatus({ code: SpanStatusCode.OK })
    }
    span.end()
    histogram.record(performance.now() - startedAt, { ...attributes, status })
  }
  const onFinish = () => finish(response.statusCode >= 400 ? 'error' : 'success')
  const onClose = () => finish(response.writableFinished && response.statusCode < 400 ? 'success' : 'error')
  const onError = (error: unknown) => finish('error', error)

  response.once('finish', onFinish)
  response.once('close', onClose)
  response.once('error', onError)

  try {
    const result = await context.with(trace.setSpan(context.active(), span), operation)
    if (response.writableFinished) onFinish()
    else if (response.destroyed || response.closed) onClose()
    return result
  } catch (error) {
    finish('error', error)
    throw error
  }
}
