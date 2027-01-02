// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { moveBinding } from '../outbound-proxy/proxy-disk'
import { Injectable } from '@nestjs/common'
import { DataSource, EntityManager } from 'typeorm'
import { Box } from '../entities/box.entity'
import { BoxMigration } from '../entities/box-migration.entity'
import { Job } from '../entities/job.entity'
import { Runner } from '../entities/runner.entity'
import { BoxMigrationState as State } from '../enums/box-migration-state.enum'
import { BoxState } from '../enums/box-state.enum'
import { JobStatus } from '../enums/job-status.enum'
import { JobType } from '../enums/job-type.enum'
import { ResourceType } from '../enums/resource-type.enum'
import { BOX_MONOTONIC_UPDATED_AT_SQL } from '../utils/box-monotonic-updated-at'
import { validateArchive } from '../utils/checkpoint-archive'
import { ownsMigrationVolumes } from '../utils/migration-bindings'
import { canReceive, lockMigration, migrationJobs, IMAGE_BLOCK, MOUNT_BLOCK } from '../utils/runner-migration'
import { BoxLookupCacheInvalidationService } from './box-lookup-cache-invalidation.service'

const MAX_CONSECUTIVE_IMPORT_FAILURES = 3
const INVALID_EXPORT = 'Invalid migration export receipt'

export function isMigrationJobType(type: JobType): boolean {
  return migrationJobs.has(type)
}

@Injectable()
export class BoxMigrationJobReceiver {
  constructor(
    private readonly dataSource: DataSource,
    private readonly cache: BoxLookupCacheInvalidationService,
  ) {}

  private async importFailedRepeatedly(em: EntityManager, m: BoxMigration): Promise<boolean> {
    const attempts = await em.find(Job, {
      select: { resultMetadata: true },
      where: {
        resourceType: ResourceType.BACKUP,
        resourceId: m.boxId,
        runnerId: m.runnerId,
        type: JobType.IMPORT_BOX,
        status: JobStatus.FAILED,
      },
      order: { createdAt: 'DESC' },
      take: MAX_CONSECUTIVE_IMPORT_FAILURES,
    })
    // A timeout may hide a successful restore. Only matching failure
    // receipts count towards the limit for this operation.
    return (
      attempts.length === MAX_CONSECUTIVE_IMPORT_FAILURES &&
      attempts.every((attempt) => {
        const receipt = attempt.getResultMetadata()
        return (
          receipt?.operationId === m.operationId && receipt.targetSequence === m.targetSequence && !receipt.nativeId
        )
      })
    )
  }

