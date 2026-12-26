/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { posix as posixPath } from 'node:path'
import {
  BadRequestException,
  ConflictException,
  GatewayTimeoutException,
  HttpException,
  HttpStatus,
  Injectable,
  InternalServerErrorException,
  NotFoundException,
  NotImplementedException,
} from '@nestjs/common'
import { DataSource, In, IsNull } from 'typeorm'
import { Box } from '../entities/box.entity'
import { Runner } from '../entities/runner.entity'
import { Job } from '../entities/job.entity'
import { isFilestoreVolume } from '../entities/volume.entity'
import { BoxState } from '../enums/box-state.enum'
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
import { billingAdmission } from './billing-admission'
import { assertWithinPerBoxLimits } from './per-box-limits'
import { memoryMibOf } from '../utils/memory-allocation'
import { boxVolumeForDispatch, normalizeLegacySubPath } from '../utils/box-volume.util'
import { validateMountPaths, validateSubpaths } from '../utils/volume-mount-path-validation.util'
import {
  BOX_RESIZE_CAPABILITY,
  RUNTIME_MOUNTS_CAPABILITY,
  resizeResult,
  runnerSupportsBoxResize,
  runnerSupportsRuntimeMounts,
} from '../utils/runner-box-operations'
import { BoxResourcesResponseDto, ResizeBoxDto } from '../../boxlite-rest/dto/resize-box.dto'
import { MountInfoDto, MountRequestDto } from '../../boxlite-rest/dto/mount.dto'

const OPERATION_WAIT_TIMEOUT_MS = 90_000

function normalizeMountTarget(target: string): string {
  const trimmed = target.trim()
  if (!trimmed.startsWith('/')) return trimmed
  const normalized = posixPath.normalize(trimmed)
  return normalized.length > 1 && normalized.endsWith('/') ? normalized.slice(0, -1) : normalized
}

function toMountInfo(volume: BoxVolume, boxState: BoxState): MountInfoDto {
  return {
    source: '',
    managed_volume: volume.volumeId,
    ...(volume.subpath ? { sub_path: volume.subpath } : {}),
    target: volume.mountPath,
    read_only: volume.readOnly ?? false,
    state: boxState === BoxState.STARTED ? 'mounted' : 'configured',
  }
}

function mapRunnerError(message: string | null | undefined, fallback: string): Error {
  const text = (message || fallback).trim()
  const lower = text.toLowerCase()
  const code = /\(code=(\d+)\)$/.exec(text)?.[1]
  switch (code) {
    case '2':
      return new NotFoundException({ message: text, code: 'not_found' })
    case '3':
      return new ConflictException({ message: text, code: 'already_exists' })
    case '4':
      return new ConflictException({ message: text, code: 'invalid_state' })
    case '5':
      return new BadRequestException({ message: text, code: 'invalid_argument' })
    case '11':
      return new ConflictException({ message: text, code: 'stopped' })
    case '13':
    case '19':
      return new NotImplementedException({ message: text, code: 'unsupported' })
    case '20':
      return new HttpException({ message: text, code: 'resource_exhausted' }, HttpStatus.TOO_MANY_REQUESTS)
  }
  if (lower.includes('unsupported') || lower.includes('not implemented') || lower.includes('requires the native')) {
    return new NotImplementedException({ message: text, code: 'unsupported' })
  }
  if (lower.includes('not found')) return new NotFoundException({ message: text, code: 'not_found' })
  if (lower.includes('invalid state') || lower.includes('already mounted') || lower.includes('conflict')) {
    return new ConflictException({ message: text, code: 'invalid_state' })
  }
  if (lower.includes('invalid argument') || lower.includes('cannot shrink') || lower.includes('exceeds')) {
    return new BadRequestException({ message: text, code: 'invalid_argument' })
  }
  return new InternalServerErrorException({ message: text, code: 'internal' })
}

