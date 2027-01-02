/*
 * Copyright 2025 Daytona Platforms Inc.
 * Modified by BoxLite AI, 2025-2026
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Inject, Injectable, Logger, ServiceUnavailableException } from '@nestjs/common'
import { OrganizationBoxLimitsService } from '../../../organization/services/organization-box-limits.service'
import { PerBoxLimits } from '../../services/per-box-limits'
import { runnerSupportsBoxResize } from '../../utils/runner-box-operations'
import type { EntityManager } from 'typeorm'
import { ProxyWorkStore } from '../../outbound-proxy/proxy-work.store'
import { RunnerAdapterV2 } from '../../runner-adapter/runnerAdapter.v2'
import { BoxRepository } from '../../repositories/box.repository'
import { Box } from '../../entities/box.entity'
import { requiresExtendedOutbound, supportsExtendedOutbound } from '../../utils/extended-outbound'
import type { BoxStateCause } from '../../events/box-state-updated.event'
import { BoxState } from '../../enums/box-state.enum'
import { BoxDesiredState } from '../../enums/box-desired-state.enum'
import { BoxCreationAdmission } from '../../enums/box-creation-admission.enum'
import { Runner } from '../../entities/runner.entity'
import { DONT_SYNC_AGAIN, BoxAction, BoxActionContext, SYNC_AGAIN, SyncState, ownsBoxLock } from './box.action'
import { RunnerState } from '../../enums/runner-state.enum'
import { RunnerService } from '../../services/runner.service'
import { RunnerAdapterFactory } from '../../runner-adapter/runnerAdapter'
import { OrganizationService } from '../../../organization/services/organization.service'
import { TypedConfigService } from '../../../config/typed-config.service'
import { RedisLockProvider } from '../../common/redis-lock.provider'
import { WithMetric, WithSpan } from '../../../common/decorators/otel.decorator'
import { BoxActivityService } from '../../services/box-activity.service'
import { CuratedImagePinService } from '../../../image/services/curated-image-pin.service'
import { boxImageIsOrgOwned } from '../../utils/image-ownership.util'
import { boxVolumeForDispatch } from '../../utils/box-volume.util'
import { FilestoreInstanceResolver } from '../../services/filestore-instance.resolver'
import {
  probeVolumeMountOptions,
  requiresVolumeMountOptions,
  VOLUME_MOUNT_OPTIONS_CAPABILITY,
  VOLUME_MOUNT_OPTIONS_UNSUPPORTED_MESSAGE,
} from '../../utils/runner-volume-mount-options'
import { BOX_CREATE_TIMEOUT_ERROR_REASON, BOX_WARM_POOL_UNASSIGNED_ORGANIZATION } from '../../constants/box.constants'

import { resolveNestedVirtualization } from '../../runner-adapter/nested-virtualization-policy'

@Injectable()
export class BoxStartAction extends BoxAction {
  protected readonly logger = new Logger(BoxStartAction.name)
  @Inject(OrganizationBoxLimitsService)
  private readonly organizationBoxLimits: OrganizationBoxLimitsService

  private async bootLimits(runner: Runner, organization: (PerBoxLimits & { id: string }) | null) {
    if (!organization || !runnerSupportsBoxResize(runner)) return undefined
    const { maxCpuPerBox, maxMemoryPerBox } = await this.organizationBoxLimits.resolve(organization)
    return {
      cpus: maxCpuPerBox > 0 ? maxCpuPerBox : undefined,
      memoryMib: maxMemoryPerBox > 0 ? maxMemoryPerBox * 1024 : undefined,
    }
  }

  constructor(
    protected runnerService: RunnerService,
    protected runnerAdapterFactory: RunnerAdapterFactory,
    protected boxRepository: BoxRepository,
    protected readonly organizationService: OrganizationService,
    protected readonly configService: TypedConfigService,
    protected readonly redisLockProvider: RedisLockProvider,
    private readonly boxActivityService: BoxActivityService,
    private readonly curatedImagePins: CuratedImagePinService,
    private readonly filestoreInstanceResolver: FilestoreInstanceResolver,
    private readonly proxyWork?: ProxyWorkStore,
  ) {
    super(runnerService, runnerAdapterFactory, boxRepository, redisLockProvider)
  }

  @WithMetric('box.start_action')
  @WithSpan()
  async run(box: Box, context: BoxActionContext, fenceCommittedSnapshot = false): Promise<SyncState> {
    // A commercially rejected Box is compensation's teardown target: whatever
    // its recorded desired state says, it must never be driven to STARTED.
    if (box.creationAdmission === BoxCreationAdmission.REJECTED) {
      this.logger.warn(`Refusing to start commercially rejected Box ${box.id}`)
      return DONT_SYNC_AGAIN
    }
    if (await this.proxyWork?.ownsLifecycle(box)) return DONT_SYNC_AGAIN
    switch (box.state) {
      case BoxState.UNKNOWN: {
        return this.handleRunnerBoxUnknownStateOnDesiredStateStart(box, context, fenceCommittedSnapshot)
      }
      case BoxState.STOPPED: {
        return this.handleRunnerBoxStoppedStateOnDesiredStateStart(box, context)
      }
      case BoxState.RESTORING:
      case BoxState.CREATING:
      case BoxState.STARTING: {
        return this.handleRunnerBoxStartedStateCheck(box, context)
      }
      case BoxState.ERROR: {
        this.logger.error(`Box ${box.id} is in error state on desired state start`)
        return DONT_SYNC_AGAIN
      }
    }

    return DONT_SYNC_AGAIN
  }

  private async handleRunnerBoxUnknownStateOnDesiredStateStart(
    box: Box,
    context: BoxActionContext,
    fenceCommittedSnapshot: boolean,
  ): Promise<SyncState> {
    const runner = await this.runnerService.findOneOrFail(box.runnerId)
    if (fenceCommittedSnapshot && runner.apiVersion !== '2') {
      const live = await this.boxRepository.findWithCheckpointState(box.id)
      Object.assign(box, live.box)
      if (
        live.checkpointState?.activeJobId ||
        // The sync loop dispatches on the live desired state; this fallback
        // re-enters the start path before it can, so a delayed BoxCreatedEvent
        // must not pull a Box whose desired state already moved away from
        // STARTED (say, to DESTROYED) back up.
        box.desiredState !== BoxDesiredState.STARTED ||
        String(box.state) === String(box.desiredState) ||
        [BoxState.DESTROYED, BoxState.RESIZING].includes(box.state) ||
        // With the STARTED guard above, the old desired-state exception is
        // unreachable: an ERROR row is condemned here as before.
        box.state === BoxState.ERROR
      ) {
        return DONT_SYNC_AGAIN
      }
      return this.run(box, context)
    }
    if (runner.state !== RunnerState.READY) {
      return DONT_SYNC_AGAIN
    }

    if (!box.image) {
      await this.updateBoxState(box, BoxState.ERROR, context, {
        errorReason: 'Box has no image to create from',
        failureCode: 'internal',
      })
      return DONT_SYNC_AGAIN
    }

    const volumes = await this.resolveBoxVolumes(box)

    // A tenant's image was pinned by the resolver when the box was created. A
    // curated one keeps its tag on the box — the warm pool matches on it — and
    // is pinned here instead, to the build this runner already booted.
    const image = boxImageIsOrgOwned(box) ? box.image : await this.curatedImagePins.refFor(runner.id, box.image)

    const runnerAdapter = await this.runnerAdapterFactory.create(runner)

    if ((await this.admitVolumeMountOptions(box, runner, runnerAdapter, context, false)) !== 'allowed') {
      return DONT_SYNC_AGAIN
    }

    const dispatchBox = this.withVolumes(box, volumes)
    const policy =
      box.organizationId === BOX_WARM_POOL_UNASSIGNED_ORGANIZATION
        ? null
        : await this.organizationService.readBoxCreationPolicy(box.organizationId, 'dispatch')
    const metadata = this.volumeMetadata({ ...policy?.boxMetadata }, volumes)
    const bootLimits = await this.bootLimits(runner, policy)
    const nestedVirtualization =
      policy?.nestedVirtualizationEnabled === true &&
      (await resolveNestedVirtualization(runnerAdapter, this.configService.getOrThrow('runnerHealthTimeout') * 1000))
    if (!(await ownsBoxLock(this.redisLockProvider, box.id, context))) return DONT_SYNC_AGAIN
    if (!this.outboundReady(runner, dispatchBox)) return DONT_SYNC_AGAIN
    const runtimeLogsEnabled =
      box.organizationId !== BOX_WARM_POOL_UNASSIGNED_ORGANIZATION && policy?.runtimeLogsEnabled === true
    await runnerAdapter.createBox(dispatchBox, image, metadata, {
      nestedVirtualization,
      nativeVmm: policy?.nativeVmmEnabled === true,
      bootLimits,
      fenceCommittedSnapshot,
      ...(runtimeLogsEnabled ? { runtimeLogsEnabled: true } : {}),
    })

    await this.updateBoxState(box, BoxState.CREATING, context)
    return SYNC_AGAIN
  }

  private outboundReady(runner: Runner, box: Box): boolean {
    if (!requiresExtendedOutbound(box)) return true
    if (!supportsExtendedOutbound(runner)) {
      throw new Error('Extended outbound policy requires a capable v2 runner')
    }
    // Route loss is transient. Leave the Box pending for the next sync.
    return supportsExtendedOutbound(runner, box)
  }

  private async handleRunnerBoxStoppedStateOnDesiredStateStart(
    box: Box,
    context: BoxActionContext,
  ): Promise<SyncState> {
    //  A stopped box restarts on its own runner. Cross-runner recovery is not supported.
    if (box.runnerId === null) {
      await this.updateBoxState(box, BoxState.ERROR, context, {
        errorReason: 'Box has no runner',
        failureCode: 'engine_unavailable',
      })
      return DONT_SYNC_AGAIN
    }

    const runner = await this.runnerService.findOneOrFail(box.runnerId)

    if (runner.state !== RunnerState.READY) {
      return DONT_SYNC_AGAIN
    }

    const runnerAdapter = await this.runnerAdapterFactory.create(runner)

    if ((await this.admitVolumeMountOptions(box, runner, runnerAdapter, context, true)) !== 'allowed') {
      return DONT_SYNC_AGAIN
    }

    let volumes: Box['volumes']
    try {
      volumes = await this.resolveBoxVolumes(box)
    } catch (error) {
      if (error instanceof ServiceUnavailableException) {
        this.logger.warn(`Filestore resolution for box ${box.id} is temporarily unavailable; restart will be retried`)
        return DONT_SYNC_AGAIN
      }
      throw error
    }
    const dispatchBox = this.withVolumes(box, volumes)
    const shared = box.organizationId === BOX_WARM_POOL_UNASSIGNED_ORGANIZATION
    const organization = shared ? null : await this.organizationService.findOne(box.organizationId)
    if (!shared && !organization) throw new Error(`Organization ${box.organizationId} not found`)
    const metadata = this.volumeMetadata({ ...organization?.boxMetadata }, volumes)
    const bootLimits = await this.bootLimits(runner, organization)

    try {
      await runnerAdapter.assertFilestoreVolumeSupport(dispatchBox)
    } catch (error) {
      if ((error as { code?: string })?.code === 'FILESTORE_CAPABILITY_MISSING') {
        this.logger.warn(`Filestore capability for box ${box.id} is not currently available; restart will be retried`)
        return DONT_SYNC_AGAIN
      }
      throw error
    }
    if (!(await ownsBoxLock(this.redisLockProvider, box.id, context))) return DONT_SYNC_AGAIN
    if (!this.outboundReady(runner, dispatchBox)) return DONT_SYNC_AGAIN
    const runtimeLogsEnabled = !shared && organization?.runtimeLogsEnabled === true
    if (runtimeLogsEnabled) {
      await runnerAdapter.startBox(dispatchBox.id, dispatchBox.authToken, metadata, box, bootLimits, true)
    } else {
      await runnerAdapter.startBox(dispatchBox.id, dispatchBox.authToken, metadata, box, bootLimits)
    }

    await this.updateBoxState(box, BoxState.STARTING, context)
    return SYNC_AGAIN
  }

  async proxyPayload(tx: EntityManager, box: Box, runner: Runner, restart: boolean) {
    const adapter = await this.runnerAdapterFactory.create(runner)
    if (!(adapter instanceof RunnerAdapterV2)) throw new ServiceUnavailableException()
    const organization = await this.organizationService.findOne(box.organizationId, true)
    const volumes = await this.resolveBoxVolumes(box)
    const metadata = this.volumeMetadata({ ...organization?.boxMetadata }, volumes)
    const dispatch = this.withVolumes(box, volumes)
    const timeout = this.configService.getOrThrow('runnerHealthTimeout') * 1000
    if (
      requiresVolumeMountOptions(volumes) &&
      (await this.mountOptionsAdmission(runner, adapter, timeout)) !== 'allowed'
    )
      throw new ServiceUnavailableException('Cannot verify volume mount support')
    if (restart) {
      await adapter.assertFilestoreVolumeSupport(dispatch)
      return { metadata, bootLimits: await this.bootLimits(runner, organization) }
    }
    const image = boxImageIsOrgOwned(box) ? box.image : await this.curatedImagePins.refFor(runner.id, box.image)
    const policy = await this.organizationService.readBoxCreationPolicy(box.organizationId, 'dispatch')
    return {
      create: await adapter.proxyCreatePayload(tx, dispatch, image, metadata, {
        bootLimits: await this.bootLimits(runner, policy),
        nestedVirtualization:
          policy.nestedVirtualizationEnabled && (await resolveNestedVirtualization(adapter, timeout)),
        nativeVmm: policy.nativeVmmEnabled,
        ...(policy.runtimeLogsEnabled ? { runtimeLogsEnabled: true } : {}),
      }),
    }
  }

  private async resolveBoxVolumes(box: Box): Promise<Box['volumes']> {
    if (!box.volumes?.length) return box.volumes

    return Promise.all(
      box.volumes.map(async (volume) => {
        const dispatch = boxVolumeForDispatch(volume)
        if (!volume.filestore) return dispatch

        const target = await this.filestoreInstanceResolver.resolve(volume.filestore.instance, 'configured')
        return {
          ...dispatch,
          filestore: { instance: volume.filestore.instance, ...target },
        }
      }),
    )
  }

  /**
   * One owner for the repeated start admission sequence. `warnBlocked` keeps
   * the stopped-restart signal without letting the two start paths drift.
   */
  private async admitVolumeMountOptions(
    box: Box,
    runner: Runner,
    runnerAdapter: {
      runnerInfo(signal?: AbortSignal): Promise<{ capabilities?: string[]; capabilitiesKnown?: boolean }>
    },
    context: BoxActionContext,
    warnBlocked: boolean,
  ): Promise<'allowed' | 'retry' | 'blocked'> {
    if (!requiresVolumeMountOptions(box.volumes)) return 'allowed'

    const admission = await this.mountOptionsAdmission(
      runner,
      runnerAdapter,
      this.configService.getOrThrow('runnerHealthTimeout') * 1000,
    )
    if (admission === 'blocked') {
      if (warnBlocked) {
        this.logger.warn(`Runner ${runner.id} cannot start box ${box.id}: missing ${VOLUME_MOUNT_OPTIONS_CAPABILITY}`)
      }
      await this.updateBoxState(box, BoxState.ERROR, context, {
        errorReason: VOLUME_MOUNT_OPTIONS_UNSUPPORTED_MESSAGE,
        failureCode: 'engine_unavailable',
      })
    }
    return admission
  }

  /**
   * The live probe is the decision, for both directions of staleness: a
   * stored row can lag a runner upgrade (stale-lacking — the box must not
   * be condemned to ERROR while the runner now supports the mounts), and it
   * can outlive a downgrade (stale-supporting — the probe must not trust
   * it). A supported probe allows the start; an unsupported probe keeps the
   * ERROR transition; a failed or timed-out probe stays retryable.
   */
  private async mountOptionsAdmission(
    runner: Runner,
    runnerAdapter: {
      runnerInfo(signal?: AbortSignal): Promise<{ capabilities?: string[]; capabilitiesKnown?: boolean }>
    },
    timeoutMs: number,
  ): Promise<'allowed' | 'blocked' | 'retry'> {
    const probe = await probeVolumeMountOptions(runnerAdapter, timeoutMs)
    if (probe.status === 'supported') return 'allowed'
    if (probe.status === 'unsupported') return 'blocked'
    this.logger.warn(`Runner ${runner.id} mount-options probe failed; start will be retried: ${probe.error.message}`)
    return 'retry'
  }

  private withVolumes(box: Box, volumes: Box['volumes']): Box {
    if (!box.volumes?.length) return box
    return Object.assign(Object.create(Object.getPrototypeOf(box)) as Box, box, { volumes })
  }

  private volumeMetadata(metadata: Record<string, string>, volumes: Box['volumes']): Record<string, string> {
    if (!volumes?.length) return metadata
    return { ...metadata, volumes: JSON.stringify(volumes) }
  }

  //  used to check if box is started on runner and update box state accordingly
  //  also used to handle the case where a box is started on a runner and then transferred to a new runner
  private async handleRunnerBoxStartedStateCheck(box: Box, context: BoxActionContext): Promise<SyncState> {
    //  edge case when box is being transferred to a new runner
    if (!box.runnerId) {
      return SYNC_AGAIN
    }

    const runner = await this.runnerService.findOneOrFail(box.runnerId)

    const runnerAdapter = await this.runnerAdapterFactory.create(runner)
    const boxInfo = await runnerAdapter.boxInfo(box.id)
    // Pending expiry and a terminal callback race at the job row. The
    // activity timer cannot settle a Box whose job could still be claimed.
    if (boxInfo.awaitingOutboundJob) return SYNC_AGAIN

    switch (boxInfo.state) {
      case BoxState.STARTED: {
        await this.updateBoxState(box, BoxState.STARTED, context, { daemonVersion: boxInfo.daemonVersion })

        //  if box was transferred to a new runner, remove it from the old runner
        if (box.prevRunnerId) {
          await this.removeBoxFromPreviousRunner(box)
        }

        return DONT_SYNC_AGAIN
      }
      case BoxState.STARTING:
        if (await this.checkTimeoutError(box, context, 5, 'Timeout while starting box')) {
          return DONT_SYNC_AGAIN
        }
        break
      case BoxState.RESTORING:
        if (await this.checkTimeoutError(box, context, 30, 'Timeout while starting box')) {
          return DONT_SYNC_AGAIN
        }
        break
      case BoxState.CREATING: {
        if (
          await this.checkTimeoutError(box, context, 15, BOX_CREATE_TIMEOUT_ERROR_REASON, {
            ...context.request?.causeFor(box),
            reason: 'create_timeout',
          })
        ) {
          return DONT_SYNC_AGAIN
        }
        break
      }
      case BoxState.UNKNOWN: {
        await this.updateBoxState(box, BoxState.UNKNOWN, context)
        break
      }
      case BoxState.ERROR: {
        await this.updateBoxState(box, BoxState.ERROR, context, {
          errorReason: 'Box entered error state on runner during startup wait loop',
        })
        break
      }
      case BoxState.DESTROYED: {
        this.logger.warn(
          `Box ${box.id} is in destroyed state while starting on runner ${box.runnerId}, prev runner ${box.prevRunnerId}`,
        )
        await this.checkTimeoutError(box, context, 15, 'Timeout while starting box: Box is in unknown state on runner')
        return DONT_SYNC_AGAIN
      }
      // also any other state that is not STARTED
      default: {
        this.logger.error(`Box ${box.id} is in unexpected state ${boxInfo.state}`)
        await this.updateBoxState(box, BoxState.ERROR, context, {
          errorReason: `Box is in unexpected state: ${boxInfo.state}`,
          failureCode: 'internal',
        })
        break
      }
    }

    return SYNC_AGAIN
  }

  private async checkTimeoutError(
    box: Box,
    context: BoxActionContext,
    timeoutMinutes: number,
    errorReason: string,
    cause?: BoxStateCause,
  ): Promise<boolean> {
    const lastActivityAt = await this.boxActivityService.getLastActivityAt(box.id)
    if (lastActivityAt && lastActivityAt.getTime() < Date.now() - 1000 * 60 * timeoutMinutes) {
      await this.updateBoxState(box, BoxState.ERROR, context, {
        errorReason,
        failureCode: 'engine_unavailable',
        cause,
      })
      return true
    }
    return false
  }

  private async removeBoxFromPreviousRunner(box: Box): Promise<void> {
    const runner = await this.runnerService.findOne(box.prevRunnerId)
    if (!runner) {
      this.logger.warn(`Previously assigned runner ${box.prevRunnerId} for box ${box.id} not found`)

      await this.boxRepository.update(box.id, { updateData: { prevRunnerId: null } }, true)
      return
    }

    const runnerAdapter = await this.runnerAdapterFactory.create(runner)

    try {
      // First try to destroy the box
      await runnerAdapter.destroyBox(box.id)
    } catch (error) {
      if (error.response?.status !== 404 && error.statusCode !== 404) {
        this.logger.error(`Failed to cleanup box ${box.id} on previous runner ${runner.id}:`, error)
        throw error
      }
    }

    await this.boxRepository.update(box.id, { updateData: { prevRunnerId: null } }, true)
  }
}
