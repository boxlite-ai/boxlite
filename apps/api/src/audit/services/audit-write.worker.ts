/*
 * Copyright 2025 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Logger } from '@nestjs/common'
import { parentPort, workerData } from 'node:worker_threads'
import { Pool, PoolClient } from 'pg'
import { AUDIT_WRITE_TIMEOUT_MS } from '../audit-write-deadline'
import { AuditLog } from '../entities/audit-log.entity'
import { AuditWriteBatcher } from './audit-write-batcher'

if (!parentPort) throw new Error('Audit writer must run inside a worker thread')
const port = parentPort
const database = workerData.database
if (database.schema && !/^[A-Za-z_][A-Za-z0-9_]*$/.test(database.schema)) throw new Error('Invalid audit worker schema')
const pool = new Pool({
  host: database.host,
  port: database.port,
  user: database.username,
  password: database.password,
  database: database.database,
  ssl: database.tls.enabled ? { rejectUnauthorized: database.tls.rejectUnauthorized } : undefined,
  max: 1,
  // A connection attempt that outlives the flush deadline just piles up
  // clients that the batcher will abandon anyway; pg reads 0 as "no timeout".
  connectionTimeoutMillis:
    database.pool.connectionTimeoutMillis > 0
      ? Math.min(Number(database.pool.connectionTimeoutMillis), AUDIT_WRITE_TIMEOUT_MS)
      : AUDIT_WRITE_TIMEOUT_MS,
  idleTimeoutMillis: database.pool.idleTimeoutMillis,
  // The schema suffix lets per-suite diagnostics (and integration tests)
  // attribute connections to one application instance. PostgreSQL truncates
  // application_name to 63 characters, so the suffix is cut to fit.
  application_name: database.schema ? `boxlite-audit-worker:${database.schema}`.slice(0, 63) : 'boxlite-audit-worker',
  options: database.schema ? `-c search_path=${database.schema},public` : undefined,
})

const logger = new Logger('AuditWritePool')
// An idle client that dies (database restart, network blip) makes the pool emit
// 'error'; unhandled, it would take the thread down and permanently disable
// audit writes. The pool reconnects on the next checkout.
pool.on('error', (error) => {
  logger.error(`An idle audit pool client failed, reconnecting on next use: ${error.message}`)
})

class PgRunner {
  private client?: PoolClient
  private discard = false
  private readonly onError = (error: Error) => {
    this.discard = true
    logger.error(`An audit client failed mid-flush, discarding it: ${error.message}`)
  }

  async connect() {
    const client = await pool.connect()
    this.client = client
    this.discard = false
    // pg-pool removes its idle error listener while a client is checked out, so
    // a dropped socket mid-flush must fail the in-flight query here instead of
    // crashing the thread over an unhandled 'error' event.
    client.on('error', this.onError)
    const stream = (client as unknown as { connection: { stream: { destroy(): void } } }).connection.stream
    return {
      // Deliberate cancellation (the flush deadline) must use the real client
      // shutdown path; a bare stream destroy reads to pg as an unexpected
      // disconnect and poisons the client.
      end: async () => {
        this.discard = true
        await (client as unknown as { end(): Promise<void> }).end()
      },
      connection: { stream: { destroy: () => stream.destroy() } },
    }
  }

  async query(sql: string, params?: unknown[]): Promise<[unknown[], number]> {
    if (!this.client) throw new Error('Audit worker database client is not connected')
    const result = await this.client.query(sql, params)
    return [result.rows, result.rowCount ?? 0]
  }

  async release(): Promise<void> {
    const client = this.client
    this.client = undefined
    if (!client) return
    client.off('error', this.onError)
    if (this.discard) client.release(new Error('discarding broken audit client'))
    else client.release()
  }
}

const repository = {
  manager: { connection: { createQueryRunner: () => new PgRunner() } },
}
const consumer = new AuditWriteBatcher(
  repository as never,
  {
    get: (key: string) => {
      if (key === 'audit.asyncWritesEnabled') return true
      if (key === 'audit.writeBatchingEnabled') return true
      if (key === 'audit.consumerThreadEnabled') return false
      if (key === 'audit.consoleLogEnabled') return process.env.AUDIT_CONSOLE_LOG_ENABLED === 'true'
      return undefined
    },
  } as never,
)
consumer.setTelemetryForwarder((event) => port.postMessage({ kind: 'telemetry', event }))

port.on('message', (message) => {
  if (message.kind === 'metrics') {
    port.postMessage({ kind: 'snapshot', snapshot: consumer.metricsSnapshot() })
    return
  }
  if (message.kind === 'shutdown') {
    void consumer
      .onApplicationShutdown()
      .then(() => pool.end())
      .catch((error) => logger.error(`Audit worker shutdown failed: ${error?.['message'] ?? error}`))
      .then(() => {
        port.postMessage({ kind: 'shutdown' })
        port.close()
      })
    return
  }
  if (message.kind === 'commands') {
    for (const command of message.commands) executeCommand(command)
    return
  }
  if (message.kind === 'command') executeCommand(message)
})

function executeCommand(message: any): void {
  let write: Promise<void>
  try {
    if (message.commandType === 'insert') write = consumer.insert(new AuditLog(message.log))
    else if (message.commandType === 'complete-handler') write = consumer.completeHandler(message.id, message.update)
    else if (message.commandType === 'complete-response') write = consumer.completeResponse(message.id, message.update)
    else if (message.commandType === 'lease') write = consumer.renewLease(message.id, message.initial)
    else throw new Error(`Unknown audit command: ${message.commandType}`)
  } catch (error) {
    write = Promise.reject(error)
  }
  void write.then(
    () => port.postMessage({ kind: 'result', requestId: message.requestId, auditId: message.id }),
    (error) =>
      port.postMessage({
        kind: 'result',
        requestId: message.requestId,
        auditId: message.id,
        // An empty message would read as success on the API thread.
        error: (error instanceof Error ? error.message : String(error)) || 'Audit write failed',
      }),
  )
}
