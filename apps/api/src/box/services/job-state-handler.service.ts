/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Injectable, Logger, Optional } from '@nestjs/common'
import { BoxState } from '../enums/box-state.enum'
import { BoxCreationAdmission } from '../enums/box-creation-admission.enum'
import { BoxCreationCompensationService } from './box-creation-compensation.service'
import { JobStatus } from '../enums/job-status.enum'
import { JobType } from '../enums/job-type.enum'
import { Job } from '../entities/job.entity'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { sanitizeBoxError } from '../utils/sanitize-error.util'
import { recordBoxJobOutcome } from '../utils/box-business-event.util'
import { BoxRepository } from '../repositories/box.repository'
import { Box } from '../entities/box.entity'
import { RedisLockProvider } from '../common/redis-lock.provider'
import { ResourceType } from '../enums/resource-type.enum'
import { getStateChangeLockKey } from '../utils/lock-key.util'
import { BOX_WARM_POOL_UNASSIGNED_ORGANIZATION } from '../constants/box.constants'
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
    @Optional() private readonly creationCompensation?: BoxCreationCompensationService,
    @Optional() private readonly imageResolver?: ImageResolverService,
  ) {}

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
        await this.handleCreateBoxJobCompletion(job)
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

  @WithInstrumentation('box.create_job_completion')
  private async handleCreateBoxJobCompletion(job: Job): Promise<void> {
    const boxId = job.resourceId
    if (!boxId) return
    let needsCompensation = false
    let completed = false

    try {
      if (job.status === JobStatus.COMPLETED) {
        const updateData: Partial<Box> = { state: BoxState.STARTED, errorReason: null }
        const metadata = job.getResultMetadata()
        if (metadata?.daemonVersion && typeof metadata.daemonVersion === 'string') {
          updateData.daemonVersion = metadata.daemonVersion
        }

        this.logger.debug(`CREATE_BOX job ${job.id} completed successfully, marking box ${boxId} as STARTED`)
        const box = await this.boxRepository.completeCreateBox(boxId, updateData)
        if (!box) {
          needsCompensation = await this.createNeedsCompensation(boxId)
          this.logger.warn(`Box ${boxId} was not eligible for CREATE_BOX completion for job ${job.id}`)
          return
        }

        needsCompensation = box.creationAdmission !== BoxCreationAdmission.ADMITTED
        completed = true
        if (box.organizationId !== BOX_WARM_POOL_UNASSIGNED_ORGANIZATION) {
          recordBoxJobOutcome('box.create', job.status, box, job)
        }
        return
      }

      const box = await this.boxRepository.findOne({ where: { id: boxId } })
      if (!box) {
        this.logger.warn(`Box ${boxId} not found for CREATE_BOX job ${job.id}`)
        return
      }

      needsCompensation = box.creationAdmission !== BoxCreationAdmission.ADMITTED
      if (box.desiredState !== BoxDesiredState.STARTED) {
        this.logger.error(
          `Box ${boxId} is not in desired state STARTED for CREATE_BOX job ${job.id}. Desired state: ${box.desiredState}`,
        )
        return
      }

      this.logger.error(`CREATE_BOX job ${job.id} failed for box ${boxId}: ${job.errorMessage}`)
      const { recoverable, errorReason } = sanitizeBoxError(job.errorMessage)
      const updateData: Partial<Box> = {
        state: BoxState.ERROR,
        errorReason: (await this.imagePullFailureService.reasonFor(box, errorReason)) || 'Failed to create box',
        recoverable,
      }
      await this.updateCreateBoxJob(boxId, updateData, box)
      if (this.imagePullFailureService.isImageRelatedFailure(box, job.errorMessage)) {
        this.imageResolver?.invalidateOrganization(box.organizationId)
      }
      if (box.organizationId !== BOX_WARM_POOL_UNASSIGNED_ORGANIZATION) {
        recordBoxJobOutcome('box.create', job.status, box, job)
      }
    } catch (error) {
      if (job.status === JobStatus.COMPLETED && !completed) {
        needsCompensation = await this.createNeedsCompensation(boxId)
      }
      this.logger.error(`Error handling CREATE_BOX job completion for box ${boxId}:`, error)
    } finally {
      if (needsCompensation) {
        void this.creationCompensation
          ?.onCreateSettled(boxId)
          .catch((error) => this.logger.error(`Failed to schedule rejected Box ${boxId} cleanup: ${error}`))
      }
    }
  }

  private async createNeedsCompensation(boxId: string): Promise<boolean> {
    const box = await this.boxRepository.findOne({ where: { id: boxId } }).catch(() => null)
    return box?.creationAdmission !== undefined && box.creationAdmission !== BoxCreationAdmission.ADMITTED
  }

  @WithInstrumentation('box.create_job_completion_update')
  private async updateCreateBoxJob(boxId: string, updateData: Partial<Box>, box: Box): Promise<void> {
    await this.boxRepository.update(boxId, { updateData, entity: box })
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
        const metadata = job.getResultMetadata()
        if (metadata?.daemonVersion && typeof metadata.daemonVersion === 'string') {
          updateData.daemonVersion = metadata.daemonVersion
        }
      } else if (job.status === JobStatus.FAILED) {
        this.logger.error(`START_BOX job ${job.id} failed for box ${boxId}: ${job.errorMessage}`)
        updateData.state = BoxState.ERROR
        const { recoverable, errorReason } = sanitizeBoxError(job.errorMessage)
        // A box created without starting pulls nothing until it starts.
        updateData.errorReason =
          (await this.imagePullFailureService.reasonFor(box, errorReason)) || 'Failed to start box'
        updateData.recoverable = recoverable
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
      } else if (job.status === JobStatus.FAILED) {
        this.logger.error(`STOP_BOX job ${job.id} failed for box ${boxId}: ${job.errorMessage}`)
        updateData.state = BoxState.ERROR
        const { recoverable, errorReason } = sanitizeBoxError(job.errorMessage)
        updateData.errorReason = errorReason || 'Failed to stop box'
        updateData.recoverable = recoverable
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
      } else {
        if (box.state === BoxState.DESTROYED) return false
        this.logger.error(`DESTROY_BOX job ${job.id} failed for box ${boxId}: ${job.errorMessage}`)
        updateData.state = BoxState.ERROR
        const { recoverable, errorReason } = sanitizeBoxError(job.errorMessage)
        updateData.errorReason = errorReason || 'Failed to destroy box'
        updateData.recoverable = recoverable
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
