import { ConflictException, ForbiddenException, Injectable, Optional } from '@nestjs/common'
import { timingSafeEqual } from 'node:crypto'
import { isDeepStrictEqual } from 'node:util'
import { DataSource } from 'typeorm'
import { validate as isUuid } from 'uuid'
import { Box } from '../entities/box.entity'
import { BootstrapIntent } from '../entities/outbound-control-record'
import { Job } from '../entities/job.entity'
import { JobType } from '../enums/job-type.enum'
import { JobStatus } from '../enums/job-status.enum'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { BoxState } from '../enums/box-state.enum'
import { ProxyRegistryStore } from '../outbound-proxy/proxy-registry.store'
import { BoxRepository } from '../repositories/box.repository'
import {
  checkedBootReceipt,
  PROTECTED_PREPARATION_TIMEOUT_MS,
  ProtectedBootKey,
  ProtectedBootRoute,
} from '../runner-adapter/protected-runner'
import type { ManagedBinding } from '../runner-adapter/protected-outbound'
import { requireCommandAuthority, requireProtectedJob, requireProtectedRunner } from './protected-job-queue.service'
import {
  LockedOutboundBox,
  outboundRecord,
  OutboundCommitUnknown,
  OutboundPolicyStore,
  persistedOutbound,
  primaryClockMs,
} from '../stores/outbound-policy.store'

type Authorization = {
  operation: 'prepare' | 'start' | 'receipt' | 'retire'
  box_id: string
  key: ProtectedBootKey
  fingerprint?: string
  native_id?: string
}

function exactIntent({ box }: LockedOutboundBox, key: ProtectedBootKey): BootstrapIntent {
  const { bootstrap, managed } = outboundRecord(box)
  if (bootstrap && isDeepStrictEqual(bootstrap.key, key)) return bootstrap
  if (managed?.retirement && managed.launch && isDeepStrictEqual(managed.launch.key, key)) {
    return { ...managed.launch, epoch: managed.epoch, phase: 'retiring', startClaimed: true }
  }
  throw new ForbiddenException('Protected bootstrap owner differs')
}

function matchesFingerprint(expected: string | undefined, value: unknown): boolean {
  return (
    typeof value === 'string' &&
    typeof expected === 'string' &&
    /^[0-9a-f]{64}$/.test(value) &&
    /^[0-9a-f]{64}$/.test(expected) &&
    timingSafeEqual(Buffer.from(expected, 'hex'), Buffer.from(value, 'hex'))
  )
}

@Injectable()
export class ProtectedBootstrapService {
  private readonly store: OutboundPolicyStore

  constructor(
    private readonly source: DataSource,
    private readonly boxes: BoxRepository,
    @Optional() private readonly proxyRegistry?: ProxyRegistryStore,
  ) {
    this.store = new OutboundPolicyStore(source)
  }

  async identity(runnerId: string, authorization: string | undefined) {
    const connection = this.source.createQueryRunner('master')
    try {
      await requireProtectedRunner(connection.manager, runnerId, authorization, '0')
      return { runner_id: runnerId, ordinary_create: true }
    } finally {
      await connection.release()
    }
  }

  async authorizeOrdinaryCreate(runnerId: string, authorization: string | undefined, boxId: string, jobId?: string) {
    return this.store.locked(boxId, undefined, async ({ box, manager }) => {
      await requireProtectedRunner(manager, runnerId, authorization, jobId ? '2' : '0')
      if (
        jobId &&
        !(await manager.existsBy(Job, {
          id: jobId,
          runnerId,
          resourceId: boxId,
          type: JobType.CREATE_BOX,
          status: JobStatus.IN_PROGRESS,
        }))
      ) {
        throw new ForbiddenException('Ordinary create is no longer assigned')
      }
      const { bootstrap, bootstrapGeneration, bootstrapRetirement, managed } = outboundRecord(box)
      if (
        box.runnerId !== runnerId ||
        box.prevRunnerId ||
        bootstrap ||
        managed ||
        bootstrapGeneration ||
        bootstrapRetirement
      ) {
        throw new ForbiddenException('Ordinary create is unavailable for this assignment')
      }
      const [reference] = await manager.query(
        'SELECT 1 FROM outbound_proxy_reference WHERE organization_id = $1 AND box_id = $2 LIMIT 1',
        [box.organizationId, box.id],
      )
      if (reference) throw new ForbiddenException('Ordinary create is unavailable for this assignment')
      return { runner_id: runnerId, box_id: box.id }
    })
  }

