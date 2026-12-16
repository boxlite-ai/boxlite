/*
 * Copyright 2025 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { randomUUID } from 'node:crypto'
import { join } from 'node:path'
import { Worker } from 'node:worker_threads'
import { Injectable, Logger, OnApplicationShutdown } from '@nestjs/common'
import { metrics } from '@opentelemetry/api'
import { TypedConfigService } from '../../config/typed-config.service'
import { UpdateAuditLogInternalDto } from '../dto/update-audit-log-internal.dto'
import { AuditLog } from '../entities/audit-log.entity'
import { AuditWriteSink, AuditWriteSnapshot, AuditWriteTelemetryEvent } from './audit-write.types'

const MAX_OUTSTANDING = 2112
const SHUTDOWN_MS = 5000
const RESPAWN_BACKOFF_MS = 30_000
const FAILED_INSERT_LIMIT = 1024

type Pending = {
  commandType: string
  id: string
  resolve: () => void
  reject: (error: Error) => void
}

@Injectable()
export class AuditWriteWorker implements AuditWriteSink, OnApplicationShutdown {
  private readonly logger = new Logger(AuditWriteWorker.name)
  private worker?: Worker
  private readonly pending = new Map<string, Pending>()
  private readonly pendingInserts = new Set<string>()
  // Inserts that were rejected before crossing IPC never persisted a row, so
  // their later completions must not cross either (they would execute doomed
  // UPDATEs). Mirrors the latch the consumer keeps for SQL-failed inserts.
  private readonly failedInserts = new Map<string, Error>()
  private readonly meter = metrics.getMeter('')
  private readonly dropped = this.meter.createCounter('audit_write_queue_dropped_total', {
    description: 'Audit commands dropped before durable completion',
  })
  private readonly failures = this.meter.createCounter('audit_write_statement_failures_total', {
    description: 'Failed asynchronous audit SQL statements',
  })
  private readonly folded = this.meter.createCounter('audit_write_folded_total', {
    description: 'Audit commands folded into another command',
  })
  private readonly flushSize = this.meter.createHistogram('audit_write_flush_size', {
    description: 'Commands in an asynchronous audit flush',
    unit: '{command}',
  })
  private readonly flushLatency = this.meter.createHistogram('audit_write_flush_duration_ms', {
    description: 'Duration of an asynchronous audit flush',
    unit: 'ms',
  })
  private snapshot: AuditWriteSnapshot = { queueDepth: 0, oldestCommandAgeMs: 0 }
  private requestCounter = 0
  private outbox: any[] = []
  private dispatchScheduled = false
  private closing = false
  private failed = false
  private shutdownPromise?: Promise<void>
  private resolveShutdown?: () => void
  private respawnAttempts = 0
  private respawnTimer?: NodeJS.Timeout

  constructor(private readonly configService: TypedConfigService) {
    const enabled =
      configService.get('audit.asyncWritesEnabled') &&
      configService.get('audit.writeBatchingEnabled') &&
      configService.get('audit.consumerThreadEnabled') &&
      // Bootstrap tools skip connections; they must not spawn a database worker.
      !configService.get('skipConnections')
    if (enabled) {
      this.registerGauge('audit_write_queue_depth', 'Queued asynchronous audit commands', 'queueDepth')
      this.registerGauge(
        'audit_write_oldest_command_age_ms',
        'Age of the oldest queued asynchronous audit command',
        'oldestCommandAgeMs',
      )
      this.spawn()
    }
  }

  private spawn(): void {
    const typescript = __filename.endsWith('.ts')
    let worker: Worker
    try {
      worker = new Worker(join(__dirname, typescript ? 'audit-write.worker.ts' : 'audit-write.worker.js'), {
        workerData: { database: this.configService.get('database') },
        ...(typescript
          ? {
              execArgv: ['--require', require.resolve('ts-node/register')],
              env: {
                ...process.env,
                TS_NODE_PROJECT: join(__dirname, '../../../tsconfig.spec.json'),
                TS_NODE_TRANSPILE_ONLY: 'true',
              },
            }
          : {}),
      })
    } catch (cause) {
      // Resource exhaustion or a missing bundle must not crash the API from a
      // timer callback; stay failed and keep the capped backoff going.
      this.logger.error('Failed to spawn the audit write worker, retrying with backoff', cause as Error)
      this.scheduleRespawn()
      return
    }
    this.failed = false
    this.worker = worker
    worker.on('message', (message) => {
      if (this.worker !== worker) return
      this.receive(message)
    })
    worker.on('error', (error) => {
      if (this.worker !== worker) return
      this.fail(error)
    })
    worker.on('exit', () => {
      // A terminated predecessor's late exit must not fail its replacement.
      if (this.worker !== worker) return
      if (!this.closing && !this.failed) this.fail(new Error('Audit worker exited unexpectedly'))
      this.resolveShutdown?.()
    })
  }

  insert(log: AuditLog): Promise<void> {
    return this.send('insert', log.id, log)
  }

  completeHandler(id: string, update: UpdateAuditLogInternalDto): Promise<void> {
    return this.send('complete-handler', id, undefined, update)
  }

  completeResponse(id: string, update: UpdateAuditLogInternalDto): Promise<void> {
    return this.send('complete-response', id, undefined, update)
  }

  renewLease(id: string, initial = false): Promise<void> {
    return this.send('lease', id, undefined, undefined, initial)
  }

  private send(
    commandType: string,
    id: string,
    log?: AuditLog,
    update?: UpdateAuditLogInternalDto,
    initial?: boolean,
  ): Promise<void> {
    if (!this.worker || this.closing || this.failed) {
      const error = new Error('Audit worker is unavailable')
      if (commandType === 'insert') this.rememberFailedInsert(id, error)
      this.dropped.add(1, { type: commandType, reason: 'worker_unavailable' })
      return Promise.reject(error)
    }
    const canFold = commandType === 'complete-handler' && this.pendingInserts.has(id)
    if (!canFold) {
      const failed = this.failedInserts.get(id)
      if (failed && commandType !== 'insert') {
        if (commandType.startsWith('complete')) this.failedInserts.delete(id)
        this.dropped.add(1, { type: commandType, reason: 'insert_failed' })
        return Promise.reject(failed)
      }
      if (this.pending.size >= MAX_OUTSTANDING) {
        const error = new Error('Audit write queue full')
        if (commandType === 'insert') this.rememberFailedInsert(id, error)
        this.dropped.add(1, { type: commandType, reason: 'ipc_full' })
        return Promise.reject(error)
      }
    }
    return new Promise((resolve, reject) => {
      const requestId = `${++this.requestCounter}-${randomUUID()}`
      this.pending.set(requestId, { commandType, id, resolve, reject })
      if (commandType === 'insert') this.pendingInserts.add(id)
      this.outbox.push({ requestId, commandType, id, log, update, initial })
      this.scheduleDispatch()
    })
  }

  private scheduleDispatch(): void {
    if (this.dispatchScheduled) return
    this.dispatchScheduled = true
    queueMicrotask(() => this.flushOutbox())
  }

  private flushOutbox(): void {
    this.dispatchScheduled = false
    const commands = this.outbox.splice(0)
    if (!commands.length || !this.worker || this.failed) return
    try {
      this.worker.postMessage({ kind: 'commands', commands })
    } catch (cause) {
      const error = cause instanceof Error ? cause : new Error(String(cause))
      for (const command of commands) {
        const pending = this.pending.get(command.requestId)
        this.pending.delete(command.requestId)
        if (command.commandType === 'insert') {
          this.pendingInserts.delete(command.id)
          this.rememberFailedInsert(command.id, error)
        }
        this.dropped.add(1, { type: command.commandType, reason: 'ipc_error' })
        pending?.reject(error)
      }
    }
  }

  private receive(message: any): void {
    if (message.kind === 'result') {
      const pending = this.pending.get(message.requestId)
      if (!pending) return
      this.pending.delete(message.requestId)
      this.respawnAttempts = 0
      if (pending.commandType === 'insert') {
        this.pendingInserts.delete(message.auditId)
        if (message.error) this.rememberFailedInsert(message.auditId, new Error(message.error))
      }
      if (message.error) pending.reject(new Error(message.error))
      else pending.resolve()
      return
    }
    if (message.kind === 'telemetry') return this.record(message.event)
    if (message.kind === 'snapshot') this.snapshot = message.snapshot
    if (message.kind === 'shutdown') this.resolveShutdown?.()
  }

  private record(event: AuditWriteTelemetryEvent): void {
    if (event.type === 'dropped') this.dropped.add(event.count, { type: event.commandType })
    if (event.type === 'statement-failure') this.failures.add(1, { type: event.commandType })
    if (event.type === 'folded') this.folded.add(event.count, { type: event.foldType })
    if (event.type === 'flush') {
      this.flushSize.record(event.size)
      this.flushLatency.record(event.latencyMs)
    }
  }

  private registerGauge(name: string, description: string, key: keyof AuditWriteSnapshot): void {
    this.meter
      .createObservableGauge(name, { description, unit: key === 'oldestCommandAgeMs' ? 'ms' : undefined })
      .addCallback((observation) => {
        if (this.worker && !this.closing && !this.failed) this.worker.postMessage({ kind: 'metrics' })
        observation.observe(this.snapshot[key])
      })
  }

  private fail(error: Error): void {
    if (this.failed) return
    this.failed = true
    this.logger.error('Audit write worker failed', error)
    const worker = this.worker
    this.worker = undefined
    const pending = [...this.pending.values()]
    // Commands that died with the worker never persisted; latch their inserts
    // so the completions fail fast after a respawn instead of executing
    // guaranteed-zero-row UPDATEs.
    pending.forEach((command) => {
      if (command.commandType === 'insert') this.rememberFailedInsert(command.id, error)
    })
    this.pending.clear()
    this.pendingInserts.clear()
    this.outbox = []
    // The queue died with the thread; stop the gauges reporting stale depth
    // while the respawn backoff runs.
    this.snapshot = { queueDepth: 0, oldestCommandAgeMs: 0 }
    this.dropped.add(pending.length, { reason: 'worker_error' })
    pending.forEach((command) => command.reject(error))
    void worker?.terminate()
    // The 'exit' listener ignores this worker once it is detached, so a
    // shutdown in progress needs the wake-up here instead of waiting it out.
    this.resolveShutdown?.()
    this.scheduleRespawn()
  }

  // A permanently dead worker silently disables auditing for the lifetime of
  // the process; bring it back with capped backoff so a transient failure
  // (thread crash, fatal pool error) only costs a bounded gap. In-flight
  // commands are rejected, never replayed.
  private scheduleRespawn(): void {
    if (this.closing) return
    const delay = Math.min(1000 * 2 ** this.respawnAttempts, RESPAWN_BACKOFF_MS)
    this.respawnAttempts += 1
    this.respawnTimer = setTimeout(() => {
      this.respawnTimer = undefined
      if (!this.closing) this.spawn()
    }, delay)
    this.respawnTimer.unref()
  }

  private rememberFailedInsert(id: string, error: Error): void {
    if (this.failedInserts.size >= FAILED_INSERT_LIMIT) {
      const oldest = this.failedInserts.keys().next().value
      if (oldest !== undefined) this.failedInserts.delete(oldest)
    }
    this.failedInserts.set(id, error)
  }

  onApplicationShutdown(): Promise<void> {
    if (this.shutdownPromise) return this.shutdownPromise
    this.closing = true
    if (this.respawnTimer) {
      clearTimeout(this.respawnTimer)
      this.respawnTimer = undefined
    }
    if (!this.worker || this.failed) return Promise.resolve()
    const acknowledgement = new Promise<void>((resolve) => (this.resolveShutdown = resolve))
    let timer: ReturnType<typeof setTimeout> | undefined
    const timeout = new Promise<void>((resolve) => {
      timer = setTimeout(resolve, SHUTDOWN_MS)
      timer.unref()
    })
    this.flushOutbox()
    this.worker.postMessage({ kind: 'shutdown' })
    this.shutdownPromise = Promise.race([acknowledgement, timeout]).finally(async () => {
      clearTimeout(timer)
      const error = new Error('Audit worker shutdown ended with pending commands')
      this.pending.forEach((command) => command.reject(error))
      if (this.pending.size) this.dropped.add(this.pending.size, { reason: 'worker_shutdown' })
      this.pending.clear()
      this.pendingInserts.clear()
      await this.worker?.terminate()
    })
    return this.shutdownPromise
  }
}
