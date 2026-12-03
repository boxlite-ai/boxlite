/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { randomUUID } from 'node:crypto'
import type { BoxVolume } from '../dto/box.dto'
import type { Job } from '../entities/job.entity'
import { JobStatus } from '../enums/job-status.enum'
import type { ProtectedJobCommand } from '../constants/protected-job'
import type { ProtectedBootstrapService } from '../services/protected-bootstrap.service'
import type { ProtectedJobQueue } from '../services/protected-job-queue.service'
import { checkedManagedReceipt, checkedSealedEvidence, ManagedCommand, ManagedSnapshot } from './protected-outbound'
import {
  checkedBootReceipt,
  checkedGateChange,
  protectedCommand,
  ProtectedBootControl,
  ProtectedBootKey,
  ProtectedBootPlacement,
} from './protected-runner'

const commandTimeoutMs = 10_000

export class QueuedProtectedRunner implements ProtectedBootControl {
  readonly queued = true as const

  constructor(
    private readonly runnerId: string,
    private readonly queue: ProtectedJobQueue,
    private readonly authority: ProtectedBootstrapService,
    private readonly configuration: (placement: ProtectedBootPlacement) => Record<string, unknown>,
  ) {}

  supportsProtectedBootstrap(_recovery = false, _volumeRestart = false, udp = false): Promise<boolean> {
    return this.queue.ready(this.runnerId, udp)
  }

  async startProtectedBox(
    boxId: string,
    key: ProtectedBootKey,
    generation: string,
    restart?: boolean,
    volumes?: BoxVolume[],
    placement?: ProtectedBootPlacement,
    claim?: string,
  ) {
    if (key.runner_id !== this.runnerId || !claim || (!restart && !placement))
      throw new Error('Protected Runner launch is unavailable')
    const start = protectedCommand({ key, recovery_generation: generation, restart, restart_volumes: volumes })
    const first = placement ? protectedCommand({ key, configuration: this.configuration(placement) }) : start
    const continuation = placement ? { id: randomUUID(), body: start.body, nonce: start.nonce } : undefined
    let job: Job
    const deadline = await this.authority.armManagedAttempt(
      boxId,
      key,
      start.fingerprint,
      placement ? first.fingerprint : undefined,
      async (locked) => {
        job = await this.queue.enqueue(locked, this.runnerId, {
          operation: placement ? 'prepare' : 'start',
          key,
          body: first.body,
          nonce: first.nonce,
          ...(continuation && { continuation }),
        })
        return job
      },
      claim,
    )
    const expires = deadline ?? Date.now() + commandTimeoutMs
    if (continuation) {
      await this.queue.wait(job, expires)
      job = await this.queue.launchJob(boxId, this.runnerId, key, continuation.id)
      if (!job) throw new Error('Protected Runner preparation is unconfirmed')
    }
    const receipt = checkedBootReceipt(await this.queue.wait(job, expires), boxId, key)
    if (receipt.outcome !== 'confirmed' || receipt.generation !== generation || !receipt.nativeId) {
      throw new Error('Protected Runner launch is unconfirmed')
    }
    return receipt
  }

  async recoverProtectedStart(boxId: string, key: ProtectedBootKey, jobId: string, deadline?: number) {
    const job = await this.queue.launchJob(boxId, this.runnerId, key, jobId)
    if (!job || job.status === JobStatus.FAILED) return undefined
    if (job.status === JobStatus.COMPLETED && job.getPayload<ProtectedJobCommand>()?.operation === 'start') {
      return checkedBootReceipt(job.getResultMetadata(), boxId, key)
    }
    if (Date.now() >= (deadline ?? job.createdAt.getTime() + commandTimeoutMs)) return undefined
    this.queue.notify(job)
    return 'pending' as const
  }

  async readProtectedBoot(boxId: string, key: ProtectedBootKey, expectedEpoch?: string) {
    return checkedBootReceipt(await this.dispatch(boxId, { operation: 'receipt', key }), boxId, key, expectedEpoch)
  }

  async retireProtectedBoot(boxId: string, key: ProtectedBootKey, expectedEpoch?: string, onlyUnsettled = false) {
    const epoch = await this.authority.beginRetirement(boxId, key, expectedEpoch, onlyUnsettled)
    const evidence = await this.dispatch(boxId, { operation: 'retire', key })
    const receipt = checkedBootReceipt(evidence, boxId, key, epoch)
    if (receipt.outcome !== 'retired') throw new Error('Protected Runner retirement is unconfirmed')
    await this.authority.settle(boxId, key, evidence)
    return receipt
  }

  async removeRetiredEpoch(boxId: string, key: ProtectedBootKey, epoch: string | null) {
    const receipt = await this.retireProtectedBoot(boxId, key, epoch ?? undefined)
    if (!receipt.allocationClosed) throw new Error('Protected Runner removal is unconfirmed')
    return receipt
  }

  async sealProtectedEpoch(boxId: string, key: ProtectedBootKey, epoch: string, generation: string) {
    const evidence = await this.dispatch(boxId, { operation: 'seal-gate', key, epoch, generation })
    const { receipt } = checkedGateChange(evidence, boxId, key, epoch, generation, 'seal')
    return checkedSealedEvidence(receipt.evidence, epoch)
  }

  async changeProtectedBootGate(
    boxId: string,
    key: ProtectedBootKey,
    epoch: string,
    generation: string,
    action: 'release' | 'seal',
    outbound?: ManagedSnapshot,
  ) {
    const operation = action === 'release' ? 'release-gate' : 'seal-gate'
    const evidence = await this.dispatch(boxId, { operation, key, epoch, generation, ...(outbound && { outbound }) })
    return checkedGateChange(evidence, boxId, key, epoch, generation, action, outbound).nativeId
  }

  async managedOutbound(boxId: string, epoch: string, command: ManagedCommand, claim?: string) {
    const queued =
      command.operation === 'apply' ? { operation: command.operation, attempt_id: command.attempt_id } : command
    const evidence = await this.dispatch(boxId, {
      operation: 'managed-route',
      epoch,
      command: queued,
      ...(claim && { claim }),
    })
    return checkedManagedReceipt(evidence, boxId, this.runnerId, epoch)
  }

  private dispatch(boxId: string, command: ProtectedJobCommand) {
    return this.queue.dispatch(boxId, this.runnerId, command, Date.now() + commandTimeoutMs)
  }
}
