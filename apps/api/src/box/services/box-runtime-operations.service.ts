/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { posix as posixPath } from 'node:path'
import {
  BadRequestException,
  ConflictException,
  GatewayTimeoutException,
  Injectable,
  InternalServerErrorException,
  Logger,
  NotFoundException,
  NotImplementedException,
} from '@nestjs/common'
import { DataSource, In, IsNull, Not } from 'typeorm'
import { Box } from '../entities/box.entity'
import { Runner } from '../entities/runner.entity'
import { Job } from '../entities/job.entity'
import { BoxMigration } from '../entities/box-migration.entity'
import { isFilestoreVolume } from '../entities/volume.entity'
import { BoxState } from '../enums/box-state.enum'
import { BoxMigrationState } from '../enums/box-migration-state.enum'
import { RunnerState } from '../enums/runner-state.enum'
import { JobStatus, JobType, ResourceType } from '../dto/job.dto'
import { BoxVolume } from '../dto/box.dto'
import { Organization } from '../../organization/entities/organization.entity'
import { OrganizationService } from '../../organization/services/organization.service'
import { OrganizationBoxLimitsService } from '../../organization/services/organization-box-limits.service'
import { BoxService } from './box.service'
import { JobService } from './job.service'
import { VolumeService } from './volume.service'
import { FilestoreInstanceResolver } from './filestore-instance.resolver'
import { BoxLookupCacheInvalidationService } from './box-lookup-cache-invalidation.service'
import { billingAdmission } from './billing-admission'
import { assertWithinPerBoxLimits, PerBoxLimits } from './per-box-limits'
import { memoryMibOf } from '../utils/memory-allocation'
import { BOX_MONOTONIC_UPDATED_AT_SQL } from '../utils/box-monotonic-updated-at'
import { boxVolumeForDispatch, normalizeLegacySubPath } from '../utils/box-volume.util'
import { validateMountPaths, validateSubpaths } from '../utils/volume-mount-path-validation.util'
import {
  BOX_RESIZE_CAPABILITY,
  RUNTIME_MOUNTS_CAPABILITY,
  runnerSupportsBoxResize,
  runnerSupportsRuntimeMounts,
} from '../utils/runner-box-operations'
import { BoxResourcesResponseDto, ResizeBoxDto } from '../../boxlite-rest/dto/resize-box.dto'
import { MountInfoDto, MountRequestDto } from '../../boxlite-rest/dto/mount.dto'

const OPERATION_WAIT_TIMEOUT_MS = 90_000

function normalizeMountTarget(target: string): string {
  const trimmed = target.trim()
  if (!trimmed.startsWith('/')) {
    return trimmed
  }
  const normalized = posixPath.normalize(trimmed)
  let end = normalized.length
  while (end > 1 && normalized.charCodeAt(end - 1) === 47) {
    end -= 1
  }
  return normalized.slice(0, end)
}

function toMountInfo(volume: BoxVolume, boxState: BoxState): MountInfoDto {
  return {
    source: '',
    managed_volume: volume.volumeId,
    ...(volume.subpath ? { sub_path: volume.subpath } : {}),
    target: volume.mountPath,
    read_only: volume.readOnly ?? false,
    state: volume.mountState === 'preparing' ? 'preparing' : boxState === BoxState.STARTED ? 'mounted' : 'configured',
  }
}

function mapRunnerOperationError(message: string | null | undefined, fallback: string): Error {
  const text = (message || fallback).trim()
  const lower = text.toLowerCase()
  if (lower.includes('unsupported') || lower.includes('not implemented') || lower.includes('requires the native')) {
    return new NotImplementedException({ message: text, code: 'unsupported' })
  }
  if (lower.includes('not found')) {
    return new NotFoundException({ message: text, code: 'not_found' })
  }
  if (lower.includes('invalid state') || lower.includes('already mounted') || lower.includes('conflict')) {
    return new ConflictException({ message: text, code: 'invalid_state' })
  }
  if (
    lower.includes('invalid argument') ||
    lower.includes('cannot shrink') ||
    lower.includes('exceeds') ||
    lower.includes('multiple of')
  ) {
    return new BadRequestException({ message: text, code: 'invalid_argument' })
  }
  return new InternalServerErrorException({ message: text, code: 'internal' })
}

