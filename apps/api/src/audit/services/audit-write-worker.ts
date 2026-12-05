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

type Pending = {
  commandType: string
  resolve: () => void
  reject: (error: Error) => void
}

@Injectable()
export class AuditWriteWorker implements AuditWriteSink, OnApplicationShutdown {
  private readonly logger = new Logger(AuditWriteWorker.name)
  private readonly worker?: Worker
  private readonly pending = new Map<string, Pending>()
  private readonly pendingInserts = new Set<string>()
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

  constructor(private readonly configService: TypedConfigService) {
    const enabled =
      configService.get('audit.asyncWritesEnabled') &&
      configService.get('audit.writeBatchingEnabled') &&
      configService.get('audit.consumerThreadEnabled')
    if (enabled) {
      const typescript = __filename.endsWith('.ts')
      this.worker = new Worker(join(__dirname, typescript ? 'audit-write.worker.ts' : 'audit-write.worker.js'), {
        workerData: { database: configService.get('database') },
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
      this.worker.on('message', (message) => this.receive(message))
      this.worker.on('error', (error) => this.fail(error))
      this.worker.on('exit', () => {
        if (!this.closing && !this.failed) this.fail(new Error('Audit worker exited unexpectedly'))
        this.resolveShutdown?.()
      })
      this.registerGauge('audit_write_queue_depth', 'Queued asynchronous audit commands', 'queueDepth')
      this.registerGauge(
        'audit_write_oldest_command_age_ms',
        'Age of the oldest queued asynchronous audit command',
        'oldestCommandAgeMs',
      )
    }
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
      this.dropped.add(1, { type: commandType, reason: 'worker_unavailable' })
      return Promise.reject(new Error('Audit worker is unavailable'))
    }
    const canFold = commandType === 'complete-handler' && this.pendingInserts.has(id)
    if (this.pending.size >= MAX_OUTSTANDING && !canFold) {
      this.dropped.add(1, { type: commandType, reason: 'ipc_full' })
      return Promise.reject(new Error('Audit write queue full'))
    }
    return new Promise((resolve, reject) => {
      const requestId = `${++this.requestCounter}-${randomUUID()}`
      this.pending.set(requestId, { commandType, resolve, reject })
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
        if (command.commandType === 'insert') this.pendingInserts.delete(command.id)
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
      if (pending.commandType === 'insert') this.pendingInserts.delete(message.auditId)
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
    const pending = [...this.pending.values()]
    this.pending.clear()
    this.pendingInserts.clear()
    this.outbox = []
    this.dropped.add(pending.length, { reason: 'worker_error' })
    pending.forEach((command) => command.reject(error))
    void this.worker?.terminate()
  }

  onApplicationShutdown(): Promise<void> {
    if (this.shutdownPromise) return this.shutdownPromise
    this.closing = true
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
