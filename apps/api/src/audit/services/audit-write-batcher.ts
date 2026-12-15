/*
 * Copyright 2025 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Injectable, Logger, OnApplicationShutdown, ServiceUnavailableException } from '@nestjs/common'
import { InjectRepository } from '@nestjs/typeorm'
import { metrics } from '@opentelemetry/api'
import { Repository } from 'typeorm'
import { TypedConfigService } from '../../config/typed-config.service'
import { AUDIT_WRITE_TIMEOUT_MS, remainingAuditTime } from '../audit-write-deadline'
import { UpdateAuditLogInternalDto } from '../dto/update-audit-log-internal.dto'
import { AuditLog } from '../entities/audit-log.entity'
import { AuditWriteSink, AuditWriteSnapshot, AuditWriteTelemetryEvent } from './audit-write.types'

const QUEUE_CAPACITY = 2048
const BATCH_SIZE = 64
const IDLE_WAIT_MS = 50
// Slightly under the API-side shutdown acknowledgement window so the worker
// (or in-process drain) always acks before the API stops waiting.
const SHUTDOWN_DRAIN_MS = 4500
const FAILED_INSERT_LIMIT = 1024
const NUL_PATTERN = /\0/g

type Waiter = { resolve: () => void; reject: (error: Error) => void }
type Command = {
  id: string
  sequence: number
  enqueuedAt: number
  waiters: Waiter[]
  settled?: boolean
  type: 'insert' | 'lease' | 'complete-handler' | 'complete-response'
  log?: AuditLog
  initial?: boolean
  terminal?: boolean
  update?: UpdateAuditLogInternalDto
}
type Query = (sql: string, params?: unknown[]) => Promise<any>

@Injectable()
export class AuditWriteBatcher implements AuditWriteSink, OnApplicationShutdown {
  private readonly logger = new Logger(AuditWriteBatcher.name)
  private readonly queue: Command[] = []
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
  private sequence = 0
  private closing = false
  private report?: (event: AuditWriteTelemetryEvent) => void
  private wake?: () => void
  private drainPromise?: Promise<void>
  private shutdownPromise?: Promise<void>
  private inflight: Command[] = []
  private activeController?: AbortController

  constructor(
    @InjectRepository(AuditLog)
    private readonly auditLogRepository: Repository<AuditLog>,
    private readonly configService: TypedConfigService,
  ) {
    // The resident worker owns these gauges when it carries the queue; a second
    // registration on the same meter would observe a permanently empty API queue.
    if (!this.configService.get('audit.consumerThreadEnabled')) {
      this.meter
        .createObservableGauge('audit_write_queue_depth', { description: 'Queued asynchronous audit commands' })
        .addCallback((observation) => observation.observe(this.queue.length))
      this.meter
        .createObservableGauge('audit_write_oldest_command_age_ms', {
          description: 'Age of the oldest queued asynchronous audit command',
          unit: 'ms',
        })
        .addCallback((observation) =>
          observation.observe(this.queue.length ? performance.now() - this.queue[0].enqueuedAt : 0),
        )
    }
    if (
      this.configService.get('audit.asyncWritesEnabled') &&
      this.configService.get('audit.writeBatchingEnabled') &&
      !this.configService.get('audit.consumerThreadEnabled')
    ) {
      this.drainPromise = this.drain()
    }
  }

  setTelemetryForwarder(report: (event: AuditWriteTelemetryEvent) => void): void {
    this.report = report
  }

  metricsSnapshot(): AuditWriteSnapshot {
    return {
      queueDepth: this.queue.length,
      oldestCommandAgeMs: this.queue.length ? performance.now() - this.queue[0].enqueuedAt : 0,
    }
  }

  insert(log: AuditLog): Promise<void> {
    return this.enqueue({ type: 'insert', log, terminal: log.statusCode !== undefined })
  }

  completeHandler(id: string, update: UpdateAuditLogInternalDto): Promise<void> {
    return new Promise((resolve, reject) => {
      const waiter = { resolve, reject }
      if (this.closing)
        return this.drop({ ...this.command(id, 'complete-handler', [waiter]) }, new Error('Audit writer is closing'))
      const failed = this.failedInserts.get(id)
      if (failed) {
        this.failedInserts.delete(id)
        return this.drop({ ...this.command(id, 'complete-handler', [waiter]) }, failed)
      }
      for (let i = this.queue.length - 1; i >= 0; i--) {
        const queued = this.queue[i]
        if (queued.id !== id) continue
        if (queued.type === 'insert' && queued.log) {
          queued.log = this.foldOutcome(queued.log, update)
          queued.terminal = true
          queued.waiters.push(waiter)
          this.folded.add(1, { type: 'outcome' })
          this.report?.({ type: 'folded', foldType: 'outcome', count: 1 })
          return
        }
        break
      }
      this.admit({ ...this.command(id, 'complete-handler', [waiter]), update })
    })
  }

  completeResponse(id: string, update: UpdateAuditLogInternalDto): Promise<void> {
    return this.enqueue({ id, type: 'complete-response', update })
  }

  renewLease(id: string, initial = false): Promise<void> {
    return this.enqueue({ id, type: 'lease', initial })
  }

  private enqueue(input: Partial<Command> & Pick<Command, 'type'> & { id?: string }): Promise<void> {
    return new Promise((resolve, reject) => {
      const id = input.id ?? input.log?.id
      if (!id) throw new Error('Audit command requires a stable UUID')
      const command = { ...this.command(id, input.type, [{ resolve, reject }]), ...input, id }
      const failed = this.failedInserts.get(id)
      if (failed && command.type !== 'insert') {
        if (command.type.startsWith('complete')) this.failedInserts.delete(id)
        this.drop(command, failed)
        return
      }
      this.admit(command)
    })
  }

  private command(id: string, type: Command['type'], waiters: Waiter[]): Command {
    return { id, type, waiters, sequence: ++this.sequence, enqueuedAt: performance.now() }
  }

  private admit(command: Command): void {
    if (this.closing) {
      this.drop(command, new Error('Audit writer is closing'))
      return
    }
    if (this.queue.length >= QUEUE_CAPACITY) {
      const error = new Error('Audit write queue full')
      if (command.type === 'insert') this.rememberFailedInsert(command.id, error)
      this.drop(command, error)
      return
    }
    this.queue.push(command)
    this.wake?.()
  }

  private foldOutcome(log: AuditLog, update: UpdateAuditLogInternalDto): AuditLog {
    return new AuditLog({
      ...log,
      statusCode: update.statusCode ?? log.statusCode,
      errorMessage: update.errorMessage ?? log.errorMessage,
      targetId: update.targetId ?? log.targetId,
      organizationId: update.organizationId ?? log.organizationId,
      metadata: update.metadata ? { ...log.metadata, ...update.metadata } : log.metadata,
    })
  }

  private async drain(): Promise<void> {
    while (!this.closing || this.queue.length) {
      if (!this.queue.length) {
        await new Promise<void>((resolve) => {
          const timer = setTimeout(resolve, IDLE_WAIT_MS)
          timer.unref()
          this.wake = () => {
            clearTimeout(timer)
            this.wake = undefined
            resolve()
          }
        })
        continue
      }
      const batch = this.queue.splice(0, BATCH_SIZE)
      this.inflight = batch
      const started = performance.now()
      await this.flush(batch)
      const size = batch.reduce((count, command) => count + command.waiters.length, 0)
      const latencyMs = performance.now() - started
      this.flushSize.record(size)
      this.flushLatency.record(latencyMs)
      this.report?.({ type: 'flush', size, latencyMs })
      this.inflight = []
    }
  }

  private async flush(batch: Command[]): Promise<void> {
    const controller = new AbortController()
    const remaining = new Set(batch)
    this.activeController = controller
    try {
      await this.withConnection(controller, async (query) => {
        for (const group of this.plan(batch)) {
          const commands = this.unsuppressed(group)
          try {
            if (commands.length) {
              const { sql, params } = this.statement(group[0].type, commands)
              const result = await query(sql, params)
              this.succeed(group[0].type, commands, result)
            }
          } catch (cause) {
            const error = cause instanceof Error ? cause : new Error(String(cause))
            this.failures.add(1, { type: group[0].type })
            this.report?.({ type: 'statement-failure', commandType: group[0].type })
            this.logger.error(
              `Audit ${group[0].type} statement failed for ${commands.length} commands: ${error.message}`,
            )
            // Abort paths rethrow unsettled: withConnection maps timeout codes
            // once and the outer catch settles every remaining command with
            // the same mapped error instead of per-group driver messages.
            if (this.shouldAbortFlush(error, controller)) throw error
            // A single poisoned row must not take its batch mates down: retry
            // deterministic data/constraint failures row by row.
            if (commands.length > 1 && this.isRowLevelError(error)) {
              await this.isolateRows(group[0].type, commands, query, controller)
            } else {
              this.fail(commands, this.sanitizeError(error))
            }
          } finally {
            // Settled commands leave `remaining` here; an aborted flush keeps
            // its unsettled commands for the outer catch to settle once.
            group.forEach((command) => {
              if (command.settled) remaining.delete(command)
            })
            this.inflight = this.inflight.filter((command) => !group.includes(command))
          }
        }
      })
    } catch (cause) {
      this.fail([...remaining], this.sanitizeError(cause instanceof Error ? cause : new Error(String(cause))))
    } finally {
      this.activeController = undefined
    }
  }

  /**
   * True when the flush must stop now: the deadline or shutdown abort fired, the
   * statement hit its PostgreSQL deadline (mapped once by withConnection), or the
   * connection is gone. Lock timeouts (55P03) end the flush for the same reason —
   * the remaining budget cannot absorb another contended group.
   */
  private shouldAbortFlush(error: Error, controller: AbortController): boolean {
    if (controller.signal.aborted || error instanceof ServiceUnavailableException) return true
    const code = (error as { driverError?: { code?: unknown }; code?: unknown }).driverError?.code ?? error['code']
    return this.isFatalConnectionError(error) || code === '57014' || code === '55P03'
  }

  /** SQLSTATE classes for malformed data and constraint violations, safe to retry row by row. */
  private isRowLevelError(error: Error): boolean {
    const code = (error as { driverError?: { code?: unknown }; code?: unknown }).driverError?.code ?? error['code']
    return typeof code === 'string' && /^(22|23)/.test(code)
  }

  /** Connection-class SQLSTATEs and transport errors where the client is no longer trustworthy. */
  private isFatalConnectionError(error: Error): boolean {
    const code = (error as { driverError?: { code?: unknown }; code?: unknown }).driverError?.code ?? error['code']
    return (
      (typeof code === 'string' && /^(08|57)/.test(code)) ||
      ['ECONNRESET', 'EPIPE', 'ECONNREFUSED'].includes(code as string) ||
      /terminating connection|connection terminated|server closed/i.test(error.message)
    )
  }

  // Waiters reject with the message only: a driver error carries the parameters
  // of the whole multi-row statement, including other tenants' audit fields.
  private sanitizeError(cause: unknown): Error {
    return cause instanceof Error ? new Error(cause.message) : new Error(String(cause))
  }

  private async isolateRows(
    type: Command['type'],
    commands: Command[],
    query: Query,
    controller: AbortController,
  ): Promise<void> {
    for (const command of commands) {
      try {
        const { sql, params } = this.statement(type, [command])
        this.succeed(type, [command], await query(sql, params))
      } catch (cause) {
        const error = cause instanceof Error ? cause : new Error(String(cause))
        // A disconnect or deadline mid-fallback ends the flush; the outer
        // catch settles the rest of the batch once.
        if (this.shouldAbortFlush(error, controller)) throw error
        this.failures.add(1, { type })
        this.report?.({ type: 'statement-failure', commandType: type })
        this.fail([command], this.sanitizeError(error))
      }
    }
  }

  private plan(batch: Command[]): Command[][] {
    const previous = new Map<string, Command>()
    const skipped = new Set<Command>()
    for (const command of batch) {
      const prior = previous.get(command.id)
      if (command.type === 'lease' && !command.initial && prior?.type === 'lease' && !prior.initial) {
        command.waiters.push(...prior.waiters)
        // Detach the folded command's waiters and settle it: a later failure
        // must settle each waiter exactly once and count it exactly once.
        prior.waiters = []
        prior.settled = true
        skipped.add(prior)
        this.folded.add(1, { type: 'lease' })
        this.report?.({ type: 'folded', foldType: 'lease', count: 1 })
      }
      previous.set(command.id, command)
    }
    const groups: Command[][] = []
    for (const type of ['insert', 'lease', 'complete-handler', 'complete-response'] as const) {
      for (const initial of type === 'lease' ? [true, false] : [undefined]) {
        const commands = batch.filter(
          (command) => !skipped.has(command) && command.type === type && command.initial === initial,
        )
        if (commands.length) groups.push(commands)
      }
    }
    return groups
  }

  private unsuppressed(commands: Command[]): Command[] {
    return commands.filter((command) => {
      const error = this.failedInserts.get(command.id)
      if (!error || command.type === 'insert') return true
      if (command.type.startsWith('complete')) this.failedInserts.delete(command.id)
      this.drop(command, error)
      return false
    })
  }

  // PostgreSQL text and jsonb values cannot contain NUL. User-controlled audit
  // fields (URL targets, metadata) can carry them, and one bad value used to
  // poison the whole multi-row statement.
  private static sanitizedText(value: unknown): unknown {
    return typeof value === 'string' ? value.replace(NUL_PATTERN, '') : value
  }

  private static sanitizedMetadata(metadata: unknown): unknown {
    if (typeof metadata === 'string') return metadata.replace(NUL_PATTERN, '')
    if (Array.isArray(metadata)) return metadata.map((item) => AuditWriteBatcher.sanitizedMetadata(item))
    if (metadata && typeof metadata === 'object') {
      return Object.fromEntries(
        Object.entries(metadata).map(([key, value]) => [
          // Request handlers can reflect user-controlled keys (env, webhook
          // payloads); jsonb rejects NUL in keys just like in values.
          key.replace(NUL_PATTERN, ''),
          AuditWriteBatcher.sanitizedMetadata(value),
        ]),
      )
    }
    return metadata
  }

  private statement(type: Command['type'], commands: Command[]): { sql: string; params: unknown[] } {
    if (type === 'insert') {
      const logs = commands.map(({ log }) => {
        if (!log) throw new Error('INSERT command is missing its audit payload')
        return log
      })
      const params = logs.flatMap((log) => [
        log.id,
        AuditWriteBatcher.sanitizedText(log.actorId),
        AuditWriteBatcher.sanitizedText(log.actorEmail),
        AuditWriteBatcher.sanitizedText(log.organizationId ?? null),
        AuditWriteBatcher.sanitizedText(log.action),
        AuditWriteBatcher.sanitizedText(log.targetType ?? null),
        AuditWriteBatcher.sanitizedText(log.targetId ?? null),
        log.statusCode ?? null,
        AuditWriteBatcher.sanitizedText(log.errorMessage ?? null),
        AuditWriteBatcher.sanitizedText(log.ipAddress ?? null),
        AuditWriteBatcher.sanitizedText(log.userAgent ?? null),
        AuditWriteBatcher.sanitizedText(log.source ?? null),
        AuditWriteBatcher.sanitizedMetadata(log.metadata ?? null),
        log.createdAt,
      ])
      const values = commands.map((_, i) => `(${Array.from({ length: 14 }, (_, j) => `$${i * 14 + j + 1}`).join(',')})`)
      return {
        sql: `INSERT INTO audit_log (id, "actorId", "actorEmail", "organizationId", action, "targetType", "targetId", "statusCode", "errorMessage", "ipAddress", "userAgent", source, metadata, "createdAt") VALUES ${values.join(',')}`,
        params,
      }
    }
    const width = type === 'lease' ? 1 : 6
    const casts = ['::uuid', '::integer', '::text', '::text', '::text', '::jsonb']
    const values = commands.map(
      (_, i) => `(${Array.from({ length: width }, (_, j) => `$${i * width + j + 1}${casts[j]}`).join(',')})`,
    )
    if (type === 'lease') {
      return {
        sql: `UPDATE audit_log AS log SET "leaseExpiresAt" = clock_timestamp() + interval '5 minutes'
          FROM (VALUES ${values.join(',')}) AS command(id)
          WHERE log.id = command.id AND log."statusCode" IS NULL
          ${commands[0].initial ? '' : 'AND log."leaseExpiresAt" > clock_timestamp()'} RETURNING log.id`,
        params: commands.map((command) => command.id),
      }
    }
    const updates = commands.map(({ update }) => {
      if (!update) throw new Error('Completion command is missing its update payload')
      return update
    })
    const params = commands.flatMap((command, index) => [
      command.id,
      AuditWriteBatcher.sanitizedText(updates[index].statusCode ?? null),
      AuditWriteBatcher.sanitizedText(updates[index].errorMessage ?? null),
      AuditWriteBatcher.sanitizedText(updates[index].targetId ?? null),
      AuditWriteBatcher.sanitizedText(updates[index].organizationId ?? null),
      AuditWriteBatcher.sanitizedMetadata(updates[index].metadata ?? null),
    ])
    return {
      sql: `UPDATE audit_log AS log SET "statusCode" = command.status_code,
        "errorMessage" = COALESCE(command.error_message, log."errorMessage"),
        "targetId" = COALESCE(command.target_id, log."targetId"),
        "organizationId" = COALESCE(command.organization_id, log."organizationId"),
        metadata = CASE WHEN command.metadata IS NULL THEN log.metadata
          ELSE COALESCE(log.metadata, '{}'::jsonb) || command.metadata END
        ${type === 'complete-response' ? ', "leaseExpiresAt" = NULL' : ''}
        FROM (VALUES ${values.join(',')}) AS command(id, status_code, error_message, target_id, organization_id, metadata)
        WHERE log.id = command.id AND log."statusCode" IS NULL
        ${type === 'complete-response' ? 'AND log."leaseExpiresAt" > clock_timestamp()' : ''} RETURNING log.*`,
      params,
    }
  }

  private succeed(type: Command['type'], commands: Command[], result: any): void {
    if (type === 'insert') {
      for (const command of commands) {
        command.settled = true
        command.waiters.forEach((waiter) => waiter.resolve())
        if (command.terminal && this.configService.get('audit.consoleLogEnabled')) {
          this.logger.log(`AUDIT_ENTRY: ${JSON.stringify(command.log)}`)
        }
      }
      return
    }
    const rows = Array.isArray(result?.[0]) ? result[0] : (result ?? [])
    const completed = new Set(rows.map((row) => row.id))
    for (const command of commands) {
      if (command.settled) continue
      if (!completed.has(command.id)) {
        this.fail([command], new Error(type === 'lease' ? 'Pending audit lease lost' : 'Pending audit log not found'))
        continue
      }
      command.settled = true
      command.waiters.forEach((waiter) => waiter.resolve())
      if (type.startsWith('complete') && this.configService.get('audit.consoleLogEnabled')) {
        const row = rows.find((row) => row.id === command.id)
        delete row.leaseExpiresAt
        this.logger.log(`AUDIT_ENTRY: ${JSON.stringify(row)}`)
      }
    }
  }

  private fail(commands: Command[], error: Error): void {
    for (const command of commands) {
      if (command.settled) continue
      if (command.type === 'insert' && !command.terminal) {
        this.rememberFailedInsert(command.id, new Error('Audit initial INSERT failed', { cause: error }))
      }
      if (command.type.startsWith('complete')) this.failedInserts.delete(command.id)
      this.drop(command, error)
    }
  }

  // Completion commands may never arrive for a failed insert; bound the latch
  // so a sustained failure window cannot grow it without limit.
  private rememberFailedInsert(id: string, error: Error): void {
    if (this.failedInserts.size >= FAILED_INSERT_LIMIT) {
      const oldest = this.failedInserts.keys().next().value
      if (oldest !== undefined) this.failedInserts.delete(oldest)
    }
    this.failedInserts.set(id, error)
  }

  private drop(command: Command, error: Error): void {
    // Shutdown and flush failures can race on the same command; settle once.
    if (command.settled) return
    command.settled = true
    this.dropped.add(command.waiters.length, { type: command.type })
    this.report?.({ type: 'dropped', commandType: command.type, count: command.waiters.length })
    command.waiters.forEach((waiter) => waiter.reject(error))
  }

  private async withConnection(controller: AbortController, operation: (query: Query) => Promise<void>): Promise<void> {
    const deadlineAt = performance.now() + AUDIT_WRITE_TIMEOUT_MS
    const runner = this.auditLogRepository.manager.connection.createQueryRunner()
    let client: { end(): Promise<void>; connection: { stream: { destroy(): void } } } | undefined
    let timer: ReturnType<typeof setTimeout>
    // Deliberate cancellation (deadline or shutdown abort) must go through the
    // real client shutdown path; a bare stream destroy reads to pg as an
    // unexpected disconnect and poisons the client.
    let tornDown = false
    const teardown = () => {
      if (tornDown || !client) return
      tornDown = true
      void client.end().catch(() => undefined)
      client.connection.stream.destroy()
    }
    const onAbort = () => teardown()
    controller.signal.addEventListener('abort', onAbort, { once: true })
    const deadline = new Promise<never>((_, reject) => {
      timer = setTimeout(() => {
        const error = new ServiceUnavailableException('Audit write deadline exceeded')
        controller.abort(error)
        teardown()
        reject(error)
      }, AUDIT_WRITE_TIMEOUT_MS)
      timer.unref()
    })
    const work = (async () => {
      let previous = { statementTimeout: '0', lockTimeout: '0' }
      // Only touch the session settings again if the audit ones were written;
      // a failure before that must leave the connection exactly as found.
      let mutated = false
      try {
        client = await runner.connect()
        controller.signal.throwIfAborted()
        previous = await this.readSessionTimeouts(runner)
        const remaining = remainingAuditTime(deadlineAt)
        await runner.query("SELECT set_config('statement_timeout', $1, false), set_config('lock_timeout', $2, false)", [
          `${remaining}ms`,
          `${Math.min(remaining, 1000)}ms`,
        ])
        mutated = true
        await operation(async (sql, params) => {
          controller.signal.throwIfAborted()
          remainingAuditTime(deadlineAt)
          return runner.query(sql, params)
        })
      } catch (error) {
        const code = error?.driverError?.code ?? error?.code
        if (code === '57014' || code === '55P03') {
          throw new ServiceUnavailableException('Audit database operation timed out', { cause: error })
        }
        throw error
      } finally {
        try {
          if (client && mutated && !controller.signal.aborted) {
            // Session-local settings outlive the checkout on a shared pool, so
            // bring back whatever the connection had instead of assuming zeroes.
            await runner.query(
              "SELECT set_config('statement_timeout', $1, false), set_config('lock_timeout', $2, false)",
              [previous.statementTimeout, previous.lockTimeout],
            )
          }
        } catch (restoreError) {
          // A shared connection whose timeouts could not be restored must not
          // return to the pool looking healthy; kill it so the pool discards it.
          this.logger.error(
            `Failed to restore audit session timeouts, discarding the connection: ${restoreError?.['message'] ?? restoreError}`,
          )
          teardown()
        } finally {
          if (client) await runner.release()
        }
      }
    })()
    try {
      await Promise.race([work, deadline])
    } finally {
      clearTimeout(timer)
      controller.signal.removeEventListener('abort', onAbort)
    }
  }

  private async readSessionTimeouts(runner: { query(sql: string, params?: unknown[]): Promise<unknown> }): Promise<{
    statementTimeout: string
    lockTimeout: string
  }> {
    const result = await runner.query(
      "SELECT current_setting('statement_timeout') AS statement_timeout, current_setting('lock_timeout') AS lock_timeout",
    )
    const rows = (Array.isArray((result as unknown[])?.[0]) ? (result as unknown[])[0] : (result ?? [])) as Array<
      Record<string, string | undefined>
    >
    const row = rows[0] ?? {}
    return { statementTimeout: row.statement_timeout ?? '0', lockTimeout: row.lock_timeout ?? '0' }
  }

  onApplicationShutdown(): Promise<void> {
    if (this.shutdownPromise) return this.shutdownPromise
    this.closing = true
    this.wake?.()
    if (!this.drainPromise) return Promise.resolve()
    let timer: ReturnType<typeof setTimeout>
    const timeout = new Promise<void>((resolve) => {
      timer = setTimeout(() => {
        const error = new Error('Audit shutdown drain deadline exceeded')
        this.activeController?.abort(error)
        this.fail([...this.inflight, ...this.queue], error)
        this.inflight = []
        this.queue.length = 0
        resolve()
      }, SHUTDOWN_DRAIN_MS)
      timer.unref()
    })
    this.shutdownPromise = Promise.race([this.drainPromise, timeout]).finally(() => clearTimeout(timer))
    return this.shutdownPromise
  }
}