@Injectable()
export class BoxRuntimeOperationsService {
  private readonly logger = new Logger(BoxRuntimeOperationsService.name)

  constructor(
    private readonly dataSource: DataSource,
    private readonly boxService: BoxService,
    private readonly jobService: JobService,
    private readonly volumeService: VolumeService,
    private readonly filestoreInstanceResolver: FilestoreInstanceResolver,
    private readonly organizationService: OrganizationService,
    private readonly organizationBoxLimits: OrganizationBoxLimitsService,
    private readonly lookupCache: BoxLookupCacheInvalidationService,
  ) {}

  async resizeBox(
    boxIdOrName: string,
    organization: Organization,
    dto: ResizeBoxDto,
  ): Promise<BoxResourcesResponseDto> {
    const found = await this.boxService.findOneByIdOrName(boxIdOrName, organization.id)
    this.boxService.assertCommerciallyAdmitted(found)
    billingAdmission.assertAllowed(found.organizationId)
    this.organizationService.assertOrganizationIsNotSuspended(organization)

    if (found.state !== BoxState.STARTED && found.state !== BoxState.STOPPED) {
      throw new ConflictException({
        message: `Box ${found.id} cannot be resized while in state ${found.state}`,
        code: 'invalid_state',
      })
    }

    const isQueryOnly = dto.cpus === undefined && dto.memory_mib === undefined && dto.disk_size_gb === undefined
    if (isQueryOnly) {
      return {
        disk_size_gb: found.disk,
        cpus: found.cpu,
        memory_mib: memoryMibOf(found),
      }
    }

    if (dto.disk_size_gb !== undefined && dto.disk_size_gb < found.disk) {
      throw new BadRequestException({
        message: `Cannot shrink disk from ${found.disk} GiB to ${dto.disk_size_gb} GiB`,
        code: 'invalid_argument',
      })
    }

    const targetCpu = dto.cpus ?? found.cpu
    const targetMemoryMib = dto.memory_mib ?? memoryMibOf(found)
    const targetDisk = dto.disk_size_gb ?? found.disk

    const limits = (await this.organizationBoxLimits.resolve(organization, { forCreation: true })) as PerBoxLimits
    assertWithinPerBoxLimits(targetCpu, targetMemoryMib / 1024, targetDisk, limits)

    const { job, runnerId } = await this.enqueueBoxOperation(
      found.id,
      organization.id,
      JobType.RESIZE_BOX,
      {
        ...(dto.cpus !== undefined ? { cpus: dto.cpus } : {}),
        ...(dto.memory_mib !== undefined ? { memoryMib: dto.memory_mib } : {}),
        ...(dto.disk_size_gb !== undefined ? { diskSizeGb: dto.disk_size_gb } : {}),
      },
      (runner) => {
        if (!runnerSupportsBoxResize(runner)) {
          throw new NotImplementedException({
            message: `Runner ${runner.id} does not advertise ${BOX_RESIZE_CAPABILITY}`,
            code: 'unsupported',
          })
        }
      },
    )

    const completed = await this.awaitJob(found.id, runnerId, job.id, 'Resize operation failed')
    const metadata = completed.getResultMetadata() ?? {}
    return {
      disk_size_gb: typeof metadata.disk_size_gb === 'number' ? metadata.disk_size_gb : targetDisk,
      cpus: typeof metadata.cpus === 'number' ? metadata.cpus : targetCpu,
      memory_mib: typeof metadata.memory_mib === 'number' ? metadata.memory_mib : targetMemoryMib,
    }
  }

