/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Injectable, Logger } from '@nestjs/common'
import { Runner } from '../entities/runner.entity'
import { ModuleRef } from '@nestjs/core'
import { RunnerAdapterV0 } from './runnerAdapter.v0'
import { RunnerAdapterV2 } from './runnerAdapter.v2'
import { Box } from '../entities/box.entity'
import { BoxState } from '../enums/box-state.enum'
import { RunnerServiceInfo } from '../common/runner-service-info'

export type BootLimits = { cpus?: number; memoryMib?: number }

export interface RunnerCreateOptions {
  nestedVirtualization?: boolean
  nativeVmm?: boolean
  fenceCommittedSnapshot?: boolean
  bootLimits?: BootLimits
  runtimeLogsEnabled?: boolean
}

export interface RunnerBoxInfo {
  awaitingOutboundJob?: true
  state: BoxState
  daemonVersion?: string
  /** The latest job for this Box was a failed destroy and no incomplete job was observed. */
  failedDestroyJob?: true
}

export interface RunnerMetrics {
  currentAllocatedCpu?: number
  currentAllocatedDiskGiB?: number
  currentAllocatedMemoryGiB?: number
  currentCpuUsagePercentage?: number
  currentDiskUsagePercentage?: number
  currentMemoryUsagePercentage?: number
  currentStartedBoxes?: number
}

export interface RunnerInfo {
  nestedVirtualizationEnabled?: boolean
  serviceHealth?: RunnerServiceInfo[]
  metrics?: RunnerMetrics
  appVersion?: string
  supportsPrivileged?: boolean
  capabilities?: string[]
  /** False means the source report is stale/unknown; absence means an explicit list. */
  capabilitiesKnown?: boolean
}

export interface StartBoxResponse {
  daemonVersion: string
}

export interface RunnerAdapter {
  init(runner: Runner): Promise<void>

  healthCheck(signal?: AbortSignal): Promise<void>

  runnerInfo(signal?: AbortSignal, options?: { cache?: boolean }): Promise<RunnerInfo>

  boxInfo(boxId: string): Promise<RunnerBoxInfo>
  assertFilestoreVolumeSupport(box: Box): Promise<void>
  /** `image` is the ref the runner pulls, which may be pinned tighter than `box.image`. */
  createBox(
    box: Box,
    image: string,
    metadata?: { [key: string]: string },
    options?: RunnerCreateOptions,
  ): Promise<StartBoxResponse | undefined>
  startBox(
    boxId: string,
    authToken: string,
    metadata: Record<string, string>,
    boxSnapshot: Box,
    bootLimits?: BootLimits,
    runtimeLogsEnabled?: boolean,
  ): Promise<StartBoxResponse | undefined>
  stopBox(boxId: string, force?: boolean): Promise<void>
  destroyBox(boxId: string, boxSnapshot?: Box): Promise<void>

  updateNetworkSettings(
    boxId: string,
    outboundEnabled?: boolean,
    outboundAllowNet?: string[],
    networkLimitEgress?: boolean,
  ): Promise<void>

  recoverBox(box: Box): Promise<void>
}

@Injectable()
export class RunnerAdapterFactory {
  private readonly logger = new Logger(RunnerAdapterFactory.name)

  constructor(private moduleRef: ModuleRef) {}

  async create(runner: Runner): Promise<RunnerAdapter> {
    switch (runner.apiVersion) {
      case '0': {
        const adapter = await this.moduleRef.create(RunnerAdapterV0)
        await adapter.init(runner)
        return adapter
      }
      case '2': {
        const adapter = await this.moduleRef.create(RunnerAdapterV2)
        await adapter.init(runner)
        return adapter
      }
      default:
        throw new Error(`Unsupported runner version: ${runner.apiVersion}`)
    }
  }
}
