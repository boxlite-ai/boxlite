/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { BeforeApplicationShutdown, Injectable, Logger, OnApplicationBootstrap } from '@nestjs/common'
import { Cron, CronExpression, Interval } from '@nestjs/schedule'
import axios from 'axios'
import { randomUUID } from 'node:crypto'
import { QueryFailedError } from 'typeorm'
import { Context } from '../../common/context/context'
import { PlatformReason } from '../../common/context/platform-reason.enum'
import { recordBusinessEvent } from '../../common/utils/business-event.util'
import { TypedConfigService } from '../../config/typed-config.service'
import { RedisLockLease, RedisLockProvider, withRedisLockLease } from '../common/redis-lock.provider'
import { BOX_WARM_POOL_UNASSIGNED_ORGANIZATION } from '../constants/box.constants'
import { BoxRepository } from '../repositories/box.repository'
import { billingAdmission } from './billing-admission'
import { BillingSnapshots, COLLECTION_LOCK, STOP_LOCK, StopBatch } from './billing-snapshots'
import { BoxService } from './box.service'

const REQUEST_TIMEOUT_MS = 10_000
const POLL_DELAY_MS = 30_000
const STOP_WINDOW_MS = 30_000
type Position = [number, string]

function comparePosition(left: Position, right: Position): number {
  return left[0] - right[0] || (left[1] < right[1] ? -1 : left[1] > right[1] ? 1 : 0)
}

type BillingState = {
  organizationId: string
  billingState: 'POSITIVE' | 'ZERO' | 'NEGATIVE' | 'ERROR'
  evaluatedAt: string
  errorCode?: string
}

function isBillingState(value: unknown): value is BillingState {
  if (!value || typeof value !== 'object') return false
  const state = value as Record<string, unknown>
  return (
    typeof state.organizationId === 'string' &&
    state.organizationId.length > 0 &&
    ['POSITIVE', 'ZERO', 'NEGATIVE', 'ERROR'].includes(state.billingState as string) &&
    typeof state.evaluatedAt === 'string' &&
    Number.isFinite(Date.parse(state.evaluatedAt)) &&
    (state.billingState === 'ERROR' ? typeof state.errorCode === 'string' : state.errorCode === undefined)
  )
}

function failureReason(error: unknown): string {
  if (error instanceof QueryFailedError && error.driverError.code === '55P03') return 'lock_timeout'
  if (axios.isAxiosError(error))
    return error.response ? `HTTP ${error.response.status}` : (error.code ?? 'transport_error')
  return error instanceof Error ? error.name : 'unknown_error'
}

@Injectable()
export class BoxBillingStateService implements BeforeApplicationShutdown, OnApplicationBootstrap {
  private readonly logger = new Logger(BoxBillingStateService.name)
  private readonly shutdown = new AbortController()
  private collecting?: Promise<void>
  private stopping?: Promise<void>
  private refreshing?: Promise<void>
  private version?: string
  private timer?: ReturnType<typeof setTimeout>
  private nextPollAt = 0

  constructor(
    private readonly config: TypedConfigService,
    private readonly boxRepository: BoxRepository,
    private readonly boxService: BoxService,
    private readonly locks: RedisLockProvider,
    private readonly snapshots: BillingSnapshots,
  ) {}

  async onApplicationBootstrap(): Promise<void> {
    if (this.config.get('skipConnections')) return
    await this.refresh()
    if (
      this.config.get('billingApiUrl') &&
      !this.config.get('disableCronJobs') &&
      !this.config.get('maintananceMode')
    ) {
      void this.scheduleCollection()
    }
  }

  private async scheduleCollection(): Promise<void> {
    await this.reconcile()
    if (!this.shutdown.signal.aborted) {
      this.timer = setTimeout(() => void this.scheduleCollection(), Math.max(0, this.nextPollAt - Date.now()))
      this.timer.unref()
    }
  }

  async beforeApplicationShutdown(): Promise<void> {
    this.shutdown.abort()
    clearTimeout(this.timer)
    await Promise.all([this.collecting, this.stopping, this.refreshing])
  }

