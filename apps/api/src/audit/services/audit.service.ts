/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import {
  Inject,
  Injectable,
  Logger,
  NotFoundException,
  OnApplicationBootstrap,
  Optional,
  ServiceUnavailableException,
} from '@nestjs/common'
import { InjectRepository } from '@nestjs/typeorm'
import { Cron, CronExpression, SchedulerRegistry } from '@nestjs/schedule'
import { metrics } from '@opentelemetry/api'
import { LessThan, Repository, IsNull, Not } from 'typeorm'
import { CreateAuditLogInternalDto } from '../dto/create-audit-log-internal.dto'
import { UpdateAuditLogInternalDto } from '../dto/update-audit-log-internal.dto'
import { AuditLog } from '../entities/audit-log.entity'
import { PaginatedList } from '../../common/interfaces/paginated-list.interface'
import { TypedConfigService } from '../../config/typed-config.service'
import { RedisLockProvider, withRedisLockLease } from '../../box/common/redis-lock.provider'
import { AUDIT_LOG_PUBLISHER, AUDIT_STORAGE_ADAPTER } from '../constants/audit-tokens'
import { AuditLogStorageAdapter } from '../interfaces/audit-storage.interface'
import { AuditLogPublisher } from '../interfaces/audit-publisher.interface'
import { AuditLogFilter } from '../interfaces/audit-filter.interface'
import { DistributedLock } from '../../common/decorators/distributed-lock.decorator'
import { WithInstrumentation } from '../../common/decorators/otel.decorator'
import { LogExecution } from '../../common/decorators/log-execution.decorator'
import { AUDIT_WRITE_TIMEOUT_MS, remainingAuditTime } from '../audit-write-deadline'
import { AuditWriteBatcher } from './audit-write-batcher'
import { AuditWriteWorker } from './audit-write-worker'
import { AuditWriteSink } from './audit-write.types'

export interface PendingAuditLease {
  signal: AbortSignal
  ready: Promise<void>
  complete(result: UpdateAuditLogInternalDto): Promise<void>
}

@Injectable()
export class AuditService implements OnApplicationBootstrap {
  private readonly logger = new Logger(AuditService.name)
  private readonly reconciledUnknown = metrics.getMeter('').createCounter('audit_reconciled_unknown_total', {
    description: 'Pending audit rows reconciled to unknown outcome',
  })

  constructor(
    @InjectRepository(AuditLog)
    private readonly auditLogRepository: Repository<AuditLog>,
    private readonly configService: TypedConfigService,
    private readonly redisLockProvider: RedisLockProvider,
    private readonly schedulerRegistry: SchedulerRegistry,
    @Inject(AUDIT_STORAGE_ADAPTER)
    private readonly auditStorageAdapter: AuditLogStorageAdapter,
    @Optional()
    @Inject(AUDIT_LOG_PUBLISHER)
    private readonly auditLogPublisher?: AuditLogPublisher,
    @Optional()
    private readonly auditWriteBatcher?: AuditWriteBatcher,
    @Optional()
    private readonly auditWriteWorker?: AuditWriteWorker,
  ) {}

  get asyncWritesEnabled(): boolean {
    return this.configService.get('audit.asyncWritesEnabled')
  }

  private get writeBatchingEnabled(): boolean {
    return this.asyncWritesEnabled && this.configService.get('audit.writeBatchingEnabled')
  }

  private asyncWriter(): AuditWriteSink | undefined {
    if (!this.writeBatchingEnabled) return undefined
    if (this.auditWriteWorker && this.configService.get('audit.consumerThreadEnabled')) return this.auditWriteWorker
    return this.auditWriteBatcher
  }

  onApplicationBootstrap() {
    const auditConfig = this.configService.get('audit')

    // Enable publish cron job if publish is enabled
    if (auditConfig.publish.enabled) {
      this.schedulerRegistry.getCronJob('publish-audit-logs').start()
      return
    }

    // Enable cleanup cron job if retention days is configured and publish is disabled
    if (auditConfig.retentionDays && auditConfig.retentionDays > 0) {
      this.schedulerRegistry.getCronJob('cleanup-old-audit-logs').start()
    }

    const batchSize = this.configService.getOrThrow('audit.publish.batchSize')

    if (batchSize > 50000) {
      throw new Error('Audit publish batch size cannot be greater than 50000')
    }
  }

  @WithInstrumentation('audit.create')
  async createLog(
    createDto: CreateAuditLogInternalDto | AuditLog,
    timeoutMs?: number,
    withInitialLease = false,
  ): Promise<AuditLog> {
    const auditLog = createDto instanceof AuditLog ? createDto : new AuditLog(createDto)
    // A pending row's first lease rides in its INSERT instead of a separate UPDATE.
    const values = withInitialLease
      ? { ...auditLog, leaseExpiresAt: () => "clock_timestamp() + interval '5 minutes'" }
      : auditLog

    await this.writeWithDeadline(timeoutMs, (repository) => repository.insert(values))
    if (auditLog.statusCode !== undefined && this.configService.get('audit.consoleLogEnabled')) {
      this.logger.log(`AUDIT_ENTRY: ${JSON.stringify(auditLog)}`)
    }
    return auditLog
  }