  async authorize(runnerId: string, authorization: string | undefined, request: Authorization) {
    return this.store.locked(request.box_id, undefined, async (locked) => {
      await requireProtectedRunner(locked.manager, runnerId, authorization, '0')
      return this.grantBootstrap(locked, runnerId, request)
    })
  }

  async authorizeQueued(
    runnerId: string,
    authorization: string | undefined,
    jobId: string,
    boxId: string,
    fingerprint?: string,
    nativeId?: string,
    replay = false,
  ) {
    return this.store.locked(boxId, undefined, async (locked) => {
      await requireProtectedRunner(locked.manager, runnerId, authorization, '2')
      const command = await requireProtectedJob(locked.manager, jobId, runnerId, boxId)
      requireCommandAuthority(locked, runnerId, command)
      if (
        (command.operation === 'prepare' || command.operation === 'start') &&
        outboundRecord(locked.box).bootstrap?.launchJobId !== jobId
      ) {
        throw new ForbiddenException('Protected launch Job does not own the current attempt')
      }
      switch (command.operation) {
        case 'prepare':
        case 'start':
        case 'receipt':
        case 'retire':
          return this.grantBootstrap(
            locked,
            runnerId,
            {
              operation: replay && command.operation === 'start' ? 'receipt' : command.operation,
              box_id: boxId,
              key: command.key,
              fingerprint,
              native_id: nativeId,
            },
            true,
          )
        case 'managed-route':
          if (command.command.operation === 'apply') {
            const managed = outboundRecord(locked.box).managed
            const update = managed.restoration ?? managed.pending
            if (!this.proxyRegistry) throw new ForbiddenException('Protected proxy registry is unavailable')
            const owner = {
              organizationId: locked.box.organizationId,
              boxId,
              runnerId,
              runtimeEpoch: managed.epoch,
              attemptId: managed.pending.attempt_id,
            }
            if (managed.restoration) {
              await this.proxyRegistry.lockRestorationVersions(
                locked.manager,
                owner,
                managed.pending,
                managed.restoration,
              )
            } else if (!(await this.proxyRegistry.lockUpdateVersions(locked.manager, owner, update))) {
              throw new ForbiddenException('Protected proxy update was superseded by a newer revision')
            }
            const load = async (binding: ManagedBinding | null) => {
              if (!binding) return null
              const route = await this.proxyRegistry.loadPinnedRoute(
                locked.manager,
                locked.box.organizationId,
                binding.registration_id,
                Number(binding.registration_revision),
              )
              return { ...route, binding }
            }
            return {
              runner_id: runnerId,
              candidate_route: await load(update.candidate.binding),
              predecessor_route: await load(update.predecessor.binding),
            }
          }
      }
      return { runner_id: runnerId }
    })
  }