  async listMounts(boxIdOrName: string, organizationId: string): Promise<MountInfoDto[]> {
    const box = await this.boxService.findOneByIdOrName(boxIdOrName, organizationId)
    return (box.volumes ?? []).map((vol) => toMountInfo(vol, box.state))
  }

  async getMount(boxIdOrName: string, organizationId: string, rawTarget: string): Promise<MountInfoDto> {
    const target = normalizeMountTarget(rawTarget)
    const box = await this.boxService.findOneByIdOrName(boxIdOrName, organizationId)
    const match = (box.volumes ?? []).find((vol) => normalizeMountTarget(vol.mountPath) === target)
    if (!match) {
      throw new NotFoundException({
        message: `Mount at target '${target}' not found`,
        code: 'not_found',
      })
    }
    return toMountInfo(match, box.state)
  }

  async addMount(boxIdOrName: string, organization: Organization, dto: MountRequestDto): Promise<MountInfoDto> {
    if (dto.source) {
      throw new BadRequestException({
        message: 'Host bind mounts (source) are not supported in cloud; specify managed_volume instead',
        code: 'invalid_argument',
      })
    }
    if (!dto.managed_volume) {
      throw new BadRequestException({
        message: 'managed_volume is required',
        code: 'invalid_argument',
      })
    }

    const target = normalizeMountTarget(dto.target)
    const subpath = normalizeLegacySubPath(dto.sub_path)
    const candidateVolume: BoxVolume = {
      volumeId: dto.managed_volume,
      mountPath: target,
      ...(subpath ? { subpath } : {}),
      readOnly: dto.read_only ?? false,
    }
    validateMountPaths([candidateVolume])
    validateSubpaths([candidateVolume])

    const found = await this.boxService.findOneByIdOrName(boxIdOrName, organization.id)
    this.boxService.assertCommerciallyAdmitted(found)
    billingAdmission.assertAllowed(found.organizationId)
    this.organizationService.assertOrganizationIsNotSuspended(organization)

    const existingTargets = (found.volumes ?? []).map((vol) => normalizeMountTarget(vol.mountPath))
    if (existingTargets.includes(target)) {
      throw new ConflictException({
        message: `Target '${target}' is already mounted on box ${found.id}`,
        code: 'invalid_state',
      })
    }

    const validated = await this.volumeService.validateVolumes(
      organization.id,
      [dto.managed_volume],
      found.environmentId ?? undefined,
    )
    const resolvedVolume = validated.get(dto.managed_volume)
    if (!resolvedVolume) {
      throw new NotFoundException(`Volume '${dto.managed_volume}' not found`)
    }

    const filestoreTarget = isFilestoreVolume(resolvedVolume)
      ? await this.filestoreInstanceResolver.resolve(resolvedVolume.instance, 'configured')
      : undefined

    const dispatchVolume = boxVolumeForDispatch({
      volumeId: resolvedVolume.id,
      mountPath: target,
      ...(subpath ? { subpath } : {}),
      readOnly: dto.read_only ?? false,
      ...(filestoreTarget
        ? {
            filestore: {
              instance: resolvedVolume.instance,
              server: filestoreTarget.server,
              export: filestoreTarget.export,
            },
          }
        : {}),
    })

    const { job, runnerId, boxState } = await this.enqueueBoxOperation(
      found.id,
      organization.id,
      JobType.MOUNT_VOLUME,
      dispatchVolume,
      (runner) => {
        if (!runnerSupportsRuntimeMounts(runner)) {
          throw new NotImplementedException({
            message: `Runner ${runner.id} does not advertise ${RUNTIME_MOUNTS_CAPABILITY}`,
            code: 'unsupported',
          })
        }
      },
      (lockedBox) => {
        if ((lockedBox.volumes ?? []).some((vol) => normalizeMountTarget(vol.mountPath) === target)) {
          throw new ConflictException({
            message: `Target '${target}' is already mounted on box ${lockedBox.id}`,
            code: 'invalid_state',
          })
        }
      },
    )

    const completed = await this.awaitJob(found.id, runnerId, job.id, 'Mount volume operation failed')
    const metadata = completed.getResultMetadata() ?? {}
    const state =
      metadata.state === 'mounted' || metadata.state === 'configured'
        ? metadata.state
        : boxState === BoxState.STARTED
          ? 'mounted'
          : 'configured'
    return {
      source: '',
      managed_volume: resolvedVolume.id,
      ...(dispatchVolume.subpath ? { sub_path: dispatchVolume.subpath } : {}),
      target,
      read_only: dispatchVolume.readOnly ?? false,
      state,
    }
  }

