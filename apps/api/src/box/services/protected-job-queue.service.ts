/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { ConflictException, ForbiddenException, Injectable, Optional } from '@nestjs/common'
import { InjectRedis } from '@nestjs-modules/ioredis'
import { Redis } from 'ioredis'
import { isDeepStrictEqual } from 'node:util'
import { DataSource, EntityManager, In, IsNull, LessThanOrEqual, MoreThan, Not } from 'typeorm'
import { PROTECTED_JOB_LIMIT, PROTECTED_JOB_TYPE, ProtectedJobCommand } from '../constants/protected-job'
import { Job } from '../entities/job.entity'
import { Runner } from '../entities/runner.entity'
import { JobStatus } from '../enums/job-status.enum'
import { RunnerState } from '../enums/runner-state.enum'
import { ResourceType } from '../enums/resource-type.enum'
import { ProxyRegistryStore } from '../outbound-proxy/proxy-registry.store'
import {
  checkedManagedReceipt,
  checkedSealedEvidence,
  checkedManagedSnapshot,
  sameManagedSnapshot,
} from '../runner-adapter/protected-outbound'
import { proxiesUdp } from '../runner-adapter/network-policy'
import { checkedBootReceipt, ProtectedBootKey } from '../runner-adapter/protected-runner'
import { validOutboundRevision } from '../runner-adapter/outbound-control'
import {
  LockedOutboundBox,
  OutboundPolicyStore,
  outboundRecord,
  persistedOutbound,
  primaryClockMs,
} from '../stores/outbound-policy.store'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { setTimeout } from 'node:timers/promises'
import { randomUUID } from 'node:crypto'
import { validate as isUuid } from 'uuid'
import {
  ConfirmedManagedUpdate,
  reconcileManagedOutbound,
  recoverManagedPublication,
} from './managed-outbound-reconciliation'
import { runnerJobQueueKey } from '../constants/runner-job-queue'

const readinessTimeoutMs = 25_000
type AppliedPublication = { confirmed: ConfirmedManagedUpdate; evidence: unknown }

export async function requireProtectedRunner(
  manager: EntityManager,
  runnerId: string,
  authorization: string | undefined,
  version: '0' | '2',
): Promise<string> {
  const token = authorization?.match(/^Bearer (\S+)$/i)?.[1]
  if (!token) throw new ForbiddenException('Runner identity is unavailable')
  const candidates = await manager.find(Runner, {
    where: { apiKey: token },
    select: ['id', 'apiVersion'],
    take: 2,
  })
  if (candidates.length !== 1 || candidates[0].id !== runnerId || candidates[0].apiVersion !== version) {
    throw new ForbiddenException('Runner identity is unavailable or ambiguous')
  }
  return token
}

export async function requireProtectedJob(manager: EntityManager, id: string, runnerId: string, boxId: string) {
  const job = await manager.findOne(Job, {
    where: { id, runnerId, resourceId: boxId, type: PROTECTED_JOB_TYPE, status: JobStatus.IN_PROGRESS },
    lock: { mode: 'pessimistic_write' },
  })
  const command = job?.getPayload<ProtectedJobCommand>()
  if (!command) throw new ForbiddenException('Protected command is no longer assigned')
  return command
}

@Injectable()
export class ProtectedJobQueue {
  private readonly boxes: OutboundPolicyStore

  constructor(
    private readonly source: DataSource,
    @Optional() @InjectRedis() private readonly redis?: Redis,
    @Optional() private readonly registry?: ProxyRegistryStore,
  ) {
    this.boxes = new OutboundPolicyStore(source)
  }

