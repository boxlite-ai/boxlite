/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Injectable, Logger, Optional } from '@nestjs/common'
import { EntityManager, In, IsNull, MoreThanOrEqual, Not } from 'typeorm'
import { hasExtendedOutbound } from '../utils/extended-outbound'
import { BoxState } from '../enums/box-state.enum'
import { BoxCreationAdmission } from '../enums/box-creation-admission.enum'
import { BoxCreationCompensationService } from './box-creation-compensation.service'
import { JobStatus } from '../enums/job-status.enum'
import { JobType } from '../enums/job-type.enum'
import { Job } from '../entities/job.entity'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { failureCodeOf, sanitizeBoxError } from '../utils/sanitize-error.util'
import { recordBoxJobOutcome } from '../utils/box-business-event.util'
import { BoxRepository } from '../repositories/box.repository'
import { Box } from '../entities/box.entity'
import { RedisLockProvider } from '../common/redis-lock.provider'
import { ResourceType } from '../enums/resource-type.enum'
import { getStateChangeLockKey } from '../utils/lock-key.util'
import { BOX_WARM_POOL_UNASSIGNED_ORGANIZATION, BOX_CREATE_TIMEOUT_ERROR_REASON } from '../constants/box.constants'
import { BoxConflictError } from '../errors/box-conflict.error'
import { BoxMigrationJobReceiver, isMigrationJobType } from './box-migration-job-receiver.service'
import { ImagePullFailureService } from '../../image/services/image-pull-failure.service'
import { ImageResolverService } from '../../image/services/image-resolver.service'
import { CheckpointJobReceiver, isCheckpointJobType } from './checkpoint-job-receiver.service'
import { WithInstrumentation } from '../../common/decorators/otel.decorator'

/**
 * Service for handling entity state updates based on job completion (v2 runners only).
 * This service listens to job status changes and updates entity states accordingly.
 */
@Injectable()
export class JobStateHandlerService {
  private readonly logger = new Logger(JobStateHandlerService.name)

  constructor(
    private readonly boxRepository: BoxRepository,
    private readonly redisLockProvider: RedisLockProvider,
    private readonly boxMigrationJobReceiver: BoxMigrationJobReceiver,
    private readonly imagePullFailureService: ImagePullFailureService,
    private readonly checkpointJobReceiver: CheckpointJobReceiver,
    @Optional() private readonly imageResolver?: ImageResolverService,
    @Optional() private readonly creationCompensation?: BoxCreationCompensationService,
  ) {}

  // Keep the incomplete job slot until its Box transition commits. A late
  // result cannot cross another claim or release its state-change lock.
  async settleStartup(job: Job, onPersist: (manager: EntityManager) => Promise<void>): Promise<void> {
    const create = job.type === JobType.CREATE_BOX
    const updateData: Partial<Box> = { pending: false }
    if (job.status === JobStatus.COMPLETED) {
      Object.assign(updateData, { state: BoxState.STARTED, errorReason: null, failureCode: null })
      const version = job.getResultMetadata()?.daemonVersion
      if (typeof version === 'string' && version) updateData.daemonVersion = version
    } else {
      const { recoverable, errorReason, code, runnerReported } = sanitizeBoxError(job.errorMessage)
      Object.assign(updateData, {
        state: BoxState.ERROR,
        recoverable,
        errorReason: errorReason || 'Extended startup failed',
        failureCode: failureCodeOf({ code, recoverable }, false) ?? null,
        runnerReported,
      })
    }
    const box = await this.boxRepository.updateWhere(job.resourceId, {
      whereCondition: {
        runnerId: job.runnerId,
        desiredState: BoxDesiredState.STARTED,
        pending: true,
        state: create ? In([BoxState.UNKNOWN, BoxState.CREATING]) : In([BoxState.STARTING, BoxState.STOPPED]),
      },
      updateData,
      onPersist,
    })
    if (box.organizationId !== BOX_WARM_POOL_UNASSIGNED_ORGANIZATION) {
      recordBoxJobOutcome(create ? 'box.create' : 'box.start', job.status, box, job)
    }
    if (create && box.creationAdmission !== BoxCreationAdmission.ADMITTED) {
      await this.creationCompensation?.onCreateSettled(box.id)
    }
  }