  @Interval(5_000)
  async refresh(): Promise<void> {
    if (this.config.get('skipConnections') || this.shutdown.signal.aborted || this.refreshing) return this.refreshing
    this.refreshing = this.snapshots
      .admission(this.version)
      .then((snapshot) => {
        if (!snapshot || this.shutdown.signal.aborted) return
        if (snapshot !== 'unchanged') {
          billingAdmission.replace(snapshot.negativeOrganizationIds)
          this.version = snapshot.version
        }
        this.logger.debug({
          event: 'billing_admission_checked',
          version: this.version,
          checkedAt: new Date().toISOString(),
        })
      })
      .catch((error) => this.logger.warn({ event: 'billing_admission_refresh_failed', reason: failureReason(error) }))
    try {
      await this.refreshing
    } finally {
      this.refreshing = undefined
    }
  }

  async reconcile(): Promise<void> {
    if (!this.config.get('billingApiUrl') || this.shutdown.signal.aborted || this.collecting) return this.collecting
    this.nextPollAt = Date.now() + 1_000
    this.collecting = this.poll().catch((error) =>
      this.logger.error({ event: 'billing_poll_failed', reason: failureReason(error) }),
    )
    try {
      await this.collecting
    } finally {
      this.collecting = undefined
    }
  }

  private async leased(
    key: string,
    work: (lease: RedisLockLease, signal: AbortSignal) => Promise<void>,
  ): Promise<void> {
    const lease = await this.locks.acquireLease(
      key,
      30,
      AbortSignal.any([this.shutdown.signal, AbortSignal.timeout(1_000)]),
    )
    if (!lease) return
    await withRedisLockLease(
      lease,
      async (leaseSignal) => {
        const signal = AbortSignal.any([leaseSignal, this.shutdown.signal])
        signal.throwIfAborted()
        await work(lease, signal)
      },
      (error) => this.logger.error({ event: 'billing_lock_release_failed', reason: failureReason(error) }),
    )
  }

  private async poll(): Promise<void> {
    const url = this.config.get('usageExport.url')
    const token = this.config.get('usageExport.token')
    if (!url || !token) throw new Error('Internal service URL and authentication are required')
    await this.leased(COLLECTION_LOCK, async (lease, signal) => {
      const due = await this.snapshots.nextPollAt()
      if (due > Date.now()) {
        this.nextPollAt = due
        return
      }
      signal.throwIfAborted()
      const startedAt = Date.now()
      let data: unknown
      try {
        const response = await axios.get<unknown>(`${url}/internal/billing-states`, {
          headers: { authorization: `Bearer ${token}` },
          timeout: REQUEST_TIMEOUT_MS,
          maxRedirects: 0,
          signal: AbortSignal.any([signal, AbortSignal.timeout(REQUEST_TIMEOUT_MS)]),
        })
        data = response.data
      } finally {
        this.nextPollAt = Date.now() + POLL_DELAY_MS
        // Even a failed request sets the shared retry time for the next lease owner.
        await lease.publish({ nextPollAt: String(this.nextPollAt) })
      }
      signal.throwIfAborted()
      if (!Array.isArray(data)) {
        this.logger.error({ event: 'billing_state_failed', reason: 'invalid_response' })
        return
      }
      const observedAt = new Date(this.nextPollAt - POLL_DELAY_MS).toISOString()
      const batch: StopBatch = { id: randomUUID(), startedAt, observedAt, negative: [] }
      const recovered: string[] = []
      let invalidCount = 0
      for (const row of data) {
        if (!isBillingState(row)) {
          invalidCount++
          this.logger.error({ event: 'billing_state_failed', reason: 'invalid_response' })
        } else if (row.billingState === 'ERROR') {
          this.logger.error({
            event: 'billing_state_unavailable',
            organizationId: row.organizationId,
            errorCode: row.errorCode,
          })
        } else if (row.organizationId !== BOX_WARM_POOL_UNASSIGNED_ORGANIZATION) {
          if (row.billingState === 'NEGATIVE') batch.negative.push([row.organizationId, row.evaluatedAt])
          else recovered.push(row.organizationId)
        }
      }
      const changes = await this.snapshots.publish(lease, batch, recovered, this.nextPollAt)
      for (const [name, organizationIds] of [
        ['org.balance_exhausted', changes.exhausted],
        ['org.balance_restored', changes.restored],
      ] as const) {
        for (const organizationId of organizationIds) {
          recordBusinessEvent({ name, outcome: 'success', correlationId: organizationId, organizationId })
        }
      }
      this.logger.log({
        event: 'billing_poll_completed',
        durationMs: this.nextPollAt - POLL_DELAY_MS - startedAt,
        orgCount: data.length,
        invalidCount,
        lastSuccessfulAt: observedAt,
      })
    })
  }