  private async grantBootstrap(locked: LockedOutboundBox, runnerId: string, request: Authorization, queued = false) {
    const intent = exactIntent(locked, request.key)
    if (intent.key.runner_id !== runnerId) throw new ForbiddenException('Protected bootstrap owner differs')
    let nativeId = intent.nativeId
    let route: ProtectedBootRoute | undefined

    switch (request.operation) {
      case 'prepare':
        if (!queued && this.proxyRegistry && !this.proxyRegistry.acceptsNewWork) {
          throw new ForbiddenException('Managed outbound proxy is unavailable')
        }
        await this.requireCurrentReservation(locked, intent)
        if (!matchesFingerprint(intent.prepareFingerprint, request.fingerprint)) {
          throw new ForbiddenException('Protected preparation does not match its reservation')
        }
        break
      case 'start':
        if (!queued && this.proxyRegistry && !this.proxyRegistry.acceptsNewWork) {
          throw new ForbiddenException('Managed outbound proxy is unavailable')
        }
        await this.requireCurrentReservation(locked, intent)
        if (intent.restart && !nativeId) nativeId = request.native_id
        if (
          !nativeId ||
          nativeId !== request.native_id ||
          !matchesFingerprint(intent.startFingerprint, request.fingerprint)
        ) {
          throw new ForbiddenException('Protected start does not match its reservation')
        }
        if (intent.generation && intent.key.registration_id !== null) {
          if (!this.proxyRegistry) throw new ForbiddenException('Protected proxy registry is unavailable')
          route = await this.proxyRegistry.loadBootstrapRoute(
            locked.manager,
            {
              organizationId: locked.box.organizationId,
              boxId: locked.box.id,
              runnerId,
              attemptId: intent.key.attempt_id,
              runtimeEpoch: null,
              registrationId: intent.key.registration_id,
              revision: Number(intent.key.registration_revision),
            },
            intent.recovery?.binding
              ? { runnerId: intent.recovery.runnerId, binding: intent.recovery.binding }
              : undefined,
            intent.retainedProxyRevision,
          )
        }
        await this.requireCurrentReservation(locked, intent)
        await locked.writeBootstrap({ ...intent, nativeId, phase: 'claimed', startClaimed: true })
        break
      case 'receipt':
        break
      case 'retire':
        if (intent.phase !== 'retiring') throw new ForbiddenException('Protected bootstrap is not retiring')
        break
      default:
        throw new ForbiddenException('Unknown protected bootstrap operation')
    }
    return {
      runner_id: runnerId,
      native_id: nativeId,
      start_claimed: request.operation === 'start' || !!intent.startClaimed,
      epoch: intent.epoch,
      ...(route ? { route } : {}),
      ...(request.operation === 'retire' &&
      intent.generation &&
      locked.box.runnerId === runnerId &&
      !locked.box.prevRunnerId &&
      ((intent.restart && locked.box.desiredState !== BoxDesiredState.DESTROYED) ||
        (locked.box.desiredState === BoxDesiredState.STOPPED &&
          outboundRecord(locked.box).managed?.launch?.key.attempt_id === intent.key.attempt_id))
        ? { preserve_allocation: true }
        : {}),
    }
  }

  async armManagedAttempt(
    boxId: string,
    key: ProtectedBootKey,
    startFingerprint: string,
    prepareFingerprint?: string,
    schedule?: (locked: LockedOutboundBox) => Promise<Job>,
    queuedClaim?: string,
  ): Promise<number | undefined> {
    return this.store.locked(boxId, undefined, async (locked) => {
      const intent = exactIntent(locked, key)
      const claim = queuedClaim ?? intent.claim
      if (!intent.generation || !claim || (queuedClaim && intent.claim) || intent.phase || intent.epoch) {
        throw new ForbiddenException('Protected launch is already armed')
      }
      const launchDeadlineMs =
        queuedClaim && !intent.restart && !intent.recovery
          ? (await primaryClockMs(locked.manager)) + PROTECTED_PREPARATION_TIMEOUT_MS
          : intent.launchDeadlineMs
      const armed: BootstrapIntent = {
        ...intent,
        claim,
        launchDeadlineMs,
        phase: 'reserved',
        startClaimed: false,
        startFingerprint,
        prepareFingerprint,
      }
      await this.requireCurrentReservation(locked, armed)
      if (schedule) {
        const record = outboundRecord(locked.box)
        await locked.write(
          { ...record, bootstrap: armed },
          undefined,
          launchDeadlineMs === undefined ? new Date() : new Date(launchDeadlineMs),
        )
        const job = await schedule(locked)
        await locked.writeBootstrap({ ...armed, launchJobId: job.id })
      } else {
        await locked.writeBootstrap(armed)
      }
      return launchDeadlineMs
    })
  }

  async reserve(box: Box, key: ProtectedBootKey, prepareFingerprint: string, startFingerprint: string): Promise<void> {
    await this.store.locked(box.id, box.organizationId, async (locked) => {
      const record = outboundRecord(locked.box)
      const current = record.bootstrap
      if (
        current?.phase === 'reserved' &&
        current.nativeId === undefined &&
        isDeepStrictEqual(current.key, key) &&
        matchesFingerprint(current.prepareFingerprint, prepareFingerprint) &&
        matchesFingerprint(current.startFingerprint, startFingerprint)
      ) {
        return
      }
      const intent = { key, prepareFingerprint, startFingerprint, phase: 'reserved' as const, startClaimed: false }
      await this.requireCurrentReservation(locked, intent)
      if (
        record.bootstrap ||
        record.bootstrapGeneration === key.attempt_id ||
        !isUuid(key.attempt_id) ||
        ![BoxState.CREATING, BoxState.STARTING, BoxState.STOPPED].includes(locked.box.state) ||
        !isDeepStrictEqual(persistedOutbound(locked.box), key.policy)
      ) {
        throw new ConflictException('A protected bootstrap already owns this Box or attempt')
      }
      await locked.writeBootstrap(intent)
    })
  }

