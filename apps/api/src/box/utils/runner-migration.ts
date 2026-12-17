// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { EntityManager } from 'typeorm'
import { Job } from '../entities/job.entity'
import { JobStatus } from '../enums/job-status.enum'
import { ResourceType } from '../enums/resource-type.enum'
import { Box } from '../entities/box.entity'
import { BoxMigration } from '../entities/box-migration.entity'
import { Runner } from '../entities/runner.entity'
import { JobType } from '../enums/job-type.enum'
import { RunnerState } from '../enums/runner-state.enum'
import { memoryGiBOf } from './memory-allocation'

export const DRAIN_AFTER_SECONDS = 72 * 60 * 60
export const MIGRATION_CAPABILITY = 'checkpoint-migration'
export const migrationJobs = new Set<JobType>([
  JobType.EXPORT_BOX,
  JobType.IMPORT_BOX,
  JobType.ROLLBACK_EXPORT_BOX,
  JobType.ROLLBACK_IMPORT_BOX,
  JobType.DISCARD_EXPORTED_BOX,
])

export function supportsMigration(runner: Runner | null): boolean {
  return (
    runner?.apiVersion === '2' &&
    runner.state === RunnerState.READY &&
    !!runner.capabilities?.includes(MIGRATION_CAPABILITY)
  )
}

export function exportBlockReason(box: Box, source: Runner, prefix?: string): string | null {
  if (box.volumes?.length && box.secrets?.length) return 'Box has attached volumes and secrets'
  if (box.volumes?.length) return 'Box has attached volumes'
  if (box.secrets?.length) return 'Box has secrets'
  if (!prefix) return 'Checkpoint archive storage is not configured'
  if (!supportsMigration(source)) return 'Source runner cannot capture a migration'
  return null
}

// The check occupies the existing BACKUP slot. A regular export receipt,
// another Runner or a different Box version cannot authorize a forced stop.
export async function migrationImageChecks(manager: EntityManager, boxes: Box[]) {
  const results = new Map<string, 'checking' | 'blocked' | 'ready' | 'failed'>()
  if (!boxes.length) return results
  const versions = new Map(boxes.map((box) => [box.id, box]))
  const latest = await manager
    .createQueryBuilder(Job, 'j')
    .distinctOn(['j.resourceId'])
    .where('j.resourceId IN (:...ids)', { ids: [...versions.keys()] })
    .andWhere({ type: JobType.EXPORT_BOX, resourceType: ResourceType.BACKUP })
    .orderBy('j.resourceId')
    .addOrderBy('j.createdAt', 'DESC')
    .getMany()
  for (const job of latest) {
    const box = versions.get(job.resourceId)
    if (!box || box.runnerId !== job.runnerId) continue
    if (!job.completedAt) {
      results.set(box.id, 'checking')
      continue
    }
    if (job.getPayload()?.checkImageAt !== box.updatedAt.toISOString()) continue
    const pin = job.getResultMetadata()?.pinnedImage
    if (job.status !== JobStatus.COMPLETED || typeof pin !== 'string') results.set(box.id, 'failed')
    else results.set(box.id, /^.+@sha256:[0-9a-f]{64}$/.test(pin) ? 'ready' : 'blocked')
  }
  return results
}

export function migrationTargets(box: Box) {
  return {
    regions: [box.region],
    boxClass: box.class,
    excludedRunnerIds: [box.runnerId],
    requiresPrivileged: box.privileged,
    requiredCapability: MIGRATION_CAPABILITY,
    accepts: (runner: Runner) => canReceive(box, runner),
  }
}

export function canReceive(box: Box, runner: Runner | null): boolean {
  return (
    !!runner &&
    supportsMigration(runner) &&
    !runner.unschedulable &&
    !runner.draining &&
    runner.id !== box.runnerId &&
    runner.region === box.region &&
    runner.class === box.class &&
    (!box.privileged || runner.supportsPrivileged) &&
    box.cpu <= runner.cpu &&
    memoryGiBOf(box) <= runner.memoryGiB &&
    box.disk <= runner.diskGiB &&
    box.gpu <= (runner.gpu ?? 0)
  )
}

// All writers take the parent first, including when the migration has no job yet.
export async function lockMigration(manager: EntityManager, boxId: string) {
  const lock = { mode: 'pessimistic_write' as const }
  const box = await manager.findOne(Box, { where: { id: boxId }, lock, loadEagerRelations: false })
  const migration = await manager.findOne(BoxMigration, { where: { boxId }, lock, loadEagerRelations: false })
  if (!box || !migration) return null
  const undisturbed =
    migration.isUndisturbedBy(box) &&
    (await manager
      .createQueryBuilder(Box, 'b')
      .innerJoin(BoxMigration, 'm', 'm.boxId = b.id AND m.updatedAt = b.updatedAt')
      .where('b.id = :boxId', { boxId })
      .getExists())
  return { box, migration, undisturbed }
}

export function restoreRequest(m: BoxMigration, box: Box) {
  return {
    operationId: m.operationId,
    targetSequence: m.targetSequence,
    targetBoxId: box.id,
    mode: 'create',
    archive: m.archive,
    kind: 'disk',
    platformEnv: {
      BOXLITE_BOX_ID: box.id,
      BOXLITE_ORGANIZATION_ID: box.organizationId,
      BOXLITE_REGION_ID: box.region,
    },
  }
}
