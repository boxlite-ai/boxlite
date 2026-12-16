/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Injectable, Logger, OnApplicationShutdown, ServiceUnavailableException } from '@nestjs/common'
import { OnEvent } from '@nestjs/event-emitter'
import { Cron, CronExpression } from '@nestjs/schedule'
import { randomUUID } from 'crypto'

import { BoxConflictError } from '../errors/box-conflict.error'
import { RunnerApiError } from '../errors/runner-api-error'
import { JobConflictError } from '../errors/job-conflict.error'
import { BoxState } from '../enums/box-state.enum'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { TypedConfigService } from '../../config/typed-config.service'
import { pendingDeletionTarget } from '../constants/checkpoint-deletion'
import { RunnerService } from '../services/runner.service'
import { BoxActivityService } from '../services/box-activity.service'

import { RedisLockProvider, LockCode } from '../common/redis-lock.provider'

import { BOX_WARM_POOL_UNASSIGNED_ORGANIZATION } from '../constants/box.constants'

import { BoxEvents } from '../constants/box-events.constants'
import { BoxStoppedEvent } from '../events/box-stopped.event'
import { BoxStartedEvent } from '../events/box-started.event'
import { BoxDestroyedEvent } from '../events/box-destroyed.event'
import { BoxCreatedEvent } from '../events/box-create.event'
import { BoxStateRequest, BoxStateUpdatedEvent } from '../events/box-state-updated.event'
import { Box } from '../entities/box.entity'
import { BoxCheckpointState } from '../entities/box-checkpoint-state.entity'

import { WithInstrumentation, WithMetric, WithSpan } from '../../common/decorators/otel.decorator'

import { BoxStartAction } from './box-actions/box-start.action'
import { BoxStopAction } from './box-actions/box-stop.action'
import { BoxDestroyAction } from './box-actions/box-destroy.action'
import { SYNC_AGAIN, DONT_SYNC_AGAIN, SyncState, BoxActionResult } from './box-actions/box.action'

import { TrackJobExecution } from '../../common/decorators/track-job-execution.decorator'
import { TrackableJobExecutions } from '../../common/interfaces/trackable-job-executions'
import { setTimeout } from 'timers/promises'
import { LogExecution } from '../../common/decorators/log-execution.decorator'
import { BoxRepository } from '../repositories/box.repository'
import { getStateChangeLockKey } from '../utils/lock-key.util'
import { OnAsyncEvent } from '../../common/decorators/on-async-event.decorator'
import { failureCodeOf, sanitizeBoxError } from '../utils/sanitize-error.util'
import { recordBoxRequested } from '../utils/box-business-event.util'
import { Context } from '../../common/context/context'
import { PlatformReason } from '../../common/context/platform-reason.enum'
import { ImagePullFailureService } from '../../image/services/image-pull-failure.service'

type BoxSyncOptions = {
  force?: boolean
  lockWait?: AbortSignal
  request?: BoxStateRequest
  committed?: {
    box: Box
    checkpointState: BoxCheckpointState | null
    createJobFence?: boolean
    destroyJobFence?: boolean
  }
}

@Injectable()
export class BoxManager implements TrackableJobExecutions, OnApplicationShutdown {
  activeJobs = new Set<string>()

  private readonly logger = new Logger(BoxManager.name)

  constructor(
    private readonly boxRepository: BoxRepository,
    private readonly runnerService: RunnerService,
    private readonly boxActivityService: BoxActivityService,
    private readonly redisLockProvider: RedisLockProvider,
    private readonly boxStartAction: BoxStartAction,
    private readonly boxStopAction: BoxStopAction,
    private readonly boxDestroyAction: BoxDestroyAction,
    private readonly imagePullFailureService: ImagePullFailureService,
    private readonly configService: TypedConfigService,
  ) {}

  async onApplicationShutdown() {
    //  wait for all active jobs to finish
    while (this.activeJobs.size > 0) {
      this.logger.log(`Waiting for ${this.activeJobs.size} active jobs to finish`)
      await setTimeout(1000)
    }
  }