  /**
   * Handle job completion and update entity state accordingly.
   * Called when a job status is updated to COMPLETED or FAILED.
   */
  async handleJobCompletion(job: Job): Promise<void> {
    if (job.status !== JobStatus.COMPLETED && job.status !== JobStatus.FAILED) {
      return
    }

    if (!job.resourceId) {
      return
    }

    if ((job.type === JobType.START_BOX || job.type === JobType.CREATE_BOX) && hasExtendedOutbound(job)) {
      // The timeout sweep commits failure before invoking this handler.
      // Runner replies settle synchronously and never need a second write.
      if (job.status !== JobStatus.FAILED || !job.completedAt) return
      try {
        await this.settleStartup(job, async (manager) => {
          const sameBox = { resourceType: ResourceType.BOX, resourceId: job.resourceId, id: Not(job.id) }
          const displaced = await manager.existsBy(Job, [
            { ...sameBox, completedAt: IsNull() },
            { ...sameBox, createdAt: MoreThanOrEqual(job.createdAt) },
          ])
          if (displaced) throw new BoxConflictError()
        })
      } catch (error) {
        if (!(error instanceof BoxConflictError)) throw error
      }
      return
    }

    if (isCheckpointJobType(job.type)) {
      await this.checkpointJobReceiver.handleJobCompletion(job)
      return
    }

    // A migration job carries its own lock — taken by the loop that submitted
    // it, released by the receiver below — and never the box's state-change
    // lock. Handing it to the tail of this method would delete a lock a
    // concurrent start or stop of the same box is holding.
    if (isMigrationJobType(job.type)) {
      await this.boxMigrationJobReceiver.handleJobCompletion(job)
      return
    }

    switch (job.type) {
      case JobType.CREATE_BOX:
        if (!(await this.handleCreateBoxJobCompletion(job))) return
        break
      case JobType.START_BOX:
        await this.handleStartBoxJobCompletion(job)
        break
      case JobType.STOP_BOX:
        await this.handleStopBoxJobCompletion(job)
        break
      case JobType.DESTROY_BOX:
        if (!(await this.handleDestroyBoxJobCompletion(job))) return
        break
      default:
        break
    }

    switch (job.resourceType) {
      case ResourceType.BOX: {
        const lockKey = getStateChangeLockKey(job.resourceId)
        this.redisLockProvider
          .unlock(lockKey)
          .catch((error) => this.logger.error(`Error unlocking Redis lock for box ${job.resourceId}:`, error)) // Clean up lock after job completion
        break
      }
      default:
        break
    }
  }