  // Serialize only protected claims. Poll replies can be lost, so always return
  // the full bounded set, including claims made by a previous poll.
  async poll(runnerId: string, token: string | undefined, ready = false, claimNew = true, udp = false) {
    const connection = this.source.createQueryRunner('master')
    try {
      const repository = connection.manager.getRepository(Job)
      const identity = await requireProtectedRunner(connection.manager, runnerId, token, '2')
      const scope = { runnerId, type: PROTECTED_JOB_TYPE }
      const order = { createdAt: 'ASC', id: 'ASC' } as const
      const probeCutoff = new Date(Date.now() - readinessTimeoutMs)
      const visible = (status: JobStatus) => [
        { ...scope, status, resourceType: ResourceType.BOX },
        { ...scope, status, resourceType: ResourceType.ARTIFACT, createdAt: MoreThan(probeCutoff) },
      ]
      const pendingScope = visible(JobStatus.PENDING)
      const hasPending = claimNew && (await repository.existsBy(pendingScope))
      if (hasPending) {
        await connection.startTransaction()
        const runner = await connection.manager.findOne(Runner, {
          where: { id: runnerId, apiKey: identity, apiVersion: '2' },
          select: ['id'],
          lock: { mode: 'pessimistic_write' },
        })
        if (!runner) throw new ForbiddenException('Runner identity is unavailable')
      }
      const active = await repository.find({ where: visible(JobStatus.IN_PROGRESS), order })
      const free = PROTECTED_JOB_LIMIT - active.length
      const pending = hasPending && free > 0 ? await repository.find({ where: pendingScope, order, take: free }) : []
      const now = new Date()
      if (pending.length) {
        // The conditional update excludes commands superseded after selection.
        const claim = await repository.update(
          { id: In(pending.map(({ id }) => id)), ...scope, status: JobStatus.PENDING },
          { status: JobStatus.IN_PROGRESS, startedAt: now },
          { returning: ['id'] },
        )
        const claimed = new Set((claim.raw as Pick<Job, 'id'>[]).map(({ id }) => id))
        active.push(...pending.filter(({ id }) => claimed.has(id)))
      }
      if (connection.isTransactionActive) await connection.commitTransaction()
      if (ready) {
        await Promise.all([
          this.redis?.set(`runner:protected-outbound:v1:${runnerId}`, 'ready', 'EX', 15),
          this.redis?.set(`runner:protected-outbound:udp:v1:${runnerId}`, udp ? 'ready' : 'unsupported', 'EX', 15),
        ])
      }
      return active.map((job) => ({
        id: job.id,
        box_id: job.resourceId,
        command: runnerCommand(job.getPayload<ProtectedJobCommand>()),
      }))
    } finally {
      if (connection.isTransactionActive) await connection.rollbackTransaction()
      await connection.release()
    }
  }

  async ready(runnerId: string, udp = false): Promise<boolean> {
    const capability = udp ? 'udp:v1' : 'v1'
    return (await this.redis?.get(`runner:protected-outbound:${capability}:${runnerId}`)) === 'ready'
  }

  async ensureDowngradeReady(): Promise<void> {
    if (process.env.OUTBOUND_PROXY_REGISTRY_ENABLED === 'true') {
      throw new ConflictException('Close proxy admission before checking for a downgrade')
    }
    const connection = this.source.createQueryRunner('master')
    try {
      const [row] = await connection.query(
        `
        SELECT EXISTS (
          SELECT 1 FROM job WHERE type = $1 AND "resourceType" = $2 AND "completedAt" IS NULL
          UNION ALL
          SELECT 1 FROM box b
          CROSS JOIN LATERAL (VALUES
            (b."outboundControl" #>> '{bootstrap,key,runner_id}'),
            (b."outboundControl" #>> '{managed,runnerId}')
          ) AS owner(id)
          LEFT JOIN runner r ON r.id::text = owner.id
          WHERE owner.id IS NOT NULL AND (r.id IS NULL OR r."apiVersion" = '2')
          UNION ALL
          SELECT 1 FROM outbound_proxy_reference p LEFT JOIN runner r ON r.id::text = p.runner_id
          WHERE r.id IS NULL OR r."apiVersion" = '2'
        ) AS retained
      `,
        [PROTECTED_JOB_TYPE, ResourceType.BOX],
      )
      if (row.retained)
        throw new ConflictException('Protected V2 jobs or Box ownership still require compatible artifacts')
    } finally {
      await connection.release()
    }
  }

