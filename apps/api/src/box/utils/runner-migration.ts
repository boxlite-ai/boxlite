// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { isDeepStrictEqual } from 'node:util'
import { DataSource, EntityManager } from 'typeorm'
import { PlatformReason } from '../../common/context/platform-reason.enum'
import { Job } from '../entities/job.entity'
import { JobStatus } from '../enums/job-status.enum'
import { ResourceType } from '../enums/resource-type.enum'
import { Box } from '../entities/box.entity'
import { BoxMigration } from '../entities/box-migration.entity'
import { Runner } from '../entities/runner.entity'
import { JobType } from '../enums/job-type.enum'
import { RunnerState } from '../enums/runner-state.enum'
import { memoryGiBOf } from './memory-allocation'
import { MIGRATION_CURRENT } from './migration-eligibility'
import { outboundJobFields, requiresExtendedOutbound, supportsExtendedOutbound } from './extended-outbound'
import { checkpointPlatformEnv } from './checkpoint-archive'
import type { MigrationBindings } from './migration-bindings'
import {
  requiresVolumeMountOptions,
  runnerSupportsVolumeMountOptions,
  VOLUME_MOUNT_OPTIONS_CAPABILITY,
} from './runner-volume-mount-options'

export const DRAIN_AFTER_SECONDS = 72 * 60 * 60
export const MIGRATION_CAPABILITY = 'checkpoint-migration-v2'
export const migrationJobs = new Set<JobType>([
  JobType.EXPORT_BOX,
  JobType.IMPORT_BOX,
  JobType.ROLLBACK_EXPORT_BOX,
  JobType.ROLLBACK_IMPORT_BOX,
  JobType.DISCARD_EXPORTED_BOX,
])

export function canRunMigrationJob(job: Job, capabilities: string[]): boolean {
  if (
    !migrationJobs.has(job.type) &&
    (job.type !== JobType.STOP_BOX || job.getPayload()?.reason !== PlatformReason.RUNNER_DRAIN)
  )
    return true
  const volumes = job.payload && job.getPayload<{ bindings?: MigrationBindings }>()?.bindings?.volumes
  return (
    capabilities.includes(MIGRATION_CAPABILITY) &&
    (!volumes ||
      volumes.every(
        (v) =>
          (!v.filestore || capabilities.includes('filestore')) &&
          (!v.readOnly || capabilities.includes(VOLUME_MOUNT_OPTIONS_CAPABILITY)),
      ))
  )
}

export function supportsMigration(runner: Runner | null): boolean {
  return (
    runner?.apiVersion === '2' &&
    runner.state === RunnerState.READY &&
    !!runner.capabilities?.includes(MIGRATION_CAPABILITY)
  )
}

export function exportBlockReason(box: Box, source: Runner, prefix?: string): string | null {
  if (!prefix) return 'Checkpoint archive storage is not configured'
  if (
    !supportsMigration(source) ||
    !supportsBindings(box, source) ||
    (requiresExtendedOutbound(box) && !supportsExtendedOutbound(source))
  ) {
    return CAPTURE_BLOCK
  }
  return null
}

export const CAPTURE_BLOCK = 'Source runner cannot capture a migration'
export const MOUNT_BLOCK = 'Unsupported source mounts for migration'
export const IMAGE_BLOCK =
  'Missing image digest and verified local restart configuration. Restore the source image cache'
const AGENT_CHECK = 'Checking destination Agent tools, volumes, secrets and restart image'
export const AGENT_BLOCK = 'Destination Agent tools, volumes, secrets or restart image unavailable. Waiting to retry'

export type SourceCheck =
  | 'checking'
  | 'blocked'
  | 'mounts'
  | { retryAt: number }
  | {
      source: { sourceNativeId: string; pinnedImage: string; agentMounts: string; requiresImage: boolean }
      bindings?: MigrationBindings
      agentsFor?: string
    }

const AGENT_READY_MS = 3 * 60_000
export const PROBE_RETRY_MS = 5 * 60_000