  @Cron(CronExpression.EVERY_10_SECONDS, { name: 'auto-stop-check' })
  @TrackJobExecution()
  @WithInstrumentation()
  @LogExecution('auto-stop-check')
  async autostopCheck(): Promise<void> {
    const lockKey = 'auto-stop-check-worker-selected'
    // lock the sync to only run one instance at a time
    if (!(await this.redisLockProvider.lock(lockKey, 60))) {
      return
    }

    try {
      const readyRunners = await this.runnerService.findAllReady()

      // Process all runners in parallel
      await Promise.all(
        readyRunners.map(async (runner) => {
          const boxes = await this.boxRepository
            .createQueryBuilder('box')
            .leftJoin('box_last_activity', 'activity', 'activity."boxId" = box.id')
            .where('box."runnerId" = :runnerId', { runnerId: runner.id })
            .andWhere('box."organizationId" != :warmPoolOrg', {
              warmPoolOrg: BOX_WARM_POOL_UNASSIGNED_ORGANIZATION,
            })
            .andWhere('box.state = :state', { state: BoxState.STARTED })
            .andWhere('box."desiredState" = :desiredState', {
              desiredState: BoxDesiredState.STARTED,
            })
            .andWhere('box.pending != true')
            .andWhere('box."autoStop" != 0')
            .andWhere(
              'COALESCE(activity."lastActivityAt", box."updatedAt") < NOW() - INTERVAL \'1 second\' * box."autoStop"',
            )
            .orderBy('COALESCE(activity."lastActivityAt", box."updatedAt")', 'ASC')
            .limit(100)
            .getMany()

          await Promise.all(
            boxes.map(async (box) => {
              const lockKey = getStateChangeLockKey(box.id)
              const acquired = await this.redisLockProvider.lock(lockKey, 30)
              if (!acquired) {
                return
              }

              const ctx = Context.platform(PlatformReason.AUTO_STOP)
              let updated: Box
              try {
                // Activity is buffered in Redis before the periodic DB flush.
                // Recheck after taking the state lock so a recent Exec/Files
                // call cannot be stopped based on a stale SQL timestamp.
                const lastActivityAt = await this.boxActivityService.getLastActivityAt(box.id)
                if (lastActivityAt && Date.now() - lastActivityAt.getTime() < box.autoStop * 1000) {
                  return
                }

                const updateData: Partial<Box> = {
                  pending: true,
                  desiredState: BoxDesiredState.STOPPED,
                }

                this.logger.log(`Auto-stopping box ${box.id}: autoStop=${box.autoStop}s, autoDelete=${box.autoDelete}s`)
                updated = await this.boxRepository.updateWhere(box.id, {
                  updateData,
                  whereCondition: {
                    pending: false,
                    state: box.state,
                    desiredState: BoxDesiredState.STARTED,
                    autoStop: box.autoStop,
                  },
                })

                recordBoxRequested('box.stop', box, ctx)
              } catch (error) {
                this.logger.error(`Error processing auto-stop state for box ${box.id}:`, error)
                return
              } finally {
                await this.redisLockProvider.unlock(lockKey)
              }
              // The sync acquires the same Box lock with its own ownership code.
              this.syncInstanceState(box.id, { request: new BoxStateRequest(updated, ctx) }).catch(this.logger.error)
            }),
          )
        }),
      )
    } finally {
      await this.redisLockProvider.unlock(lockKey)
    }
  }

  @Cron(CronExpression.EVERY_10_SECONDS, { name: 'auto-delete-check' })
  @TrackJobExecution()
  @LogExecution('auto-delete-check')
  @WithInstrumentation()
  async autoDeleteCheck(): Promise<void> {
    const lockKey = 'auto-delete-check-worker-selected'
    // lock the sync to only run one instance at a time
    if (!(await this.redisLockProvider.lock(lockKey, 60))) {
      return
    }

    try {
      const readyRunners = await this.runnerService.findAllReady()

      // Process all runners in parallel
      await Promise.all(
        readyRunners.map(async (runner) => {
          const boxes = await this.boxRepository
            .createQueryBuilder('box')
            .innerJoin('box.lastActivityAt', 'activity')
            .where('box."runnerId" = :runnerId', { runnerId: runner.id })
            .andWhere('box."organizationId" != :warmPoolOrg', {
              warmPoolOrg: BOX_WARM_POOL_UNASSIGNED_ORGANIZATION,
            })
            .andWhere('box.state = :state', { state: BoxState.STOPPED })
            .andWhere('box."desiredState" = :desiredState', {
              desiredState: BoxDesiredState.STOPPED,
            })
            .andWhere('box.pending != true')
            .andWhere('box."autoDelete" > 0')
            .andWhere('activity."lastActivityAt" IS NOT NULL')
            .andWhere('activity."lastActivityAt" < NOW() - INTERVAL \'1 second\' * box."autoDelete"')
            .orderBy('activity."lastActivityAt"', 'ASC')
            .limit(100)
            .getMany()

          await Promise.all(
            boxes.map(async (box) => {
              const lockKey = getStateChangeLockKey(box.id)
              const acquired = await this.redisLockProvider.lock(lockKey, 30)
              if (!acquired) {
                return
              }

              this.logger.log(`Auto-deleting box ${box.id}: autoDelete=${box.autoDelete}s`)

              const ctx = Context.platform(PlatformReason.AUTO_DELETE)
              let updated: Box
              try {
                const updateData = Box.getSoftDeleteUpdate(box)
                updated = await this.boxRepository.updateWhere(box.id, {
                  updateData,
                  whereCondition: {
                    pending: false,
                    state: box.state,
                    desiredState: BoxDesiredState.STOPPED,
                    autoDelete: box.autoDelete,
                  },
                })

                recordBoxRequested('box.delete', box, ctx)
              } catch (error) {
                this.logger.error(`Error processing auto-delete state for box ${box.id}:`, error)
                return
              } finally {
                await this.redisLockProvider.unlock(lockKey)
              }
              this.syncInstanceState(box.id, { request: new BoxStateRequest(updated, ctx) }).catch(this.logger.error)
            }),
          )
        }),
      )
    } finally {
      await this.redisLockProvider.unlock(lockKey)
    }
  }