  createLogAsync(auditLog: AuditLog, timeoutMs: number): Promise<AuditLog> {
    const writer = this.asyncWriter()
    if (writer) return writer.insert(auditLog).then(() => auditLog)
    return this.createLog(auditLog, timeoutMs)
  }

  updateLogAsync(id: string, updateDto: UpdateAuditLogInternalDto, pending: Promise<unknown>): Promise<void> {
    const writer = this.asyncWriter()
    if (writer) return writer.completeHandler(id, updateDto)
    return pending.then(() => this.updateLog(id, updateDto, AUDIT_WRITE_TIMEOUT_MS)).then(() => undefined)
  }

  @WithInstrumentation('audit.update')
  async updateLog(id: string, updateDto: UpdateAuditLogInternalDto, timeoutMs?: number): Promise<AuditLog> {
    const updated = await this.writeWithDeadline(timeoutMs, async (repository, signal) => {
      const auditLog = await repository.findOne({ where: { id } })
      signal?.throwIfAborted()
      if (!auditLog) {
        throw new NotFoundException(`Audit log with ID ${id} not found`)
      }

      if (updateDto.statusCode !== undefined) {
        auditLog.statusCode = updateDto.statusCode
      }

      if (updateDto.errorMessage) {
        auditLog.errorMessage = updateDto.errorMessage
      }

      if (updateDto.targetId) {
        auditLog.targetId = updateDto.targetId
      }

      if (updateDto.organizationId) {
        auditLog.organizationId = updateDto.organizationId
      }

      if (updateDto.metadata !== undefined) {
        auditLog.metadata = { ...auditLog.metadata, ...updateDto.metadata }
      }

      if (timeoutMs === undefined && this.configService.get('audit.consoleLogEnabled')) {
        this.logger.log(`AUDIT_ENTRY: ${JSON.stringify(auditLog)}`)
      }

      return repository.save(auditLog)
    })
    if (timeoutMs !== undefined && this.configService.get('audit.consoleLogEnabled')) {
      this.logger.log(`AUDIT_ENTRY: ${JSON.stringify(updated)}`)
    }
    return updated
  }

  @WithInstrumentation('audit.pending_lease')
  async keepPendingLogAlive(id: string): Promise<PendingAuditLease> {
    // The pending row's INSERT carried its first lease, so only the periodic
    // renewals remain to arm.
    const lease = this.leasePendingLog(id, AUDIT_WRITE_TIMEOUT_MS, Promise.resolve(), true)
    await lease.ready
    return lease
  }

  /**
   * Arms the lease of a pending row. `pending` is the write that makes the row
   * exist. A row leased by its INSERT (`leasedByInsert`) needs no separate
   * first lease; an asynchronously written row does, because the batcher's
   * INSERT carries none. `ready` settles once the row exists and is leased.
   */
  leasePendingLog(
    id: string,
    initialTimeoutMs = AUDIT_WRITE_TIMEOUT_MS,
    pending: Promise<unknown> = Promise.resolve(),
    leasedByInsert = false,
  ): PendingAuditLease {
    const writer = this.asyncWriter()
    const controller = new AbortController()
    const renew = async (initial = false) => {
      if (writer) return writer.renewLease(id, initial)
      await this.writeWithDeadline(initial ? initialTimeoutMs : AUDIT_WRITE_TIMEOUT_MS, async (repository) => {
        const [rows] = await repository.query(
          `UPDATE audit_log SET "leaseExpiresAt" = clock_timestamp() + interval '5 minutes'
           WHERE id = $1 AND "statusCode" IS NULL
           ${initial ? '' : 'AND "leaseExpiresAt" > clock_timestamp()'} RETURNING id`,
          [id],
        )
        if (rows.length !== 1) throw new Error('Pending audit lease lost')
      })
    }

    let stopped = false
    let completion: Promise<void> | undefined
    let timer: ReturnType<typeof setTimeout> | undefined
    const firstLease = !leasedByInsert || writer ? (writer ? renew(true) : pending.then(() => renew(true))) : undefined
    let renewal = firstLease
    const ready = writer
      ? Promise.all([pending, firstLease ?? Promise.resolve()]).then(() => undefined)
      : (firstLease ?? pending).then(() => undefined)
    const schedule = () => {
      timer = setTimeout(() => {
        renewal = renew()
          .catch((error) => {
            stopped = true
            controller.abort(error)
          })
          .finally(() => {
            renewal = undefined
            if (!stopped) schedule()
          })
      }, 60_000)
      timer.unref()
    }
    ready.then(
      () => {
        renewal = undefined
        if (!stopped) schedule()
      },
      (error) => {
        stopped = true
        controller.abort(error)
      },
    )

    return {
      signal: controller.signal,
      ready,
      complete: (result) => {
        if (completion) return completion
        stopped = true
        if (timer) clearTimeout(timer)
        completion = writer
          ? writer.completeResponse(id, result)
          : ready.then(() => this.completePendingLog(id, result, renewal))
        return completion
      },
    }
  }