  async prepared(boxId: string, key: ProtectedBootKey, nativeId: string): Promise<void> {
    await this.store.locked(boxId, undefined, async (locked) => {
      const intent = exactIntent(locked, key)
      await this.requireCurrentReservation(locked, intent)
      if (intent.nativeId && intent.nativeId !== nativeId) throw new ConflictException('Prepared native Box differs')
      await locked.writeBootstrap({ ...intent, nativeId })
    })
  }

  async beginRetirement(
    boxId: string,
    key: ProtectedBootKey,
    expectedEpoch?: string,
    onlyUnsettled = false,
  ): Promise<string | undefined> {
    return this.store.locked(boxId, undefined, async (locked) => {
      const intent = exactIntent(locked, key)
      if (onlyUnsettled && (intent.phase === 'confirmed' || intent.epoch)) {
        throw new ConflictException('Protected startup already settled')
      }
      if (expectedEpoch !== undefined && intent.epoch !== expectedEpoch) {
        throw new ConflictException('Runner did not return exact protected bootstrap evidence')
      }
      if (intent.phase !== 'retiring') {
        await locked.writeBootstrap({ ...intent, phase: 'retiring', startClaimed: !!intent.startClaimed })
      }
      return intent.epoch
    })
  }

  async settle(boxId: string, key: ProtectedBootKey, evidence: unknown): Promise<void> {
    let transition: Parameters<BoxRepository['publishCommittedUpdate']> | undefined
    try {
      await this.store.locked(boxId, undefined, async (locked) => {
        const intent = exactIntent(locked, key)
        const receipt = checkedBootReceipt(evidence, boxId, key, intent.epoch)
        if (intent.generation) return
        const commit = async (...updates: Parameters<LockedOutboundBox['writeBootstrap']>) => {
          const previous = { ...locked.box }
          await locked.writeBootstrap(...updates)
          if (locked.box.state !== previous.state) {
            await this.boxes.upsertLastActivity(locked.manager, boxId, locked.box.updatedAt)
            transition = [locked.box, previous]
          }
        }
        if (receipt.outcome === 'confirmed' && receipt.epoch && intent.phase === 'claimed') {
          if (
            receipt.nativeId !== intent.nativeId ||
            locked.box.runnerId !== key.runner_id ||
            locked.box.desiredState !== BoxDesiredState.STARTED
          ) {
            throw new ConflictException('Protected startup no longer owns the assignment')
          }
          await commit({ ...intent, phase: 'confirmed', epoch: receipt.epoch }, BoxState.STARTED)
          return
        }
        if (receipt.outcome === 'retired' && intent.phase === 'retiring' && receipt.allocationClosed === true) {
          if (
            (intent.nativeId !== undefined && receipt.nativeId !== intent.nativeId) ||
            (receipt.epoch === null && intent.startClaimed && !receipt.noSpawn)
          ) {
            throw new ConflictException('Protected cleanup does not prove the exact native allocation')
          }
          await commit(undefined, BoxState.STOPPED, receipt)
          return
        }
        if (receipt.outcome === 'confirmed' && intent.phase === 'confirmed' && receipt.nativeId === intent.nativeId)
          return
        throw new ConflictException('Protected bootstrap evidence does not match its phase')
      })
    } catch (error) {
      if (!(error instanceof OutboundCommitUnknown) || !transition) throw error
      const [candidate] = transition
      const persisted = await this.store.read(boxId, candidate.organizationId)
      if (
        persisted.state !== candidate.state ||
        !isDeepStrictEqual(outboundRecord(persisted), outboundRecord(candidate))
      ) {
        throw error
      }
    }
    if (transition) {
      const [box, previous] = transition
      delete box.outboundControl
      await this.boxes.publishCommittedUpdate(box, previous)
    }
  }

  private async requireCurrentReservation(locked: LockedOutboundBox, intent: BootstrapIntent): Promise<void> {
    if (
      intent.phase !== 'reserved' ||
      locked.box.runnerId !== intent.key.runner_id ||
      locked.box.prevRunnerId ||
      locked.box.desiredState !== BoxDesiredState.STARTED ||
      outboundRecord(locked.box).pending ||
      (intent.launchDeadlineMs !== undefined && (await primaryClockMs(locked.manager)) >= intent.launchDeadlineMs)
    ) {
      throw new ForbiddenException('Protected bootstrap reservation is unavailable')
    }
  }
}