  async probeFleet(names: readonly string[], region?: string) {
    const probes = await this.source.transaction(async (manager) => {
      const now = new Date()
      await manager.update(
        Job,
        {
          type: PROTECTED_JOB_TYPE,
          resourceType: ResourceType.ARTIFACT,
          completedAt: IsNull(),
          createdAt: LessThanOrEqual(new Date(now.getTime() - readinessTimeoutMs)),
        },
        { status: JobStatus.FAILED, completedAt: now },
      )
      const runners = await manager.find(Runner, {
        where: {
          ...(region === undefined ? {} : { region }),
          name: In(names),
          apiVersion: '2',
          draining: false,
          state: Not(In([RunnerState.DISABLED, RunnerState.DECOMMISSIONED])),
        },
        select: ['id', 'name'],
      })
      if (runners.length !== names.length || new Set(runners.map(({ name }) => name)).size !== names.length) {
        throw new ConflictException('The expected V2 fleet does not match registered Runners')
      }
      const probes = runners.map((runner) => {
        const challenge = randomUUID()
        return {
          runner,
          challenge,
          job: new Job({
            runnerId: runner.id,
            resourceType: ResourceType.ARTIFACT,
            resourceId: challenge,
            type: PROTECTED_JOB_TYPE,
            payload: JSON.stringify({ operation: 'readiness', challenge } satisfies ProtectedJobCommand),
          }),
        }
      })
      await manager.insert(
        Job,
        probes.map(({ job }) => job),
      )
      return probes
    })
    const results = await Promise.allSettled(
      probes.map(async ({ runner, challenge, job }) => {
        const evidence = (await this.wait(job, job.createdAt.getTime() + readinessTimeoutMs)) as {
          challenge: string
          process: string
          ready: boolean
        }
        if (!evidence.ready || evidence.challenge !== challenge || !isUuid(evidence.process)) {
          throw new ConflictException(`Runner ${runner.name} did not prove V2 proxy readiness`)
        }
        return { runner_id: runner.id, name: runner.name, process: evidence.process, challenge }
      }),
    )
    await this.source.transaction((manager) =>
      manager.update(
        Job,
        { id: In(probes.map(({ job }) => job.id)), completedAt: IsNull() },
        { status: JobStatus.FAILED, completedAt: new Date() },
      ),
    )
    return results.map((result) => {
      if (result.status === 'rejected') throw result.reason
      return result.value
    })
  }

  async enqueue(locked: LockedOutboundBox, runnerId: string, command: ProtectedJobCommand, id?: string): Promise<Job> {
    requireCommandAuthority(locked, runnerId, command)
    const { manager, box } = locked
    const scope = { resourceType: ResourceType.BOX, resourceId: box.id, runnerId }
    const active = await manager.findOne(Job, {
      where: { ...scope, completedAt: IsNull() },
      lock: { mode: 'pessimistic_write' },
    })
    if (active) {
      if (active.type !== PROTECTED_JOB_TYPE) throw new ConflictException('An ordinary Box operation is still active')
      const current = active.getPayload<ProtectedJobCommand>()
      if (isDeepStrictEqual(current, command)) return active
      if (current && command.operation !== 'retire') {
        // A new lifecycle authority may supersede a command that can no
        // longer be authorized. It must still reconcile any native effect.
        try {
          requireCommandAuthority(locked, runnerId, current)
          throw new ConflictException('A protected Box operation is still active')
        } catch (error) {
          if (!(error instanceof ForbiddenException)) throw error
        }
      }
      await manager.update(Job, active.id, { status: JobStatus.FAILED, completedAt: new Date() })
    }
    const job = new Job({ id, ...scope, type: PROTECTED_JOB_TYPE, payload: JSON.stringify(command) })
    await manager.insert(Job, job)
    return job
  }

  async dispatch(boxId: string, runnerId: string, command: ProtectedJobCommand, deadlineMs: number): Promise<unknown> {
    const job = await this.boxes.locked(boxId, undefined, (locked) => this.enqueue(locked, runnerId, command))
    return this.wait(job, deadlineMs)
  }

  notify(job: Job): void {
    // A normal V2 poll wakes its protected dispatch after this post-commit hint.
    void this.redis?.lpush(runnerJobQueueKey(job.runnerId), job.id).catch(() => undefined)
  }

  async launchJob(boxId: string, runnerId: string, key: ProtectedBootKey, id: string): Promise<Job | undefined> {
    const connection = this.source.createQueryRunner('master')
    try {
      const job = await connection.manager.findOneBy(Job, {
        id,
        runnerId,
        resourceType: ResourceType.BOX,
        resourceId: boxId,
        type: PROTECTED_JOB_TYPE,
      })
      const command = job?.getPayload<ProtectedJobCommand>()
      if ((command?.operation === 'prepare' || command?.operation === 'start') && isDeepStrictEqual(command.key, key)) {
        return job
      }
    } finally {
      await connection.release()
    }
  }

  async wait(job: Job, deadlineMs: number): Promise<unknown> {
    this.notify(job)
    while (Date.now() < deadlineMs) {
      const connection = this.source.createQueryRunner('master')
      try {
        const current = await connection.manager.findOneBy(Job, { id: job.id, type: PROTECTED_JOB_TYPE })
        if (current?.status === JobStatus.COMPLETED) return current.getResultMetadata()
        if (!current || current.status === JobStatus.FAILED) break
      } finally {
        await connection.release()
      }
      await setTimeout(125)
    }
    throw new ConflictException('Protected Runner outcome is unconfirmed')
  }