  @WithInstrumentation('audit.pending_lease_complete')
  private async completePendingLog(
    id: string,
    result: UpdateAuditLogInternalDto,
    renewal: Promise<void> | undefined,
  ): Promise<void> {
    await renewal
    const row = await this.writeWithDeadline(AUDIT_WRITE_TIMEOUT_MS, async (repository) => {
      // A late response must neither replace reconciliation nor recreate a published row.
      const [rows] = await repository.query(
        `UPDATE audit_log SET "statusCode" = $2, "errorMessage" = $3,
         "targetId" = COALESCE($4, "targetId"), "organizationId" = COALESCE($5, "organizationId"),
         "leaseExpiresAt" = NULL
         WHERE id = $1 AND "statusCode" IS NULL AND "leaseExpiresAt" > clock_timestamp()
         RETURNING *`,
        [id, result.statusCode, result.errorMessage ?? null, result.targetId ?? null, result.organizationId ?? null],
      )
      if (rows.length !== 1) throw new Error('Pending audit lease lost')
      return rows[0]
    })
    if (this.configService.get('audit.consoleLogEnabled')) {
      delete row.leaseExpiresAt
      this.logger.log(`AUDIT_ENTRY: ${JSON.stringify(row)}`)
    }
  }

  private async writeWithDeadline<T>(
    timeoutMs: number | undefined,
    operation: (repository: Repository<AuditLog>, signal?: AbortSignal) => Promise<T>,
  ): Promise<T> {
    if (timeoutMs === undefined) return operation(this.auditLogRepository)
    if (!Number.isSafeInteger(timeoutMs) || timeoutMs <= 0) throw new Error('Invalid audit write deadline')
    const deadlineAt = performance.now() + timeoutMs
    const runner = this.auditLogRepository.manager.connection.createQueryRunner()
    const controller = new AbortController()
    // pg's end() marks the client unusable; destroy also closes an idle transport.
    let client: { end(): Promise<void>; connection: { stream: { destroy(): void } } } | undefined
    let timer: ReturnType<typeof setTimeout>
    const deadline = new Promise<never>((_, reject) => {
      timer = setTimeout(() => {
        const error = new ServiceUnavailableException('Audit write deadline exceeded')
        controller.abort(error)
        if (client) {
          void client.end().catch(() => undefined)
          client.connection.stream.destroy()
        }
        reject(error)
      }, timeoutMs)
    })
    const work = (async () => {
      try {
        try {
          client = await runner.connect()
        } catch (cause) {
          throw new ServiceUnavailableException('Audit database connection unavailable', { cause })
        }
        controller.signal.throwIfAborted()
        remainingAuditTime(deadlineAt)
        await runner.startTransaction()
        controller.signal.throwIfAborted()
        const remainingMs = remainingAuditTime(deadlineAt)
        await runner.query("SELECT set_config('statement_timeout', $1, true), set_config('lock_timeout', $2, true)", [
          `${remainingMs}ms`,
          `${Math.min(remainingMs, 1000)}ms`,
        ])
        controller.signal.throwIfAborted()
        remainingAuditTime(deadlineAt)
        const result = await operation(runner.manager.getRepository(AuditLog), controller.signal)
        controller.signal.throwIfAborted()
        remainingAuditTime(deadlineAt)
        await runner.commitTransaction()
        controller.signal.throwIfAborted()
        return result
      } catch (error) {
        if (!controller.signal.aborted && runner.isTransactionActive) await runner.rollbackTransaction()
        const code = error?.driverError?.code ?? error?.code
        if (code === '57014' || code === '55P03') {
          throw new ServiceUnavailableException('Audit database operation timed out', { cause: error })
        }
        throw error
      } finally {
        // Releasing before connect settles makes TypeORM's later release a no-op.
        // The pool's finite acquisition timeout removes waiters even if no connection returns.
        if (client) await runner.release()
      }
    })()
    try {
      const result = await Promise.race([work, deadline])
      remainingAuditTime(deadlineAt)
      return result
    } finally {
      clearTimeout(timer)
    }
  }

  async getAllLogs(
    page = 1,
    limit = 10,
    filters?: AuditLogFilter,
    nextToken?: string,
  ): Promise<PaginatedList<AuditLog>> {
    return this.auditStorageAdapter.getAllLogs(page, limit, filters, nextToken)
  }

