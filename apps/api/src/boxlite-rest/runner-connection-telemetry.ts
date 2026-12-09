/*
 * SPDX-License-Identifier: AGPL-3.0-only
 * Copyright (c) 2026 BoxLite AI
 */

import { context, type Attributes, type Context as TelemetryContext } from '@opentelemetry/api'
import type { ClientRequest } from 'node:http'
import type { Socket } from 'node:net'
import { performance } from 'node:perf_hooks'
import { startTimedOperation, type TimedOperation } from '../common/decorators/otel.decorator'

type ConnectionStage = 'agent' | 'dns' | 'tcp' | 'tls' | 'reuse'

export function startRunnerConnectionInstrumentation(
  name: string,
  request: ClientRequest,
  protocol: 'http' | 'https',
  attributes: Attributes = {},
  metricAttributes: Record<string, string> = {},
  parent: TelemetryContext = context.active(),
): TimedOperation {
  const startedAt = performance.now()
  let socketStartedAt: number | undefined
  let dnsFinishedAt: number | undefined
  let tcpFinishedAt: number | undefined
  let stage: ConnectionStage = 'agent'
  let reused: boolean | undefined
  let finished = false
  let connectedSocket: Socket | undefined
  const allMetricAttributes: Record<string, string> = {
    ...metricAttributes,
    protocol,
    reused_socket: 'unknown',
    connect_stage: stage,
  }
  const operation = startTimedOperation(
    name,
    { ...attributes, 'runner.protocol': protocol, 'runner.connect_stage': stage },
    allMetricAttributes,
    parent,
  )

  const setStage = (next: ConnectionStage) => {
    stage = next
    allMetricAttributes.connect_stage = next
    operation.setAttributes({ 'runner.connect_stage': next })
  }

  const cleanup = () => {
    request.off('socket', onSocket)
    request.off('error', onRequestError)
    request.off('timeout', onRequestTimeout)
    request.off('close', onRequestClose)
    connectedSocket?.off('lookup', onLookup)
    connectedSocket?.off('connect', onConnect)
    connectedSocket?.off('secureConnect', onSecureConnect)
    connectedSocket?.off('error', onSocketError)
    connectedSocket?.off('close', onSocketClose)
  }

  const finish = (
    status: 'success' | 'error' | 'timeout' = 'success',
    error?: unknown,
    finalAttributes: Attributes = {},
  ) => {
    if (finished) return
    finished = true
    cleanup()
    const finishedAt = performance.now()
    operation.setAttributes({
      'runner.connect_stage': stage,
      ...(reused !== undefined ? { 'runner.reused_socket': reused } : {}),
      'runner.agent_wait_duration_ms': (socketStartedAt ?? finishedAt) - startedAt,
      ...(socketStartedAt !== undefined && dnsFinishedAt !== undefined
        ? { 'runner.dns_duration_ms': dnsFinishedAt - socketStartedAt }
        : {}),
      ...(socketStartedAt !== undefined && tcpFinishedAt !== undefined
        ? { 'runner.tcp_duration_ms': tcpFinishedAt - (dnsFinishedAt ?? socketStartedAt) }
        : {}),
      ...(tcpFinishedAt !== undefined && stage === 'tls'
        ? { 'runner.tls_duration_ms': finishedAt - tcpFinishedAt }
        : {}),
    })
    operation.finish(status, error, finalAttributes)
  }

  const onSocket = (socket: Socket) => {
    if (connectedSocket || finished) return
    connectedSocket = socket
    socketStartedAt = performance.now()
    reused = request.reusedSocket === true
    allMetricAttributes.reused_socket = String(reused)
    operation.setAttributes({ 'runner.reused_socket': reused })
    if (reused) {
      setStage('reuse')
      finish()
      return
    }

    setStage('dns')
    socket.once('lookup', onLookup)
    socket.once('connect', onConnect)
    if (protocol === 'https') socket.once('secureConnect', onSecureConnect)
    socket.once('error', onSocketError)
    socket.once('close', onSocketClose)
  }
  const onLookup = (error: Error | null) => {
    if (error) {
      finish('error', error)
      return
    }
    dnsFinishedAt = performance.now()
    setStage('tcp')
  }
  const onConnect = () => {
    tcpFinishedAt = performance.now()
    if (protocol === 'https') {
      setStage('tls')
    } else {
      setStage('tcp')
      finish()
    }
  }
  const onSecureConnect = () => finish()
  const onSocketError = (error: Error) => finish('error', error)
  const onSocketClose = () => finish('error', new Error('runner socket closed before connecting'))
  const onRequestError = (error: Error) => finish('error', error)
  const onRequestTimeout = () => finish('timeout', new Error('runner connection timed out'))
  const onRequestClose = () => finish('error', new Error('runner request closed before connecting'))

  request.once('socket', onSocket)
  request.once('error', onRequestError)
  request.once('timeout', onRequestTimeout)
  request.once('close', onRequestClose)
  if (request.socket) onSocket(request.socket)

  return { ...operation, finish }
}