  async removeMount(boxIdOrName: string, organization: Organization, rawTarget: string): Promise<void> {
    const target = normalizeMountTarget(rawTarget)
    const found = await this.boxService.findOneByIdOrName(boxIdOrName, organization.id)
    this.boxService.assertCommerciallyAdmitted(found)
    this.organizationService.assertOrganizationIsNotSuspended(organization)

    const existing = (found.volumes ?? []).find((vol) => normalizeMountTarget(vol.mountPath) === target)
    if (!existing) {
      throw new NotFoundException({
        message: `Mount at target '${target}' not found`,
        code: 'not_found',
      })
    }

    const { job, runnerId } = await this.enqueueBoxOperation(
      found.id,
      organization.id,
      JobType.UNMOUNT_VOLUME,
      {
        mountPath: existing.mountPath,
        volumeId: existing.volumeId,
      },
      (runner) => {
        if (!runnerSupportsRuntimeMounts(runner)) {
          throw new NotImplementedException({
            message: `Runner ${runner.id} does not advertise ${RUNTIME_MOUNTS_CAPABILITY}`,
            code: 'unsupported',
          })
        }
      },
      (lockedBox) => {
        if (!(lockedBox.volumes ?? []).some((vol) => normalizeMountTarget(vol.mountPath) === target)) {
          throw new NotFoundException({
            message: `Mount at target '${target}' not found`,
            code: 'not_found',
          })
        }
      },
    )

    await this.awaitJob(found.id, runnerId, job.id, 'Unmount volume operation failed')
  }