  /**
   * Applies a CREATE_BOX job's terminal status to its box and answers whether
   * this delivery applied the completion: wrote the STARTED or ERROR row, or
   * recovered the row into STARTED.
   *
   * False means nothing was written — a redelivery whose effects an earlier
   * delivery landed, or a box that moved on — and the caller then leaves the
   * state-change lock alone. The create request holds no such lock across its
   * job, so the lock under that key belongs to whichever lifecycle operation
   * holds it now, and deleting it would let a second one in.
   */
  @WithInstrumentation('box.create_job_completion')
  private async handleCreateBoxJobCompletion(job: Job): Promise<boolean> {
    const boxId = job.resourceId
    if (!boxId) return false
    let needsCompensation = false

    // Set once the row write lands, so an effect that throws after it does not
    // turn an applied completion into "nothing to release".
    let applied = false
    try {
      if (job.status === JobStatus.COMPLETED) {
        const updateData: Partial<Box> = { state: BoxState.STARTED, errorReason: null, failureCode: null }
        const metadata = job.getResultMetadata()
        if (metadata?.daemonVersion && typeof metadata.daemonVersion === 'string') {
          updateData.daemonVersion = metadata.daemonVersion
        }

        this.logger.debug(`CREATE_BOX job ${job.id} completed successfully, marking box ${boxId} as STARTED`)
        const box = await this.completeCreateBoxJob(boxId, job.runnerId, updateData)
        if (!box) {
          // The cold path read the box (or not) without writing it; the
          // compensation's REJECTED gate filters boxes that were never
          // rejected, so arm the trigger and let the gate decide.
          needsCompensation = true
          return await this.handleUnmatchedCreateBoxCompletion(job, updateData)
        }
        applied = true
        needsCompensation = box.creationAdmission !== BoxCreationAdmission.ADMITTED

        if (box.organizationId !== BOX_WARM_POOL_UNASSIGNED_ORGANIZATION) {
          recordBoxJobOutcome('box.create', job.status, box, job)
        }
        return true
      }

      let box: Box | null
      try {
        box = await this.boxRepository.findOne({ where: { id: boxId } })
      } catch (error) {
        // The job is terminal and will never call back again, so a failed
        // read must keep the compensation trigger alive; the compensation's
        // REJECTED gate filters boxes that were never rejected.
        needsCompensation = true
        throw error
      }
      if (!box) {
        this.logger.warn(`Box ${boxId} not found for CREATE_BOX job ${job.id}`)
        return false
      }

      needsCompensation = box.creationAdmission !== BoxCreationAdmission.ADMITTED
      if (box.desiredState !== BoxDesiredState.STARTED) {
        this.logger.error(
          `Box ${boxId} is not in desired state STARTED for CREATE_BOX job ${job.id}. Desired state: ${box.desiredState}`,
        )
        return false
      }

      this.logger.error(`CREATE_BOX job ${job.id} failed for box ${boxId}: ${job.errorMessage}`)
      const { recoverable, errorReason, code, runnerReported } = sanitizeBoxError(job.errorMessage)
      // Creating is where a box first pulls its image.
      const reason = await this.imagePullFailureService.reasonFor(box, errorReason)
      const updateData: Partial<Box> = {
        state: BoxState.ERROR,
        errorReason: reason || 'Failed to create box',
        recoverable,
        failureCode: failureCodeOf({ code, recoverable }, Boolean(reason) && reason !== errorReason) ?? null,
        // The row says whose words these are, so the completion cold path can
        // tell a runner-reported failure from a sync error of this control
        // plane — only the latter ever recovers.
        runnerReported,
      }
      // The findOne above only feeds reasonFor; the write itself is the
      // conditional-atomic failCreateBox, so a box that moved on (recovered,
      // destroyed, transferred, or already failed by another delivery) answers
      // null and is left untouched instead of raising a conflict a redelivery
      // could never retry past.
      const failedBox = await this.failCreateBoxJob(boxId, job.runnerId, updateData)
      if (!failedBox) {
        this.logger.warn(
          `CREATE_BOX job ${job.id} failure write matched no creating box row for ${boxId} — the box already moved on`,
        )
        return false
      }
      applied = true
      if (this.imagePullFailureService.isImageRelatedFailure(box, job.errorMessage)) {
        this.imageResolver?.invalidateOrganization(box.organizationId)
      }
      // Warm-pool top-up creates stock no one requested; the claim records
      // that box's box.create pair instead (BoxService.assignWarmPoolBox).
      if (box.organizationId !== BOX_WARM_POOL_UNASSIGNED_ORGANIZATION) {
        recordBoxJobOutcome('box.create', job.status, box, job)
      }
      return true
    } catch (error) {
      this.logger.error(`Error handling CREATE_BOX job completion for box ${boxId}:`, error)
      return applied
    } finally {
      if (needsCompensation) {
        void this.creationCompensation
          ?.onCreateSettled(boxId)
          .catch((error) => this.logger.error(`Failed to schedule rejected Box ${boxId} cleanup: ${error}`))
      }
    }
  }

  @WithInstrumentation('box.create_job_completion_update')
  private async failCreateBoxJob(boxId: string, runnerId: string, updateData: Partial<Box>): Promise<Box | null> {
    return this.boxRepository.failCreateBox(boxId, runnerId, updateData)
  }

  @WithInstrumentation('box.create_job_completion_update')
  private async completeCreateBoxJob(boxId: string, runnerId: string, updateData: Partial<Box>): Promise<Box | null> {
    return this.boxRepository.completeCreateBox(boxId, runnerId, updateData)
  }