  async getOrganizationLogs(
    organizationId: string,
    page = 1,
    limit = 10,
    filters?: AuditLogFilter,
    nextToken?: string,
  ): Promise<PaginatedList<AuditLog>> {
    return this.auditStorageAdapter.getOrganizationLogs(organizationId, page, limit, filters, nextToken)
  }

  @Cron(CronExpression.EVERY_DAY_AT_2AM, {
    name: 'cleanup-old-audit-logs',
    waitForCompletion: true,
    disabled: true,
  })
  @DistributedLock()
  @LogExecution('cleanup-old-audit-logs')
  async cleanupOldAuditLogs(): Promise<void> {
    try {
      const retentionDays = this.configService.get('audit.retentionDays')
      if (!retentionDays) {
        return
      }

      const cutoffDate = new Date(Date.now() - retentionDays * 24 * 60 * 60 * 1000)
      this.logger.log(`Starting cleanup of audit logs older than ${retentionDays} days`)

      const deletedLogs = await this.auditLogRepository.delete({
        createdAt: LessThan(cutoffDate),
      })

      const totalDeleted = deletedLogs.affected

      this.logger.log(`Completed cleanup of audit logs older than ${retentionDays} days (${totalDeleted} logs deleted)`)
    } catch (error) {
      this.logger.error(`An error occurred during cleanup of old audit logs: ${error.message}`, error.stack)
    }
  }

  // Resolve dangling audit logs where status code is not set and created at is more than half an hour ago
  @Cron(CronExpression.EVERY_MINUTE, {
    name: 'resolve-dangling-audit-logs',
    waitForCompletion: true,
  })
  @WithInstrumentation()
  @LogExecution('resolve-dangling-audit-logs')
  async resolveDanglingLogs() {
    const lease = await this.redisLockProvider.acquireLease('lock:AuditService.resolveDanglingLogs', 30)
    if (!lease) return
    return withRedisLockLease(lease, async (signal) => {
      const started = Date.now()
      const cutoff = new Date(started - 30 * 60 * 1000)
      const consoleEnabled = this.configService.get('audit.consoleLogEnabled')
      let total = 0
      while (true) {
        signal.throwIfAborted()
        const logs: AuditLog[] = await this.auditLogRepository.manager.transaction(async (manager) => {
          await manager.query("SET LOCAL statement_timeout = '5s'")
          await manager.query("SET LOCAL lock_timeout = '1s'")
          signal.throwIfAborted()
          // Dedicated NULL -> unknown transition: raw SQL deliberately avoids the
          // per-entity subscriber while enforcing its immutability rule in SQL.
          return manager.query(
            `WITH pending AS (
          SELECT id FROM audit_log
          WHERE "statusCode" IS NULL AND "createdAt" < $1
            AND ("leaseExpiresAt" IS NULL OR "leaseExpiresAt" <= clock_timestamp())
          ORDER BY "createdAt" LIMIT 500 FOR UPDATE SKIP LOCKED
        ), updated AS (
          UPDATE audit_log AS log SET "statusCode" = 0
          FROM pending WHERE log.id = pending.id AND log."statusCode" IS NULL
            AND (log."leaseExpiresAt" IS NULL OR log."leaseExpiresAt" <= clock_timestamp())
          RETURNING ${consoleEnabled ? 'log.*' : 'log.id'}
        ) SELECT * FROM updated`,
            [cutoff],
          )
        })
        total += logs.length
        if (logs.length) this.reconciledUnknown.add(logs.length)
        if (consoleEnabled) {
          for (const log of logs) this.logger.log(`AUDIT_ENTRY: ${JSON.stringify(log)}`)
        }
        if (logs.length < 500) break
      }
      this.logger.debug(`Resolved ${total} dangling audit logs in ${Date.now() - started}ms`)
    })
  }

  @Cron(CronExpression.EVERY_SECOND, {
    name: 'publish-audit-logs',
    waitForCompletion: true,
    disabled: true,
  })
  @LogExecution('publish-audit-logs')
  @DistributedLock()
  @WithInstrumentation()
  async publishAuditLogs() {
    // Safeguard
    if (!this.auditLogPublisher) {
      this.logger.warn('Audit log publisher not configured, skipping publish')
      return
    }

    const auditLogs = await this.auditLogRepository.find({
      where: {
        statusCode: Not(IsNull()),
      },
      take: this.configService.getOrThrow('audit.publish.batchSize'),
      order: {
        createdAt: 'ASC',
      },
    })

    if (auditLogs.length === 0) {
      return
    }

    await this.auditLogPublisher.write(auditLogs)
    await this.auditLogRepository.delete(auditLogs.map((log) => log.id))
  }
}