type AgentTarget =
  | { state: 'ready'; id: string; expiresAt: number; reason: string }
  | { state: 'probe'; id: string; reason: string }
  | { state: 'wait'; reason: string }

// A preflight selected before retirement can reach the queue after it.
// Recheck on each decommission pass, even when no Runner is still draining.
export async function expireMigrationProbes(dataSource: DataSource) {
  await dataSource.query(
    `UPDATE job j SET status = 'FAILED', "completedAt" = now(), "updatedAt" = now(),
       version = version + 1, "errorMessage" = 'Runner can no longer claim the migration check'
     WHERE j.status = 'PENDING' AND j."startedAt" IS NULL
       AND j."resourceType" = $1
       AND ((j.type = $2 AND j.payload::jsonb ? 'checkAgentsFor')
         OR (j.type = $3 AND j.payload::jsonb ? 'checkImageAt'))
       AND NOT EXISTS (
         SELECT 1 FROM runner r WHERE r.id::text = j."runnerId" AND r.state <> $4
           AND r."apiVersion" = '2' AND r.capabilities ? $5
       )`,
    [ResourceType.BACKUP, JobType.IMPORT_BOX, JobType.EXPORT_BOX, RunnerState.DECOMMISSIONED, MIGRATION_CAPABILITY],
  )
}

// The replacement must already exist. Bound deletion to older terminal
// checks for this Box and leave real backup jobs and in-flight probes alone.
// An Agent retry supersedes only that destination's previous check.
export async function pruneMigrationProbes(manager: EntityManager, job: Job) {
  const agentRetry = job.type === JobType.IMPORT_BOX && !!job.getPayload()?.checkAgentsFor
  await manager.query(
    `DELETE FROM job old USING job replacement
     WHERE replacement.id = $1 AND old."resourceId" = replacement."resourceId"
       AND old."resourceType" = $2 AND old."createdAt" < replacement."createdAt"
       AND old.status IN ('COMPLETED','FAILED') AND old."completedAt" IS NOT NULL
       AND ((old.type = $3 AND old.payload::jsonb ? 'checkImageAt' AND NOT $5)
         OR (old.type = $4 AND old.payload::jsonb ? 'checkAgentsFor'
             AND (NOT $5 OR old."runnerId" = replacement."runnerId")))`,
    [job.id, ResourceType.BACKUP, JobType.EXPORT_BOX, JobType.IMPORT_BOX, agentRetry],
  )
}

export async function migrationAgentTarget(
  manager: EntityManager,
  boxId: string,
  candidates: string[],
  sourceJobId: string,
  bindings?: MigrationBindings,
): Promise<AgentTarget> {
  const checks = await manager
    .createQueryBuilder(Job, 'j')
    .distinctOn(['j.runnerId'])
    .where({ type: JobType.IMPORT_BOX, resourceType: ResourceType.BACKUP, resourceId: boxId })
    .orderBy('j.runnerId')
    .addOrderBy('j.createdAt', 'DESC')
    .getMany()
  const now = Date.now()
  const latest = new Map(checks.map((job) => [job.runnerId, job]))
  let untested: string | undefined
  let retry: string | undefined
  let oldest = now - PROBE_RETRY_MS
  let pending = false
  for (const id of candidates) {
    const job = latest.get(id)
    // The incomplete job slot is per Runner. A stranded probe cannot block another target.
    if (job && !job.completedAt) {
      pending = true
      continue
    }
    if (
      !job ||
      job.getPayload()?.checkAgentsFor !== sourceJobId ||
      !isDeepStrictEqual(job.getPayload()?.bindings, bindings)
    ) {
      untested ??= id
      continue
    }
    const completed = job.completedAt.getTime()
    if (job.status === JobStatus.COMPLETED && job.getResultMetadata()?.agentsReady === true) {
      const expiresAt = Math.min(job.createdAt.getTime(), completed) + AGENT_READY_MS
      if (expiresAt > now) return { state: 'ready', id, expiresAt, reason: 'Destination migration checks passed' }
      // Refresh an expired success immediately. Only failures incur backoff.
      untested ??= id
      continue
    }
    if (completed <= oldest) {
      retry = id
      oldest = completed
    }
  }
  const id = untested ?? retry
  if (id) return { state: 'probe', id, reason: AGENT_CHECK }
  return { state: 'wait', reason: pending ? AGENT_CHECK : AGENT_BLOCK }
}