  @Cron(process.env.BOX_SYNC_STATES_CRON || CronExpression.EVERY_MINUTE, { name: 'sync-states' })
  @TrackJobExecution()
  @WithInstrumentation()
  @LogExecution('sync-states')
  async syncStates(): Promise<void> {
    const globalLockKey = 'sync-states'
    const lockTtl = 10 * 60 // seconds (10 min)
    if (!(await this.redisLockProvider.lock(globalLockKey, lockTtl))) {
      return
    }

    try {
      const target = pendingDeletionTarget(this.configService.get('ci.githubClientId'))
      const queryBuilder = this.boxRepository
        .createQueryBuilder('box')
        .select(['box.id'])
        .leftJoin('box_last_activity', 'activity', 'activity."boxId" = box.id')
        .where(
          `(box.state NOT IN (:...excludedStates) OR (
          box.state = :errorState AND box."desiredState" = :destroyedState
          AND ${target.sql}
        ))`,
          {
            ...target.parameters,
            excludedStates: [BoxState.DESTROYED, BoxState.ERROR, BoxState.RESIZING],
            errorState: BoxState.ERROR,
            destroyedState: BoxDesiredState.DESTROYED,
          },
        )
        .andWhere('box."desiredState"::text != box.state::text')
        // A commercially rejected Box is compensation's teardown target; its
        // recorded desired state must never be re-driven from here.
        .andWhere(`box."creationAdmission" <> 'rejected'`)
        .andWhere('box."desiredState"::text IN (:...supportedDesiredStates)', {
          supportedDesiredStates: [BoxDesiredState.STARTED, BoxDesiredState.STOPPED, BoxDesiredState.DESTROYED],
        })
        .orderBy('activity."lastActivityAt"', 'DESC', 'NULLS LAST')

      const stream = await queryBuilder.stream()
      let processedCount = 0
      const maxProcessPerRun = 1000
      const pendingProcesses: Promise<void>[] = []

      try {
        await new Promise<void>((resolve, reject) => {
          stream.on('data', async (row: any) => {
            if (processedCount >= maxProcessPerRun) {
              resolve()
              return
            }

            const lockKey = getStateChangeLockKey(row.box_id)
            try {
              if (await this.redisLockProvider.isLocked(lockKey)) return
            } catch (error) {
              this.logger.warn(`Skipping box ${row.box_id} this sync: lock check failed`, error)
              return
            }

            // Process box asynchronously but track the promise
            const processPromise = this.syncInstanceState(row.box_id).catch((err) => {
              this.logger.error(`Error syncing box state for ${row.box_id}`, err)
            })
            pendingProcesses.push(processPromise)
            processedCount++

            // Limit concurrent processing to avoid overwhelming the system
            if (pendingProcesses.length >= 10) {
              stream.pause()
              Promise.allSettled(pendingProcesses.splice(0, pendingProcesses.length))
                .then(() => stream.resume())
                .catch(reject)
            }
          })

          stream.on('end', () => {
            Promise.allSettled(pendingProcesses)
              .then(() => {
                resolve()
              })
              .catch(reject)
          })

          stream.on('error', reject)
        })
      } finally {
        if (!stream.destroyed) {
          stream.destroy()
        }
      }
    } finally {
      await this.redisLockProvider.unlock(globalLockKey)
    }
  }

