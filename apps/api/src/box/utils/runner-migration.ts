// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { EntityManager } from 'typeorm'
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