@Injectable()
export class BoxRuntimeOperationsService {
  constructor(
    private readonly dataSource: DataSource,
    private readonly boxService: BoxService,
    private readonly jobService: JobService,
    private readonly volumeService: VolumeService,
    private readonly filestoreInstanceResolver: FilestoreInstanceResolver,
    private readonly organizationService: OrganizationService,
    private readonly organizationBoxLimits: OrganizationBoxLimitsService,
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

    if (dto.cpus === undefined && dto.memory_mib === undefined && dto.disk_size_gb === undefined) {
      return { disk_size_gb: found.disk, cpus: found.cpu, memory_mib: memoryMibOf(found) }
    }
    const limits = await this.organizationBoxLimits.resolve(organization, { forCreation: true })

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
      (box) => {
        // A downgrade can leave existing allocations above the new limits. Only growth consumes a grant.
        const memory = memoryMibOf(box)
        const cpu = dto.cpus ?? box.cpu
        const memoryMib = dto.memory_mib ?? memory
        const disk = dto.disk_size_gb ?? box.disk
        if (disk < box.disk) {
          throw new BadRequestException({
            message: `Cannot shrink disk from ${box.disk} GiB to ${disk} GiB`,
            code: 'invalid_argument',
          })
        }
        assertWithinPerBoxLimits(cpu, memoryMib / 1024, disk, {
          ...limits,
          maxCpuPerBox: cpu > box.cpu ? limits.maxCpuPerBox : 0,
          maxMemoryPerBox: memoryMib > memory ? limits.maxMemoryPerBox : 0,
          maxDiskPerBox: disk > box.disk ? limits.maxDiskPerBox : 0,
        })
      },
    )