  async handleJobCompletion(job: Job, onLocked?: 'skip_locked'): Promise<void> {
    if (job.type === JobType.EXPORT_BOX && job.getPayload()?.checkImageAt) return
    if (job.type === JobType.IMPORT_BOX && job.getPayload()?.checkAgentsFor) return
    if (
      job.resourceType !== ResourceType.BACKUP ||
      (job.status !== JobStatus.COMPLETED && job.status !== JobStatus.FAILED)
    )
      return
    const moved = await this.dataSource.transaction(async (em) => {
      const locked = await lockMigration(em, job.resourceId, onLocked)
      if (!locked) return
      const { box, migration: m, undisturbed } = locked
      const payload = job.getPayload()
      if (m.activeJobId !== job.id || (payload?.operationId ?? payload?.checkpointId) !== m.operationId) return
      const targetJob = job.type === JobType.IMPORT_BOX || job.type === JobType.ROLLBACK_IMPORT_BOX
      if (job.runnerId !== (targetJob ? m.runnerId : m.sourceRunnerId)) return
      const success = job.status === JobStatus.COMPLETED
      const result = job.getResultMetadata()
      let reason = success ? null : (job.errorMessage || 'Runner job failed').slice(0, 512)
      let moved = false
      switch (job.type) {
        case JobType.EXPORT_BOX: {
          if (m.state !== State.PENDING_EXPORT || m.exportJobId !== job.id) return
          const archive = validateArchive(result, {
            id: m.operationId,
            exportJobId: job.id,
            sourceBoxId: box.id,
            arcPath: m.arcPath,
            kind: 'disk',
          })
          if (success && archive && typeof result?.sourceNativeId === 'string' && result.sourceNativeId.length > 0) {
            m.archive = {
              ...archive,
              sourceNativeId: result.sourceNativeId,
              requiresAgents: result.requiresAgents === true,
              ...(payload.bindings ? { bindings: payload.bindings } : {}),
              ...(result.requiresImage === true ? { requiresImage: true } : {}),
            }
          } else if (success) {
            reason = INVALID_EXPORT
          }
          const source = await em.findOneBy(Runner, { id: job.runnerId })
          m.state = m.archive && undisturbed && source?.draining ? State.PENDING_IMPORT : State.PENDING_ROLLBACK
          break
        }
        case JobType.IMPORT_BOX: {
          if (m.state !== State.PENDING_IMPORT) return
          const target = await em.findOne(Runner, { where: { id: job.runnerId }, lock: { mode: 'pessimistic_read' } })
          const valid =
            result?.operationId === m.operationId &&
            result?.targetSequence === m.targetSequence &&
            typeof result?.nativeId === 'string' &&
            result.nativeId.length > 0
          if (!undisturbed || !canReceive(box, target) || (success && !valid)) {
            m.state = State.PENDING_ROLLBACK
            if (success && !valid) reason = 'Invalid migration import receipt'
          } else if (success && !(await ownsMigrationVolumes(em, box))) {
            m.state = State.PENDING_ROLLBACK
            reason = 'Box volume is missing, unavailable or unauthorized'
          } else if (success && (!target || !(await moveBinding(em, box, m, target, result.nativeId as string)))) {
            m.state = State.PENDING_ROLLBACK
          } else if (success) {
            const stamped = await em
              .createQueryBuilder()
              .update(Box)
              .set({ runnerId: job.runnerId, updatedAt: () => BOX_MONOTONIC_UPDATED_AT_SQL })
              .where('id = :id', { id: box.id })
              .returning(['updatedAt'])
              .execute()
            box.runnerId = job.runnerId
            box.updatedAt = stamped.raw[0].updatedAt
            m.state = State.PENDING_DISCARD_EXPORTED
            moved = true
          } else if (result && (await this.importFailedRepeatedly(em, m))) {
            m.state = State.PENDING_ROLLBACK
          }
          break
        }
        case JobType.ROLLBACK_IMPORT_BOX:
          if (m.state !== State.PENDING_ROLLBACK) return
          if (success) m.runnerId = null
          break
        case JobType.ROLLBACK_EXPORT_BOX:
          if (m.state !== State.PENDING_ROLLBACK) return
          if (success) {
            m.arcPath = ''
            // Cleanup failures can replace the original capture diagnosis.
            if (undisturbed && !m.archive && m.exportJobId) {
              const capture = await em.findOneBy(Job, { id: m.exportJobId })
              const refusal = capture?.getResultMetadata()
              if (capture?.status === JobStatus.FAILED && refusal?.operationId === m.operationId) {
                if (refusal.sourceBlock === 'mounts') reason = MOUNT_BLOCK
                if (refusal.sourceBlock === 'image') reason = IMAGE_BLOCK
              }
              if (!reason && box.state === BoxState.ERROR && capture?.getPayload()?.checkpointId === m.operationId) {
                reason =
                  capture.status === JobStatus.COMPLETED
                    ? INVALID_EXPORT
                    : capture.errorMessage?.slice(0, 512) || 'Source could not verify a stopped, readable disk'
              }
              if (reason) m.state = State.PENDING_EXPORT
            }
          }
          break
        case JobType.DISCARD_EXPORTED_BOX:
          if (m.state !== State.PENDING_DISCARD_EXPORTED) return
          if (success) {
            m.arcPath = ''
            m.runnerId = null
            m.state = State.COMPLETED
            m.archive = null
          }
          break
        default:
          return
      }
      m.activeJobId = null
      // A successful rollback step does not resolve the reason the transfer was rejected.
      if (reason || m.state !== State.PENDING_ROLLBACK) m.blockReason = reason
      await em.save(BoxMigration, m)
      return moved ? box : null
    })
    if (moved) await this.cache.invalidateAndWait(moved)
  }
}