  private async enqueueBoxOperation<T extends JobType.RESIZE_BOX | JobType.MOUNT_VOLUME | JobType.UNMOUNT_VOLUME>(
    boxId: string,
    organizationId: string,
    jobType: T,
    payload: Record<string, any>,
    checkRunner: (runner: Runner) => void,
    checkLockedBox?: (box: Box) => void,
  ): Promise<{ job: Job; runnerId: string; boxState: BoxState }> {
    let lockedBoxSnapshot: Box | undefined
    const result = await this.dataSource.transaction(async (manager) => {
      const box = await manager.findOne(Box, {
        where: { id: boxId, organizationId },
        lock: { mode: 'pessimistic_write' },
        loadEagerRelations: false,
      })
      if (!box) {
        throw new NotFoundException(`Box ${boxId} not found`)
      }
      if (
        box.pending ||
        String(box.state) !== String(box.desiredState) ||
        (box.state !== BoxState.STARTED && box.state !== BoxState.STOPPED)
      ) {
        throw new ConflictException({
          message: `Box ${box.id} must be idle and either started or stopped (current state: ${box.state})`,
          code: 'invalid_state',
        })
      }
      checkLockedBox?.(box)

      if (
        await manager.exists(BoxMigration, {
          where: { boxId: box.id, state: Not(BoxMigrationState.COMPLETED) },
        })
      ) {
        throw new ConflictException({
          message: `Box ${box.id} is migrating`,
          code: 'invalid_state',
        })
      }

      const runner = box.runnerId
        ? await manager.findOneBy(Runner, {
            id: box.runnerId,
            state: RunnerState.READY,
            apiVersion: '2',
            draining: false,
          })
        : null
      if (!runner) {
        throw new ConflictException({
          message: `Runner for box ${box.id} is not ready`,
          code: 'invalid_state',
        })
      }
      checkRunner(runner)

      if (
        await manager.exists(Job, {
          where: {
            resourceType: In([ResourceType.BOX, ResourceType.BACKUP]),
            resourceId: box.id,
            runnerId: runner.id,
            completedAt: IsNull(),
          },
        })
      ) {
        throw new ConflictException({
          message: `Box ${box.id} already has an operation in progress`,
          code: 'invalid_state',
        })
      }

      const job = await this.jobService.createJob(manager, jobType, runner.id, ResourceType.BOX, box.id, payload)
      const stamped = await manager
        .createQueryBuilder()
        .update(Box)
        .set({ pending: true, updatedAt: () => BOX_MONOTONIC_UPDATED_AT_SQL })
        .where('id = :id', { id: box.id })
        .returning(['updatedAt'])
        .execute()
      box.updatedAt = (stamped.raw as Array<{ updatedAt: Date }>)[0]?.updatedAt ?? box.updatedAt
      box.pending = true
      lockedBoxSnapshot = box
      return { job, runnerId: runner.id, boxState: box.state }
    })

    if (lockedBoxSnapshot) {
      await this.lookupCache.invalidateAndWait({
        id: lockedBoxSnapshot.id,
        organizationId: lockedBoxSnapshot.organizationId,
        name: lockedBoxSnapshot.name,
        runnerId: lockedBoxSnapshot.runnerId,
        state: lockedBoxSnapshot.state,
        desiredState: lockedBoxSnapshot.desiredState,
        pending: true,
        autoResume: lockedBoxSnapshot.autoResume,
        autoStop: lockedBoxSnapshot.autoStop,
        creationAdmission: lockedBoxSnapshot.creationAdmission,
        updatedAt: lockedBoxSnapshot.updatedAt,
      })
    }

    return result
  }

  private async awaitJob(boxId: string, runnerId: string, jobId: string, fallbackError: string): Promise<Job> {
    const deadline = Date.now() + OPERATION_WAIT_TIMEOUT_MS
    await this.jobService.notifyRunner(runnerId, jobId)
    let settled: Job | null
    try {
      settled = await this.jobService.waitJobCompletion(jobId, OPERATION_WAIT_TIMEOUT_MS)
    } catch (error) {
      this.logger.warn(`Timed out waiting for job ${jobId}: ${error}`)
      throw new GatewayTimeoutException({
        message: `Operation timed out waiting for runner completion`,
        code: 'timeout',
      })
    }
    if (!settled) {
      throw new InternalServerErrorException({ message: fallbackError, code: 'internal' })
    }
    if (settled.status === JobStatus.FAILED) {
      throw mapRunnerOperationError(settled.errorMessage, fallbackError)
    }
    await this.waitForBoxSettlement(boxId, settled.completedAt, deadline)
    return settled
  }

  private async waitForBoxSettlement(boxId: string, completedAt: Date | null, deadline: number): Promise<void> {
    if (typeof this.dataSource.getRepository !== 'function') {
      return
    }
    const repo = this.dataSource.getRepository(Box)
    const completedAtMs = completedAt ? new Date(completedAt).getTime() : Number.NaN
    while (Date.now() < deadline) {
      const current = await repo.findOne({ where: { id: boxId }, select: ['id', 'pending', 'updatedAt'] })
      const updatedAtMs = current?.updatedAt ? new Date(current.updatedAt).getTime() : Number.NaN
      if (
        !current ||
        !current.pending ||
        (!Number.isNaN(completedAtMs) && !Number.isNaN(updatedAtMs) && updatedAtMs >= completedAtMs)
      ) {
        return
      }
      await new Promise((resolve) => setTimeout(resolve, 50))
    }
    throw new GatewayTimeoutException({
      message: `Operation timed out waiting for box state settlement`,
      code: 'timeout',
    })
  }
}