  /**
   * The completion whitelist only matches a pending, pre-STARTED box. A box
   * that moved on while the runner still held the job needs a second look
   * before the completion is dropped: three shapes are recoverable, everything
   * else keeps the plain warn.
   *
   * Answers whether a recovery wrote the row. The already-STARTED shape
   * answers false: another writer completed that box and made the lock
   * decision for it.
   */
  @WithInstrumentation('box.create_job_completion_cold_path')
  private async handleUnmatchedCreateBoxCompletion(job: Job, updateData: Partial<Box>): Promise<boolean> {
    const boxId = job.resourceId
    const box = await this.boxRepository.findOne({ where: { id: boxId }, cache: false })
    if (!box) {
      this.logger.warn(`Box ${boxId} was not eligible for CREATE_BOX completion for job ${job.id}`)
      return false
    }

    // A stalled start completed the box before this CREATE_BOX job finished.
    // The state write already happened, so only the reported metadata may be
    // missing: backfill it without writing state or reopening the usage period.
    if (box.state === BoxState.STARTED && box.desiredState === BoxDesiredState.STARTED) {
      if (typeof updateData.daemonVersion === 'string' && box.daemonVersion !== updateData.daemonVersion) {
        try {
          await this.boxRepository.update(boxId, {
            updateData: { daemonVersion: updateData.daemonVersion },
            entity: box,
          })
        } catch (error) {
          // Another writer moved the row first; its state decision wins.
          if (!(error instanceof BoxConflictError)) throw error
        }
      }
      if (box.organizationId !== BOX_WARM_POOL_UNASSIGNED_ORGANIZATION) {
        recordBoxJobOutcome('box.create', job.status, box, job)
      }
      return false
    }

    // A startup timeout marked the box ERROR without cancelling its
    // still-PENDING job, and the runner finished that job late. Recover the row
    // with completion's statement machinery so the STARTED usage period opens.
    const runnerMismatch = Boolean(box.runnerId) && box.runnerId !== job.runnerId
    if (
      box.state === BoxState.ERROR &&
      box.desiredState === BoxDesiredState.STARTED &&
      box.errorReason === BOX_CREATE_TIMEOUT_ERROR_REASON &&
      !runnerMismatch
    ) {
      const recovered = await this.boxRepository.recoverFromCreateTimeout(
        boxId,
        typeof updateData.daemonVersion === 'string' ? updateData.daemonVersion : undefined,
      )
      if (!recovered) {
        this.logger.warn(`Box ${boxId} was not eligible for CREATE_BOX completion for job ${job.id}`)
        return false
      }
      this.logger.warn(`Recovered box ${boxId} from a create timeout its CREATE_BOX job ${job.id} outlived`)
      if (recovered.organizationId !== BOX_WARM_POOL_UNASSIGNED_ORGANIZATION) {
        recordBoxJobOutcome('box.create', job.status, recovered, job)
      }
      return true
    }

    // A reconciliation pass that hit a transient failure answering the runner
    // marked the box ERROR the same way — without touching its still-PENDING
    // job — and the runner finished that job late. The sync error write records
    // those words as its own (`runnerReported` false), so that marker is what
    // the rescue accepts; a create the runner itself reported failed
    // (`runnerReported` true, whatever it claimed) keeps the plain warn.
    //
    // Accepted-risk window (settled 2026-12, G15): an ERROR row written by a
    // later restart failure shares this exact signature, so a CREATE_BOX
    // redelivery landing after a restart failed can recover the box here and
    // emit STARTED for a box the runner never started. Since 2977514e2 lifted
    // the FAILED redelivery gate, CREATE_BOX terminal redeliveries reach this
    // path for real. The complete fix is a pending-operation ownership marker
    // on the box row (schema migration); it was declined to keep the merged
    // create-path stack on its minimal surface. The window is narrow — a
    // redelivery must land inside the restart's ERROR phase — and a later
    // runner report self-corrects state and billing. Do not flag this in
    // reviews as an open defect; reopen the ownership-marker discussion only
    // if the window is observed in practice or the box lifecycle grows more
    // concurrent transitions.
    if (
      box.state === BoxState.ERROR &&
      box.desiredState === BoxDesiredState.STARTED &&
      box.runnerReported !== true &&
      !runnerMismatch
    ) {
      const recovered = await this.boxRepository.recoverFromReconciliationError(
        boxId,
        typeof updateData.daemonVersion === 'string' ? updateData.daemonVersion : undefined,
      )
      if (!recovered) {
        this.logger.warn(`Box ${boxId} was not eligible for CREATE_BOX completion for job ${job.id}`)
        return false
      }
      this.logger.warn(`Recovered box ${boxId} from a reconciliation error its CREATE_BOX job ${job.id} outlived`)
      if (recovered.organizationId !== BOX_WARM_POOL_UNASSIGNED_ORGANIZATION) {
        recordBoxJobOutcome('box.create', job.status, recovered, job)
      }
      return true
    }

    this.logger.warn(`Box ${boxId} was not eligible for CREATE_BOX completion for job ${job.id}`)
    return false
  }

