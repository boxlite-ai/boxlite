/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { NodeSDK } from '@opentelemetry/sdk-node'
import { HttpInstrumentation } from '@opentelemetry/instrumentation-http'
import { ExpressInstrumentation, ExpressLayerType } from '@opentelemetry/instrumentation-express'
import { AlwaysOnSampler, BatchSpanProcessor } from '@opentelemetry/sdk-trace-base'
import { OTLPTraceExporter } from '@opentelemetry/exporter-trace-otlp-http'
import { resourceFromAttributes } from '@opentelemetry/resources'
import { ATTR_SERVICE_NAME } from '@opentelemetry/semantic-conventions'
import {
  ATTR_DEPLOYMENT_ENVIRONMENT_NAME,
  ATTR_SERVICE_INSTANCE_ID,
} from '@opentelemetry/semantic-conventions/incubating'
import { IORedisInstrumentation } from '@opentelemetry/instrumentation-ioredis'
import { PgInstrumentation } from '@opentelemetry/instrumentation-pg'
import { KafkaJsInstrumentation } from '@opentelemetry/instrumentation-kafkajs'
import { getServiceType } from './common/utils/app-mode'
import { SpanSuppressingSampler } from './common/utils/span-suppression.util'
import { describePgQuery } from './common/utils/pg-operation'
import { diag, DiagConsoleLogger, DiagLogLevel } from '@opentelemetry/api'
import { hostname } from 'os'
import { OTLPMetricExporter } from '@opentelemetry/exporter-metrics-otlp-http'
import { PeriodicExportingMetricReader } from '@opentelemetry/sdk-metrics'
import { PinoInstrumentation } from '@opentelemetry/instrumentation-pino'
import { RuntimeNodeInstrumentation } from '@opentelemetry/instrumentation-runtime-node'
import { BatchLogRecordProcessor } from '@opentelemetry/sdk-logs'
import { OTLPLogExporter } from '@opentelemetry/exporter-logs-otlp-http'
import { CompositePropagator, W3CBaggagePropagator, W3CTraceContextPropagator } from '@opentelemetry/core'
import { GcpTraceContextExtractor } from './common/utils/gcp-trace-context'

// Enable OpenTelemetry diagnostics
diag.setLogger(new DiagConsoleLogger(), DiagLogLevel.WARN)

const serviceNameSuffix = getServiceType()

const otlpExporterConfig = {
  keepAlive: true,
}

function redisOperationCategory(cmdName: string, cmdArgs: unknown[]): string {
  const keyIndex = cmdName.toLowerCase() === 'eval' || cmdName.toLowerCase() === 'evalsha' ? 2 : 0
  const key = cmdArgs[keyIndex] === undefined ? '' : String(cmdArgs[keyIndex])
  if (key === 'box.event.channel' || /^box:.+:state-change$/.test(key)) return 'state_notification'
  if (/^box:(?:quota|admission):/.test(key)) return 'quota'
  if (/^(?:api-key:|typeorm:|organization:|org:|runner:|region:)/.test(key)) return 'cache'
  if (/^cleanup:/.test(key)) return 'cleanup'
  return 'other'
}

const otelSdk = new NodeSDK({
  sampler: new SpanSuppressingSampler(new AlwaysOnSampler()),
  textMapPropagator: new CompositePropagator({
    propagators: [new GcpTraceContextExtractor(), new W3CTraceContextPropagator(), new W3CBaggagePropagator()],
  }),
  resource: resourceFromAttributes({
    [ATTR_SERVICE_NAME]: `boxlite-${serviceNameSuffix}`,
    [ATTR_DEPLOYMENT_ENVIRONMENT_NAME]: process.env.ENVIRONMENT,
    [ATTR_SERVICE_INSTANCE_ID]: process.env.NODE_APP_INSTANCE
      ? `${hostname()}-${process.env.NODE_APP_INSTANCE}`
      : hostname(),
  }),
  instrumentations: [
    new PinoInstrumentation(),
    new HttpInstrumentation({ requireParentforOutgoingSpans: true, disableIncomingRequestInstrumentation: true }),
    new ExpressInstrumentation({
      ignoreLayersType: [ExpressLayerType.REQUEST_HANDLER, ExpressLayerType.MIDDLEWARE],
    }),
    new IORedisInstrumentation({
      requireParentSpan: true,
      dbStatementSerializer: (cmdName) => cmdName,
      requestHook: (span, { cmdName, cmdArgs }) => {
        span.setAttributes({ 'db.operation.category': redisOperationCategory(cmdName, cmdArgs) })
      },
    }),
    new PgInstrumentation({ requireParentSpan: true, requestHook: describePgQuery }),
    new KafkaJsInstrumentation(),
    new RuntimeNodeInstrumentation(),
  ],
  logRecordProcessors: [new BatchLogRecordProcessor(new OTLPLogExporter(otlpExporterConfig))],
  spanProcessors: [new BatchSpanProcessor(new OTLPTraceExporter(otlpExporterConfig))],
  metricReaders: [
    new PeriodicExportingMetricReader({
      exporter: new OTLPMetricExporter(otlpExporterConfig),
      exportIntervalMillis: 30 * 1000,
    }),
  ],
})

if (process.env.OTEL_ENABLED === 'true') otelSdk.start()

export { otelSdk }

process.on('SIGTERM', async () => {
  console.log('SIGTERM received, shutting down OpenTelemetry SDK')
  await otelSdk.shutdown()
  console.log('OpenTelemetry SDK shut down')
})