  async finish(
    runnerId: string,
    authorization: string | undefined,
    boxId: string,
    jobId: string,
    result: unknown,
  ): Promise<void> {
    if (result && typeof result === 'object' && 'challenge' in result) {
      return this.finishProbe(runnerId, authorization, boxId, jobId, result)
    }
    let publication: AppliedPublication | undefined
    const next = await this.boxes
      .locked(boxId, undefined, async (locked) => {
        const { manager } = locked
        await requireProtectedRunner(manager, runnerId, authorization, '2')
        const job = await manager.findOne(Job, {
          where: { id: jobId, runnerId, resourceId: boxId, type: PROTECTED_JOB_TYPE },
          lock: { mode: 'pessimistic_write' },
        })
        const command = job?.getPayload<ProtectedJobCommand>()
        if (!job || !command || ![JobStatus.IN_PROGRESS, JobStatus.COMPLETED].includes(job.status)) {
          throw new ForbiddenException('Protected command is no longer assigned')
        }
        const evidence = checkedResult(boxId, runnerId, command, result)
        if (job.status === JobStatus.COMPLETED) {
          if (!isDeepStrictEqual(job.getResultMetadata(), evidence)) {
            throw new ConflictException('Protected command already has different evidence')
          }
          return
        }
        requireCommandAuthority(locked, runnerId, command)
        if (command.operation === 'prepare' || command.operation === 'start') {
          const { bootstrap } = outboundRecord(locked.box)
          if (bootstrap.launchJobId !== job.id) {
            throw new ConflictException('Protected launch Job does not own the current attempt')
          }
        }
        if (command.operation === 'start') {
          const receipt = checkedBootReceipt(evidence, boxId, command.key)
          const intent = outboundRecord(locked.box).bootstrap
          if (
            intent.phase !== 'claimed' ||
            receipt.nativeId !== intent.nativeId ||
            receipt.generation !== intent.generation
          ) {
            throw new ConflictException('Protected launch evidence does not match the claimed allocation')
          }
          await locked.write(outboundRecord(locked.box), undefined, new Date())
        }
        if (command.operation === 'managed-route' && command.command.operation === 'apply') {
          const receipt = checkedManagedReceipt(evidence, boxId, runnerId, command.epoch)
          await reconcileManagedOutbound(
            locked,
            async () => {
              throw new ConflictException('Managed settlement requires a separate Runner command')
            },
            receipt,
            (confirmed) => {
              publication = { confirmed, evidence }
            },
          )
        }
        await this.completeJob(manager, job.id, evidence)
        if (command.operation === 'prepare') {
          const intent = outboundRecord(locked.box).bootstrap
          const nativeId = evidence.native_id
          if (
            !command.continuation ||
            typeof nativeId !== 'string' ||
            (intent.nativeId && nativeId !== intent.nativeId) ||
            (intent.launchDeadlineMs !== undefined && (await primaryClockMs(manager)) >= intent.launchDeadlineMs)
          ) {
            throw new ConflictException('Preparation evidence cannot advance this protected launch')
          }
          const { id, body, nonce } = command.continuation
          const launch = await this.enqueue(locked, runnerId, { operation: 'start', key: command.key, body, nonce }, id)
          await locked.writeBootstrap({ ...intent, nativeId, launchJobId: launch.id })
          return launch
        }
      })
      .catch(async (error: unknown) => {
        if (
          !publication ||
          !this.registry ||
          !(await this.recoverPublication(boxId, jobId, authorization, publication).catch(() => false))
        )
          throw error
        return undefined
      })
    if (next) this.notify(next)
  }

  private async recoverPublication(
    boxId: string,
    jobId: string,
    authorization: string | undefined,
    { confirmed, evidence }: AppliedPublication,
  ) {
    const { runnerId } = confirmed
    return this.boxes.locked(boxId, undefined, async (locked) => {
      const { manager } = locked
      await requireProtectedRunner(manager, runnerId, authorization, '2')
      const job = await manager.findOne(Job, {
        where: { id: jobId, runnerId, resourceId: boxId, type: PROTECTED_JOB_TYPE },
        lock: { mode: 'pessimistic_write' },
      })
      if (job?.status === JobStatus.COMPLETED) return isDeepStrictEqual(job.getResultMetadata(), evidence)
      if (job?.status !== JobStatus.IN_PROGRESS) return false
      if (!(await recoverManagedPublication(locked, this.registry, confirmed))) return false
      // Close the original Job along with the restoration so it cannot claim
      // the next step or report the rejected publication as settled.
      await this.completeJob(manager, job.id, evidence)
      return true
    })
  }