    const completed = await this.awaitJob(runnerId, job.id, 'Resize operation failed')
    const resources = resizeResult(completed.getResultMetadata())
    if (!resources) throw new InternalServerErrorException({ message: 'Missing resize result', code: 'internal' })
    return resources
  }

  async listMounts(boxIdOrName: string, organizationId: string): Promise<MountInfoDto[]> {
    const box = await this.boxService.findOneByIdOrName(boxIdOrName, organizationId)
    return (box.volumes ?? []).map((vol) => toMountInfo(vol, box.state))
  }

  async getMount(boxIdOrName: string, organizationId: string, rawTarget: string): Promise<MountInfoDto | null> {
    const target = normalizeMountTarget(rawTarget)
    const box = await this.boxService.findOneByIdOrName(boxIdOrName, organizationId)
    const match = (box.volumes ?? []).find((vol) => normalizeMountTarget(vol.mountPath) === target)
    return match ? toMountInfo(match, box.state) : null
  }

  async addMount(boxIdOrName: string, organization: Organization, dto: MountRequestDto): Promise<MountInfoDto> {
    if (dto.source) {
      throw new BadRequestException({
        message: 'Host bind mounts (source) are not supported in cloud; specify managed_volume instead',
        code: 'invalid_argument',
      })
    }
    if (!dto.managed_volume) {
      throw new BadRequestException({ message: 'managed_volume is required', code: 'invalid_argument' })
    }

    const target = normalizeMountTarget(dto.target)
    const subpath = normalizeLegacySubPath(dto.sub_path)
    const candidate: BoxVolume = {
      volumeId: dto.managed_volume,
      mountPath: target,
      ...(subpath ? { subpath } : {}),
      readOnly: dto.read_only ?? false,
    }
    validateMountPaths([candidate])
    validateSubpaths([candidate])

    const found = await this.boxService.findOneByIdOrName(boxIdOrName, organization.id)
    this.boxService.assertCommerciallyAdmitted(found)
    billingAdmission.assertAllowed(found.organizationId)
    this.organizationService.assertOrganizationIsNotSuspended(organization)

    const validated = await this.volumeService.validateVolumes(
      organization.id,
      [dto.managed_volume],
      found.environmentId ?? undefined,
    )
    const resolvedVolume = validated.get(dto.managed_volume)
    if (!resolvedVolume) throw new NotFoundException(`Volume '${dto.managed_volume}' not found`)

    const filestoreTarget = isFilestoreVolume(resolvedVolume)
      ? await this.filestoreInstanceResolver.resolve(resolvedVolume.instance, 'configured')
      : undefined
    const dispatchVolume = boxVolumeForDispatch({
      ...candidate,
      volumeId: resolvedVolume.id,
      ...(filestoreTarget ? { filestore: { instance: resolvedVolume.instance, ...filestoreTarget } } : {}),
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
      (box) => {
        if ((box.volumes ?? []).some((v) => normalizeMountTarget(v.mountPath) === target)) {
          throw new ConflictException({ message: `Target '${target}' is already mounted`, code: 'invalid_state' })
        }
      },
    )

    const completed = await this.awaitJob(runnerId, job.id, 'Mount volume operation failed')
    const metadata = completed.getResultMetadata() ?? {}
    return {
      source: '',
      managed_volume: resolvedVolume.id,
      ...(dispatchVolume.subpath ? { sub_path: dispatchVolume.subpath } : {}),
      target,
      read_only: dispatchVolume.readOnly ?? false,
      state:
        metadata.state === 'mounted' || metadata.state === 'configured'
          ? metadata.state
          : boxState === BoxState.STARTED
            ? 'mounted'
            : 'configured',
    }
  }

  async removeMount(boxIdOrName: string, organization: Organization, rawTarget: string): Promise<void> {
    const target = normalizeMountTarget(rawTarget)
    const found = await this.boxService.findOneByIdOrName(boxIdOrName, organization.id)
    this.boxService.assertCommerciallyAdmitted(found)
    this.organizationService.assertOrganizationIsNotSuspended(organization)

    let payload: { mountPath: string; volumeId: string } | undefined
    const { job, runnerId } = await this.enqueueBoxOperation(
      found.id,
      organization.id,
      JobType.UNMOUNT_VOLUME,
      () => payload ?? {},
      (runner) => {
        if (!runnerSupportsRuntimeMounts(runner)) {
          throw new NotImplementedException({
            message: `Runner ${runner.id} does not advertise ${RUNTIME_MOUNTS_CAPABILITY}`,
            code: 'unsupported',
          })
        }
      },
      (box) => {
        const existing = (box.volumes ?? []).find((v) => normalizeMountTarget(v.mountPath) === target)
        if (!existing)
          throw new NotFoundException({ message: `Mount at target '${target}' not found`, code: 'not_found' })
        payload = { mountPath: existing.mountPath, volumeId: existing.volumeId }
      },
    )

    await this.awaitJob(runnerId, job.id, 'Unmount volume operation failed')
  }

  private async enqueueBoxOperation<T extends JobType.RESIZE_BOX | JobType.MOUNT_VOLUME | JobType.UNMOUNT_VOLUME>(
    boxId: string,
    organizationId: string,
    jobType: T,
    payload: Record<string, any> | (() => Record<string, any>),
    checkRunner: (runner: Runner) => void,
    checkLockedBox?: (box: Box) => void,
  ): Promise<{ job: Job; runnerId: string; boxState: BoxState }> {
    return this.dataSource.transaction(async (manager) => {
      const box = await manager.findOne(Box, {
        where: { id: boxId, organizationId },
        lock: { mode: 'pessimistic_write' },
        loadEagerRelations: false,
      })
      if (!box) throw new NotFoundException(`Box ${boxId} not found`)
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

      const runner = box.runnerId
        ? await manager.findOneBy(Runner, {
            id: box.runnerId,
            state: RunnerState.READY,
            apiVersion: '2',
            draining: false,
          })
        : null
      if (!runner)
        throw new ConflictException({ message: `Runner for box ${box.id} is not ready`, code: 'invalid_state' })
      checkRunner(runner)

      const hasActiveJob = await manager.exists(Job, {
        where: {
          resourceType: In([ResourceType.BOX, ResourceType.BACKUP]),
          resourceId: box.id,
          runnerId: runner.id,
          completedAt: IsNull(),
        },
      })
      if (hasActiveJob) {
        throw new ConflictException({
          message: `Box ${box.id} already has an operation in progress`,
          code: 'invalid_state',
        })
      }

      const resolvedPayload = typeof payload === 'function' ? payload() : payload
      const job = await this.jobService.createJob(
        manager,
        jobType,
        runner.id,
        ResourceType.BOX,
        box.id,
        resolvedPayload,
      )
      await manager.createQueryBuilder().update(Box).set({ pending: true }).where('id = :id', { id: box.id }).execute()
      return { job, runnerId: runner.id, boxState: box.state }
    })
  }

  private async awaitJob(runnerId: string, jobId: string, fallbackError: string): Promise<Job> {
    await this.jobService.notifyRunner(runnerId, jobId)
    let settled: Job | null
    try {
      settled = await this.jobService.waitJobCompletion(jobId, OPERATION_WAIT_TIMEOUT_MS)
    } catch {
      throw new GatewayTimeoutException({
        message: 'Operation timed out waiting for runner completion',
        code: 'timeout',
      })
    }
    if (!settled) throw new InternalServerErrorException({ message: fallbackError, code: 'internal' })
    if (settled.status === JobStatus.FAILED) throw mapRunnerError(settled.errorMessage, fallbackError)
    return settled
  }
}