  /**
   * Sync the state of a box.
   *
   * Loop to handle SYNC_AGAIN without releasing the lock or re-fetching.
   * The box entity is mutated in-place by repository.update() on each iteration.
   * A paused action can outlive its lock, so restore dispatch checks ownership
   * and fences the job against the Box version it read.
   *
   * A committed event snapshot seeds the loop. Fresh v2 CREATE_BOX and
   * DESTROY_BOX jobs fence the snapshot in their INSERT; v0 falls back to a
   * live read in the action. Events without a Job fence are re-read because
   * the lock cannot keep a snapshot that waited out a pause current.
   */
  async syncInstanceState(boxId: string, { force, committed, request, lockWait }: BoxSyncOptions = {}): Promise<void> {
    const lockKey = getStateChangeLockKey(boxId)
    const lease = lockWait && (await this.redisLockProvider.waitForLease(lockKey, 30, lockWait))
    // Only the renewable lease wait is outside the ten-second sync budget.
    const startedAt = Date.now()
    const lockCode = new LockCode(lease?.fencingToken ?? randomUUID())
    if (!lease && !(await this.redisLockProvider.lock(lockKey, 30, lockCode))) return

    try {
      const actionContext = { lockCode, request, leaseSignal: lease?.signal }
      let { box, checkpointState } = committed ?? (await this.boxRepository.findWithCheckpointState(boxId))
      const fenceCommittedCreate = committed?.createJobFence === true && committed.box.state === BoxState.UNKNOWN
      const fenceCommittedDestroy =
        committed?.destroyJobFence === true && ![BoxState.ARCHIVED, BoxState.DESTROYED].includes(committed.box.state)
      let snapshotUnvalidated = committed !== undefined && !fenceCommittedCreate && !fenceCommittedDestroy

      // Checkpoint import commits its configuration before ordinary lifecycle
      // reconciliation may start or stop the replacement.
      if (checkpointState?.activeJobId) return

      while (!lease?.signal.aborted && Date.now() - startedAt <= 10000) {
        if (
          [BoxState.DESTROYED, BoxState.RESIZING].includes(box.state) ||
          (box.state === BoxState.ERROR && box.desiredState !== BoxDesiredState.DESTROYED)
        ) {
          // Break sync loop if box reaches a terminal state.
          break
        }

        if (String(box.state) === String(box.desiredState)) {
          this.logger.warn(`Box ${boxId} is already in the desired state ${box.desiredState}, skipping sync`)
          // Break sync loop if box is already in the desired state.
          break
        }

        if (snapshotUnvalidated) {
          snapshotUnvalidated = false
          const live = await this.boxRepository.findWithCheckpointState(boxId)

          // Checkpoint import commits its configuration before ordinary lifecycle
          // reconciliation may start or stop the replacement.
          if (live.checkpointState?.activeJobId) return

          box = live.box
          continue
        }

        // Rely on the box action to return SYNC_AGAIN or DONT_SYNC_AGAIN to continue/break the sync loop.
        let actionResult: SyncState | BoxActionResult = DONT_SYNC_AGAIN

        try {
          switch (box.desiredState) {
            case BoxDesiredState.STARTED: {
              actionResult = await this.boxStartAction.run(box, actionContext, fenceCommittedCreate)
              break
            }
            case BoxDesiredState.STOPPED: {
              actionResult = await this.boxStopAction.run(box, actionContext, force)
              break
            }
            case BoxDesiredState.DESTROYED: {
              actionResult = await this.boxDestroyAction.run(box, actionContext, fenceCommittedDestroy)
              break
            }
          }
        } catch (error) {
          if (lease?.signal.aborted) return
          if (error instanceof BoxConflictError) {
            // A job-fenced action INSERTs its job against the committed
            // snapshot, so a competing commit that lands first (the speculative
            // finalize moving updatedAt forward) makes the fenced INSERT miss
            // and surface here as a conflict. Breaking would leave the box
            // without its job until the slow sync-states fallback; a live read
            // under the lock re-arms the action with the current row instead —
            // the same pattern the v0 create fallback uses. Other conflicts,
            // and non-fenced syncs, keep the break.
            if (fenceCommittedCreate || fenceCommittedDestroy) {
              this.logger.warn(`Box ${boxId} lost a job-fenced race during sync, retrying with the live row`)
              const live = await this.boxRepository.findWithCheckpointState(boxId)
              if (live.checkpointState?.activeJobId) return
              box = live.box
              continue
            }
            this.logger.warn(`Box ${boxId} was modified by another operation during sync, skipping error transition`)
            break
          }

          if (error instanceof JobConflictError) {
            this.logger.debug(`Job already in progress for box ${boxId}, skipping`)
            break
          }

          const { recoverable, errorReason, code, runnerReported } = sanitizeBoxError(error)
          this.logger.error(
            {
              event: 'box.sync.failed',
              boxId,
              code: (error as { code?: string | number } | null)?.code,
              errorName: error instanceof Error ? error.name : typeof error,
            },
            'Error processing desired state',
          )

          const reason = await this.imagePullFailureService.reasonFor(box, errorReason)

          const updateData: Partial<Box> = {
            state: BoxState.ERROR,
            // A runner that pulls while it answers the call, rather than in a
            // job, reports a failed pull here.
            errorReason: reason,
            // A failure the runner reported keeps the runner's own claim about
            // recoverability. A failure this control plane hit while
            // reconciling — the transport or store error answering the runner —
            // is no runner's claim, so it records the control-plane words:
            // `recoverable` false with `runnerReported` false. A CREATE_BOX job
            // that still finishes outlives such a row — the completion cold
            // path identifies it by `runnerReported` false, not by
            // `recoverable`.
            recoverable: runnerReported ? recoverable : false,
            failureCode:
              failureCodeOf({ code, recoverable }, Boolean(reason) && reason !== errorReason) ??
              (error instanceof RunnerApiError ? error.failureCode : null) ??
              (error instanceof ServiceUnavailableException ? 'engine_unavailable' : null),
            runnerReported,
          }

          try {
            await this.boxRepository.updateWhere(boxId, {
              updateData,
              cause: request?.causeFor(box),
              whereCondition: { state: box.state, desiredState: box.desiredState, pending: box.pending },
            })
          } catch (conflict) {
            if (!(conflict instanceof BoxConflictError)) throw conflict
            this.logger.debug(`Box ${boxId} changed while synchronizing its desired state`)
          }

          // Break sync loop since box is in error state.
          break
        }

        const syncState = typeof actionResult === 'string' ? actionResult : actionResult.syncState
        const runnerApiVersion = typeof actionResult === 'string' ? undefined : actionResult.runnerApiVersion

        // Break sync loop if box action returned DONT_SYNC_AGAIN.
        if (syncState !== SYNC_AGAIN) {
          break
        }

        // Do not sync again for v2 runners
        // Job completion will update the box state
        if (
          box.runnerId &&
          (runnerApiVersion ?? (await this.runnerService.getRunnerApiVersion(box.runnerId))) === '2'
        ) {
          break
        }
      }
    } finally {
      if (lease) await lease.release()
      else await this.redisLockProvider.releaseLease(lockKey, lockCode)
    }
  }