  private completeJob(manager: EntityManager, jobId: string, evidence: unknown) {
    return manager.update(Job, jobId, {
      status: JobStatus.COMPLETED,
      resultMetadata: JSON.stringify(evidence),
      completedAt: new Date(),
    })
  }

  private async finishProbe(
    runnerId: string,
    authorization: string | undefined,
    challenge: string,
    jobId: string,
    result: object,
  ) {
    await this.source.transaction(async (manager) => {
      await requireProtectedRunner(manager, runnerId, authorization, '2')
      const job = await manager.findOne(Job, {
        where: {
          id: jobId,
          runnerId,
          resourceId: challenge,
          resourceType: ResourceType.ARTIFACT,
          type: PROTECTED_JOB_TYPE,
        },
        lock: { mode: 'pessimistic_write' },
      })
      const expected = job?.getPayload<ProtectedJobCommand>()
      const {
        ready,
        process,
        challenge: received,
      } = result as { ready?: unknown; process?: unknown; challenge?: unknown }
      if (
        !job ||
        expected?.operation !== 'readiness' ||
        expected.challenge !== challenge ||
        received !== challenge ||
        typeof process !== 'string' ||
        !isUuid(process) ||
        typeof ready !== 'boolean'
      ) {
        throw new ForbiddenException('Readiness evidence does not match the assigned Runner and challenge')
      }
      const evidence = { challenge, process, ready }
      if (job.status === JobStatus.COMPLETED && isDeepStrictEqual(job.getResultMetadata(), evidence)) return
      if (job.status !== JobStatus.IN_PROGRESS || Date.now() >= job.createdAt.getTime() + readinessTimeoutMs) {
        throw new ConflictException('Readiness challenge is no longer active')
      }
      await manager.update(Job, job.id, {
        status: JobStatus.COMPLETED,
        resultMetadata: JSON.stringify(evidence),
        completedAt: new Date(),
      })
    })
  }
}

function runnerCommand(command: ProtectedJobCommand | null) {
  if (command?.operation !== 'prepare') return command
  return { operation: command.operation, key: command.key, body: command.body, nonce: command.nonce }
}

