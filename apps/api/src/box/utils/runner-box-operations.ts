/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { JobType } from '../enums/job-type.enum'
import type { Runner } from '../entities/runner.entity'
import type { Box } from '../entities/box.entity'
import { memoryMibOf } from './memory-allocation'

export function resourceChanges(box: Box, { cpu, memoryMib, disk }: Partial<Pick<Box, 'cpu' | 'memoryMib' | 'disk'>>) {
  const changes: Partial<Box> = {}
  if (cpu !== undefined && Math.abs(cpu - box.cpu) >= 1e-6) changes.cpu = cpu
  if (memoryMib != null && memoryMib !== memoryMibOf(box)) {
    changes.memoryMib = memoryMib
    changes.mem = Math.max(1, Math.round(memoryMib / 1024))
  }
  if (disk !== undefined && disk !== box.disk) changes.disk = disk
  return changes
}

export function resizeResult(metadata: Record<string, unknown> | null) {
  if (typeof metadata?.disk_size_gb !== 'number') return null
  return {
    disk_size_gb: metadata.disk_size_gb,
    cpus: typeof metadata.cpus === 'number' ? metadata.cpus : undefined,
    memory_mib: typeof metadata.memory_mib === 'number' ? metadata.memory_mib : undefined,
  }
}

export const BOX_RESIZE_CAPABILITY = 'box-resize'
export const RUNTIME_MOUNTS_CAPABILITY = 'runtime-mounts'

export function runnerSupportsBoxResize(runner: Pick<Runner, 'capabilities'> | null | undefined): boolean {
  return runner?.capabilities?.includes(BOX_RESIZE_CAPABILITY) === true
}

export function requiredBoxOperationCapability(jobType: JobType): string | undefined {
  switch (jobType) {
    case JobType.RESIZE_BOX:
      return BOX_RESIZE_CAPABILITY
    case JobType.MOUNT_VOLUME:
    case JobType.UNMOUNT_VOLUME:
      return RUNTIME_MOUNTS_CAPABILITY
    default:
      return undefined
  }
}

export function isBoxOperationJobType(jobType: JobType): boolean {
  return requiredBoxOperationCapability(jobType) !== undefined
}