  @OnEvent(BoxEvents.STATE_UPDATED)
  @TrackJobExecution()
  private async handleCheckpointRestored(event: BoxStateUpdatedEvent) {
    if (
      event.cause?.reason !== 'checkpoint_restored' ||
      event.oldState !== BoxState.RESTORING ||
      event.newState !== BoxState.STOPPED
    )
      return

    // The restore notification must survive contention with the CREATED handler.
    await this.syncInstanceState(event.box.id, { lockWait: AbortSignal.timeout(30_000) })
  }

  @OnAsyncEvent({
    event: BoxEvents.DESTROYED,
  })
  @TrackJobExecution()
  @WithSpan()
  private async handleBoxDestroyedEvent(event: BoxDestroyedEvent) {
    const committed = event.committedState
      ? { box: event.box, checkpointState: event.committedState.checkpointState, destroyJobFence: true }
      : undefined
    await this.syncInstanceState(event.box.id, { committed, request: event.request })
  }

  @OnAsyncEvent({
    event: BoxEvents.STARTED,
  })
  @TrackJobExecution()
  @WithSpan()
  private async handleBoxStartedEvent(event: BoxStartedEvent) {
    await this.syncInstanceState(event.box.id, { request: event.request })
  }

  @OnAsyncEvent({
    event: BoxEvents.STOPPED,
  })
  @TrackJobExecution()
  @WithSpan()
  private async handleBoxStoppedEvent(event: BoxStoppedEvent) {
    await this.syncInstanceState(event.box.id, { force: event.force, request: event.request })
  }

  @OnAsyncEvent({
    event: BoxEvents.CREATED,
  })
  @TrackJobExecution()
  @WithMetric('box.created_event')
  @WithSpan()
  private async handleBoxCreatedEvent(event: BoxCreatedEvent) {
    const committed = event.committedState
      ? { box: event.box, checkpointState: event.committedState.checkpointState, createJobFence: true }
      : undefined
    await this.syncInstanceState(event.box.id, { committed, request: event.request })
  }
}