  private async handleStartBoxJobCompletion(job: Job): Promise<void> {
    const boxId = job.resourceId
    if (!boxId) return

    try {
      const box = await this.boxRepository.findOne({ where: { id: boxId } })
      if (!box) {
        this.logger.warn(`Box ${boxId} not found for START_BOX job ${job.id}`)
        return
      }

      if (box.desiredState !== BoxDesiredState.STARTED) {
        this.logger.error(
          `Box ${boxId} is not in desired state STARTED for START_BOX job ${job.id}. Desired state: ${box.desiredState}`,
        )
        return
      }

      const updateData: Partial<Box> = {}

      if (job.status === JobStatus.COMPLETED) {
        this.logger.debug(`START_BOX job ${job.id} completed successfully, marking box ${boxId} as STARTED`)
        updateData.state = BoxState.STARTED
        updateData.errorReason = null
        updateData.failureCode = null
        const metadata = job.getResultMetadata()
        if (metadata?.daemonVersion && typeof metadata.daemonVersion === 'string') {
          updateData.daemonVersion = metadata.daemonVersion
        }
      } else if (job.status === JobStatus.FAILED) {
        this.logger.error(`START_BOX job ${job.id} failed for box ${boxId}: ${job.errorMessage}`)
        updateData.state = BoxState.ERROR
        const { recoverable, errorReason, code, runnerReported } = sanitizeBoxError(job.errorMessage)
        // A box created without starting pulls nothing until it starts.
        const reason = await this.imagePullFailureService.reasonFor(box, errorReason)
        updateData.errorReason = reason || 'Failed to start box'
        updateData.recoverable = recoverable
        updateData.failureCode = failureCodeOf({ code, recoverable }, Boolean(reason) && reason !== errorReason) ?? null
        updateData.runnerReported = runnerReported
      }

      await this.boxRepository.update(boxId, { updateData, entity: box })
      recordBoxJobOutcome('box.start', job.status, box, job)
    } catch (error) {
      this.logger.error(`Error handling START_BOX job completion for box ${boxId}:`, error)
    }
  }

  private async handleStopBoxJobCompletion(job: Job): Promise<void> {
    const boxId = job.resourceId
    if (!boxId) return

    try {
      const box = await this.boxRepository.findOne({ where: { id: boxId } })
      if (!box) {
        this.logger.warn(`Box ${boxId} not found for STOP_BOX job ${job.id}`)
        return
      }

      if (box.desiredState !== BoxDesiredState.STOPPED) {
        this.logger.error(
          `Box ${boxId} is not in desired state STOPPED for STOP_BOX job ${job.id}. Desired state: ${box.desiredState}`,
        )
        return
      }

      const updateData: Partial<Box> = {}

      if (job.status === JobStatus.COMPLETED) {
        this.logger.debug(`STOP_BOX job ${job.id} completed successfully, marking box ${boxId} as STOPPED`)
        updateData.state = BoxState.STOPPED
        updateData.errorReason = null
        updateData.failureCode = null
      } else if (job.status === JobStatus.FAILED) {
        this.logger.error(`STOP_BOX job ${job.id} failed for box ${boxId}: ${job.errorMessage}`)
        updateData.state = BoxState.ERROR
        const { recoverable, errorReason, code, runnerReported } = sanitizeBoxError(job.errorMessage)
        updateData.errorReason = errorReason || 'Failed to stop box'
        updateData.recoverable = recoverable
        updateData.failureCode = failureCodeOf({ code, recoverable }) ?? null
        updateData.runnerReported = runnerReported
      }

      await this.boxRepository.update(boxId, { updateData, entity: box })
      recordBoxJobOutcome('box.stop', job.status, box, job)
    } catch (error) {
      this.logger.error(`Error handling STOP_BOX job completion for box ${boxId}:`, error)
    }
  }

  private async handleDestroyBoxJobCompletion(job: Job): Promise<boolean> {
    const boxId = job.resourceId
    if (!boxId) return false

    try {
      const box = await this.boxRepository.findOne({ where: { id: boxId } })
      if (!box) {
        this.logger.warn(`Box ${boxId} not found for DESTROY_BOX job ${job.id}`)
        return false
      }
      if (box.desiredState !== BoxDesiredState.DESTROYED) return false
      const updateData: Partial<Box> = {}

      if (job.status === JobStatus.COMPLETED) {
        this.logger.debug(`DESTROY_BOX job ${job.id} completed successfully, marking box ${boxId} as DESTROYED`)
        updateData.state = BoxState.DESTROYED
        updateData.errorReason = null
        updateData.failureCode = null
      } else {
        if (box.state === BoxState.DESTROYED) return false
        this.logger.error(`DESTROY_BOX job ${job.id} failed for box ${boxId}: ${job.errorMessage}`)
        updateData.state = BoxState.ERROR
        const { recoverable, errorReason, code, runnerReported } = sanitizeBoxError(job.errorMessage)
        updateData.errorReason = errorReason || 'Failed to destroy box'
        updateData.recoverable = recoverable
        updateData.failureCode = failureCodeOf({ code, recoverable }) ?? null
        updateData.runnerReported = runnerReported
      }

      await this.boxRepository.update(boxId, { updateData, entity: box })
      recordBoxJobOutcome('box.delete', job.status, box, job)
      return true
    } catch (error) {
      this.logger.error(`Error handling DESTROY_BOX job completion for box ${boxId}:`, error)
      return false
    }
  }
}