export function requireCommandAuthority(
  { box }: LockedOutboundBox,
  runnerId: string,
  command: ProtectedJobCommand,
): void {
  const { bootstrap, managed, pending } = outboundRecord(box)
  const launch = managed?.launch
  const deny = () => {
    throw new ForbiddenException('Protected command differs from current Box authority')
  }
  if (command.operation === 'readiness') return deny()
  if (command.operation === 'managed-route') {
    if (
      !managed ||
      managed.runnerId !== runnerId ||
      box.runnerId !== runnerId ||
      box.prevRunnerId ||
      bootstrap ||
      pending ||
      managed.retirement ||
      managed.epoch !== command.epoch ||
      box.desiredState !== BoxDesiredState.STARTED
    )
      return deny()
    const operation = command.command
    const update = managed.restoration ?? managed.pending
    switch (operation.operation) {
      case 'inspect':
        return
      case 'prepare':
        if (isDeepStrictEqual(update, operation.update) && !managed.restoration) return
        break
      case 'prepare_restore':
        if (
          isDeepStrictEqual(managed.restoration, operation.update) &&
          isDeepStrictEqual(managed.pending, operation.failed)
        )
          return
        break
      case 'apply':
        if (managed.claim && managed.claim === command.claim && update?.attempt_id === operation.attempt_id) return
        break
      case 'retire_prepared':
        if (
          managed.pending?.attempt_id === operation.attempt_id &&
          isDeepStrictEqual(managed.pending.predecessor, operation.predecessor)
        )
          return
        break
      case 'settle_unbind':
        if (
          managed.unbindRelease?.attemptId === operation.attempt_id &&
          managed.unbindRelease.revision === operation.revision
        )
          return
        break
      case 'release_udp': {
        const current = { snapshot: persistedOutbound(box), binding: managed.binding }
        if (
          !update &&
          !managed.unbindRelease &&
          managed.udpRelease?.revision === current.snapshot.revision &&
          managed.udpRelease.generation === operation.generation &&
          proxiesUdp(current.snapshot.policy) &&
          sameManagedSnapshot(current, operation.expected)
        )
          return
        break
      }
    }
    return deny()
  }
  if (command.key.runner_id !== runnerId) return deny()
  const ownsBoot = bootstrap !== undefined && isDeepStrictEqual(bootstrap.key, command.key)
  const ownsManaged =
    managed?.runnerId === runnerId && launch !== undefined && isDeepStrictEqual(launch.key, command.key)
  switch (command.operation) {
    case 'prepare':
    case 'start':
      if (
        ownsBoot &&
        !pending &&
        !box.prevRunnerId &&
        box.runnerId === runnerId &&
        box.desiredState === BoxDesiredState.STARTED &&
        (bootstrap.phase === 'reserved' || (command.operation === 'start' && bootstrap.phase === 'claimed'))
      )
        return
      break
    case 'receipt':
      if (ownsBoot || ownsManaged) return
      break
    case 'retire':
      if ((ownsBoot && bootstrap.phase === 'retiring') || (ownsManaged && managed.retirement)) return
      break
    case 'seal-gate':
      if (
        ownsManaged &&
        managed.epoch === command.epoch &&
        launch.generation === command.generation &&
        (box.prevRunnerId === runnerId || (box.runnerId === runnerId && box.desiredState !== BoxDesiredState.STARTED))
      )
        return
      if (
        ownsBoot &&
        bootstrap.phase === 'retiring' &&
        bootstrap.generation === command.generation &&
        (!bootstrap.epoch || bootstrap.epoch === command.epoch)
      )
        return
      break
    case 'release-gate':
      if (
        ownsBoot &&
        ownsManaged &&
        !box.prevRunnerId &&
        box.runnerId === runnerId &&
        !pending &&
        !managed.retirement &&
        box.desiredState === BoxDesiredState.STARTED &&
        bootstrap.phase !== 'retiring' &&
        bootstrap.epoch === command.epoch &&
        managed.epoch === command.epoch &&
        bootstrap.generation === command.generation &&
        isDeepStrictEqual(command.outbound, { snapshot: persistedOutbound(box), binding: managed.binding })
      )
        return
      break
  }
  return deny()
}

function checkedResult(boxId: string, runnerId: string, command: ProtectedJobCommand, result: unknown) {
  const invalid = () => new ConflictException('Protected Runner evidence is invalid')
  if (!result || typeof result !== 'object') throw invalid()
  const wrapper = result as { box_id?: unknown; native_id?: unknown; receipt?: unknown }
  if (wrapper.box_id !== boxId) throw invalid()
  switch (command.operation) {
    case 'prepare':
      if (!validOutboundRevision(wrapper.native_id)) throw invalid()
      return { box_id: boxId, native_id: wrapper.native_id }
    case 'start':
    case 'receipt':
    case 'retire': {
      const receipt = checkedBootReceipt(wrapper, boxId, command.key)
      if (
        (command.operation === 'start' && receipt.outcome !== 'confirmed') ||
        (command.operation === 'retire' && receipt.outcome !== 'retired')
      )
        throw invalid()
      return { box_id: boxId, receipt }
    }
    case 'managed-route':
      return { box_id: boxId, receipt: checkedManagedReceipt(wrapper, boxId, runnerId, command.epoch) }
    case 'release-gate':
    case 'seal-gate': {
      if (!validOutboundRevision(wrapper.native_id) || !wrapper.receipt || typeof wrapper.receipt !== 'object')
        throw invalid()
      const receipt = wrapper.receipt as {
        boot?: unknown
        generation?: unknown
        closed?: unknown
        sealed?: unknown
        outbound?: unknown
        evidence?: unknown
      }
      const boot = checkedBootReceipt({ box_id: boxId, receipt: receipt.boot }, boxId, command.key, command.epoch)
      if (
        boot.outcome !== 'confirmed' ||
        receipt.generation !== command.generation ||
        typeof receipt.closed !== 'boolean' ||
        typeof receipt.sealed !== 'boolean'
      )
        throw invalid()
      return {
        box_id: boxId,
        native_id: wrapper.native_id,
        receipt: {
          boot,
          generation: receipt.generation,
          closed: receipt.closed,
          sealed: receipt.sealed,
          ...(command.outbound && { outbound: checkedManagedSnapshot(receipt.outbound, command.epoch) }),
          ...(command.operation === 'seal-gate' && {
            evidence: checkedSealedEvidence(receipt.evidence, command.epoch),
          }),
        },
      }
    }
    case 'readiness':
      throw invalid()
  }
}