  @Cron(CronExpression.EVERY_5_SECONDS, { name: STOP_LOCK, waitForCompletion: true })
  async sweep(): Promise<void> {
    if (!this.config.get('billingApiUrl') || this.shutdown.signal.aborted || this.stopping) return this.stopping
    this.stopping = this.leased(STOP_LOCK, async (lease, signal) => {
      const batch = await this.snapshots.pendingBatch()
      if (!batch) return
      if (batch.negative.length && Date.now() - batch.startedAt < STOP_WINDOW_MS) {
        await this.stopBoxes(batch, lease, signal)
      }
      await lease.publish({ completedBatch: batch.id })
    }).catch((error) => this.logger.error({ event: 'billing_sweep_failed', reason: failureReason(error) }))
    try {
      await this.stopping
    } finally {
      this.stopping = undefined
    }
  }

  private async stopBoxes(batch: StopBatch, lease: RedisLockLease, signal: AbortSignal): Promise<void> {
    const states = new Map(batch.negative)
    const boxes = await this.boxRepository.findRunningForStop([...states.keys()])
    const ordered = boxes
      .map((box) => ({ box, position: [box.createdAt.getTime(), box.id] as Position }))
      .sort((left, right) => comparePosition(left.position, right.position))
    const cursor = ordered.length ? await lease.readCheckpoint() : null
    const previous: Position | undefined = cursor ? JSON.parse(cursor) : undefined
    const start = previous
      ? Math.max(
          0,
          ordered.findIndex(({ position }) => comparePosition(position, previous) > 0),
        )
      : 0
    let lastAttempted: Position | undefined
    let failureCount = 0
    let stopAcceptedCount = 0
    try {
      for (const { box, position } of [...ordered.slice(start), ...ordered.slice(0, start)]) {
        const evaluatedAt = states.get(box.organizationId)
        if (!evaluatedAt) continue
        if ((await this.snapshots.currentBatchId()) !== batch.id) break
        signal.throwIfAborted()
        const stopStartedAt = Date.now()
        if (stopStartedAt - batch.startedAt >= STOP_WINDOW_MS) {
          this.logger.warn({ event: 'billing_snapshot_expired', ageMs: stopStartedAt - batch.startedAt })
          break
        }
        const evidence = {
          boxId: box.id,
          organizationId: box.organizationId,
          billingState: 'NEGATIVE',
          evaluatedAt,
          observedAt: batch.observedAt,
        }
        lastAttempted = position
        try {
          await this.boxService.stop(
            box.id,
            box.organizationId,
            Context.platform(PlatformReason.BILLING_NEGATIVE, { lockTimeoutMs: 500 }),
          )
          stopAcceptedCount++
          this.logger.log({ event: 'billing_stop_accepted', ...evidence, durationMs: Date.now() - stopStartedAt })
        } catch (error) {
          failureCount++
          this.logger.warn({ event: 'billing_stop_failed', ...evidence, reason: failureReason(error) })
        }
      }
    } finally {
      if (lastAttempted) await lease.saveCheckpoint(JSON.stringify(lastAttempted))
    }
    const durationMs = Date.now() - batch.startedAt
    this.logger.log({ event: 'billing_sweep_completed', failureCount, stopAcceptedCount, durationMs })
    if (durationMs > 120_000) this.logger.warn({ event: 'billing_sweep_slow', durationMs, budgetMs: 120_000 })
  }
}