// The check occupies the existing BACKUP slot. A regular export receipt,
// another Runner or a different Box version cannot authorize a forced stop.
export async function migrationImageChecks(manager: EntityManager, boxes: Box[]) {
  const results = new Map<string, SourceCheck>()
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
    if (
      job.getPayload()?.checkImageAt !== box.updatedAt.toISOString() ||
      job.getPayload()?.capability !== MIGRATION_CAPABILITY
    )
      continue
    const { pinnedImage: pin, agentMounts, requiresImage, sourceNativeId } = job.getResultMetadata() ?? {}
    const failure = { retryAt: job.completedAt.getTime() + PROBE_RETRY_MS }
    if (job.status !== JobStatus.COMPLETED || typeof pin !== 'string') results.set(box.id, failure)
    else if (agentMounts === 'unsupported') results.set(box.id, 'mounts')
    else if (!/^.+@sha256:[0-9a-f]{64}$/.test(pin)) {
      if (Date.now() < failure.retryAt) results.set(box.id, 'blocked')
    } else if (
      (agentMounts !== 'none' && agentMounts !== 'required') ||
      typeof sourceNativeId !== 'string' ||
      !sourceNativeId
    ) {
      results.set(box.id, failure)
    } else {
      results.set(box.id, {
        source: { sourceNativeId, pinnedImage: pin, agentMounts, requiresImage: requiresImage === true },
        bindings: job.getPayload()?.bindings,
        agentsFor:
          agentMounts === 'required' || requiresImage || box.volumes?.length || box.secrets?.length
            ? job.id
            : undefined,
      })
    }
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

function supportsBindings(box: Box, runner: Runner): boolean {
  return (
    (!requiresVolumeMountOptions(box.volumes) || runnerSupportsVolumeMountOptions(runner)) &&
    (!box.volumes?.some((v) => v.filestore) || !!runner.capabilities?.includes('filestore'))
  )
}

export function canReceive(box: Box, runner: Runner | null): boolean {
  return (
    !!runner &&
    supportsMigration(runner) &&
    (!requiresExtendedOutbound(box) || supportsExtendedOutbound(runner, box)) &&
    supportsBindings(box, runner) &&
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
export async function lockMigration(manager: EntityManager, boxId: string, onLocked?: 'skip_locked') {
  const lock = { mode: 'pessimistic_write' as const, onLocked }
  const box = await manager.findOne(Box, { where: { id: boxId }, lock, loadEagerRelations: false })
  if (!box) return null
  const migration = await manager.findOne(BoxMigration, { where: { boxId }, lock, loadEagerRelations: false })
  if (!migration) return null
  const undisturbed = await manager
    .createQueryBuilder(Box, 'b')
    .innerJoin(BoxMigration, 'm', 'm.boxId = b.id')
    .where(`b.id = :boxId AND ${MIGRATION_CURRENT}`, { boxId })
    .getExists()
  return { box, migration, undisturbed }
}

export function restoreRequest(m: BoxMigration, box: Box, rollback = false) {
  if (!m.archive) throw new Error('A migration target requires a captured archive')
  const { bindings, platformEnv, ...archive } = m.archive
  return {
    ...(!rollback && outboundJobFields(box)),
    operationId: m.operationId,
    targetSequence: m.targetSequence,
    targetBoxId: box.id,
    mode: 'create',
    archive,
    bindings,
    kind: 'disk',
    platformEnv: platformEnv ?? checkpointPlatformEnv(box),
  }
}
