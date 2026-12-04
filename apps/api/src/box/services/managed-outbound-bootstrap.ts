import { Injectable, Optional } from '@nestjs/common'
import { randomUUID } from 'node:crypto'
import { isDeepStrictEqual } from 'node:util'
import { DataSource, EntityManager } from 'typeorm'
import { Box } from '../entities/box.entity'
import { BootstrapIntent } from '../entities/outbound-control-record'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { BoxState } from '../enums/box-state.enum'
import { UNCONFIRMED_PROTECTED_PLACEHOLDER } from '../errors/protected-placeholder.error'
import { ProxyRegistryStore, ProxyReservation } from '../outbound-proxy/proxy-registry.store'
import { OutboundUdpMode } from '../runner-adapter/network-policy'
import { RunnerAdapter } from '../runner-adapter/runnerAdapter'
import { BoxRepository } from '../repositories/box.repository'
import {
  PROTECTED_PREPARATION_TIMEOUT_MS,
  ProtectedBootControl,
  ProtectedBootReceipt,
} from '../runner-adapter/protected-runner'
import {
  LockedOutboundBox,
  OutboundCommitUnknown,
  OutboundConfirmationExpired,
  OutboundPolicyStore,
  outboundRecord,
  persistedOutbound,
  primaryClockMs,
} from '../stores/outbound-policy.store'
import { settleTerminatedOutbound } from './managed-outbound-reconciliation'

type StartResult = 'ordinary' | 'pending' | 'ready' | 'managed-stopped'
type Placeholder = { image: string; metadata: Record<string, string>; nested: boolean }
type Retirement = 'stop' | 'destroy' | 'previous'

@Injectable()
export class ManagedOutboundBootstrap {
  private readonly store: OutboundPolicyStore

  constructor(
    source: DataSource,
    private readonly registry: ProxyRegistryStore,
    @Optional() private readonly boxes?: BoxRepository,
  ) {
    this.store = new OutboundPolicyStore(source)
  }

  async resolveName(org: string, name: string) {
    await this.registry.get(org, name)
  }

  async isProtected(box: Box): Promise<boolean> {
    return this.store.locked(box.id, box.organizationId, async ({ box: current, manager }) => {
      const record = outboundRecord(current)
      if (record.bootstrap || record.managed || record.bootstrapRetirement) return true
      const [reference] = await manager.query(
        'SELECT 1 FROM outbound_proxy_reference WHERE organization_id = $1 AND box_id = $2 LIMIT 1',
        [box.organizationId, box.id],
      )
      return !!reference
    })
  }

  async hasClosedAllocation(box: Box): Promise<boolean> {
    const current = await this.store.read(box.id, box.organizationId)
    const { bootstrap, bootstrapGeneration, bootstrapRetirement, managed } = outboundRecord(current)
    return (
      !bootstrap &&
      !managed &&
      !!bootstrapGeneration &&
      bootstrapRetirement?.outcome === 'retired' &&
      bootstrapRetirement.allocationClosed === true &&
      typeof bootstrapRetirement.key?.runner_id === 'string' &&
      bootstrapRetirement.key.attempt_id === bootstrapGeneration &&
      (this.ownsRetirement(current, bootstrapRetirement.key.runner_id, 'destroy') ||
        this.ownsRetirement(current, bootstrapRetirement.key.runner_id, 'previous'))
    )
  }

  async seed(manager: EntityManager, box: Box, proxyName: string | null, udp?: OutboundUdpMode) {
    const record = outboundRecord(box)
    const bootstrap = await this.makeIntent(manager, box, proxyName)
    if (udp !== undefined) bootstrap.key.policy.policy.udp = udp
    const control = { ...record, ...(udp === undefined ? {} : { udp }), bootstrap }
    await manager.update(Box, box.id, { outboundControl: control })
    box.outboundControl = control
  }

  async blocksExternalStart(box: Box): Promise<boolean> {
    const current = await this.store.read(box.id, box.organizationId)
    const record = outboundRecord(current)
    return !!(record.bootstrap || (record.managed && (record.managed.retirement || current.prevRunnerId)))
  }

  async legacyRestartIntent(box: Box) {
    const current = await this.store.read(box.id, box.organizationId)
    const record = outboundRecord(current)
    if (
      record.bootstrap ||
      record.managed ||
      record.pending ||
      current.prevRunnerId ||
      current.runnerId !== box.runnerId ||
      current.state !== BoxState.STOPPED ||
      current.pending
    )
      return undefined
    return {
      ...record,
      bootstrap: {
        proxyName: null,
        generation: randomUUID(),
        restart: true,
        key: {
          runner_id: current.runnerId,
          attempt_id: randomUUID(),
          registration_id: null,
          registration_revision: null,
          policy: persistedOutbound(current),
        },
      },
    }
  }

  private async makeIntent(
    manager: EntityManager,
    box: Box,
    proxyName: string | null,
    recovery?: BootstrapIntent['recovery'],
  ): Promise<BootstrapIntent> {
    const attemptId = randomUUID()
    const owner = { organizationId: box.organizationId, boxId: box.id, runnerId: box.runnerId, attemptId }
    const pin = recovery?.binding
      ? await this.registry.reserveRecoveryInTransaction(manager, owner, {
          runnerId: recovery.runnerId,
          binding: recovery.binding,
        })
      : proxyName === null
        ? null
        : await this.registry.reserveBootstrapInTransaction(manager, owner, proxyName)
    return {
      proxyName,
      generation: randomUUID(),
      recovery,
      key: {
        runner_id: box.runnerId,
        attempt_id: attemptId,
        registration_id: pin?.registrationId ?? null,
        registration_revision: pin ? String(pin.revision) : null,
        policy: persistedOutbound(box),
      },
    }
  }

  /** A retry with an existing claim may read or retire it, but cannot deliver material again. */
  async start(box: Box, adapter: RunnerAdapter, placeholder?: Placeholder): Promise<StartResult> {
    let current = await this.store.read(box.id, box.organizationId)
    let record = outboundRecord(current)
    if (!record.bootstrap && record.managed?.retirement?.resolved) {
      current = await this.beginRestart(current).catch(() => current)
      record = outboundRecord(current)
    }
    if (!record.bootstrap) {
      const { managed } = record
      if (current.errorReason === UNCONFIRMED_PROTECTED_PLACEHOLDER) return 'managed-stopped'
      if (!managed) return 'ordinary'
      const assigned = current.runnerId === managed.runnerId && !current.prevRunnerId
      return assigned && current.state === BoxState.STARTED && !managed.retirement ? 'ready' : 'managed-stopped'
    }
    const control = adapter.protectedBootstrap
    if (!control || !this.ownsStart(current, record.bootstrap)) return 'pending'

    try {
      const volumeRestart = !record.bootstrap.claim && !!record.bootstrap.restart && !!current.volumes?.length
      const udp = record.bootstrap.key.policy.policy.udp !== undefined
      if (!(await control.supportsProtectedBootstrap(true, volumeRestart, ...(udp ? ([true] as const) : []))))
        return 'pending'
      if (record.bootstrap.epoch) return await this.release(current, control)
      if (record.bootstrap.claim) return await this.recover(current, control)
      if (!record.bootstrap.restart && !placeholder) return 'pending'
      const claim = randomUUID()
      const reserved =
        control.queued ||
        (await this.store.locked(current.id, current.organizationId, async (locked) => {
          const currentRecord = outboundRecord(locked.box)
          const intent = currentRecord.bootstrap
          if (
            !intent ||
            intent.claim ||
            intent.epoch ||
            !this.ownsStart(locked.box, intent) ||
            intent.key.attempt_id !== record.bootstrap.key.attempt_id
          )
            return false
          const launchDeadlineMs =
            !intent.restart && !intent.recovery
              ? (await primaryClockMs(locked.manager)) + PROTECTED_PREPARATION_TIMEOUT_MS
              : undefined
          await locked.write(
            { ...currentRecord, bootstrap: { ...intent, claim, launchDeadlineMs } },
            undefined,
            launchDeadlineMs === undefined ? new Date() : new Date(launchDeadlineMs),
          )
          return true
        }))
      if (!reserved) return 'pending'
      const { key, generation, restart } = record.bootstrap
      const restartVolumes =
        restart && current.volumes?.length
          ? current.volumes.map(({ volumeId, mountPath, subpath }) => ({ volumeId, mountPath, subpath }))
          : undefined
      const receipt = await control.startProtectedBox(
        current.id,
        key,
        generation,
        restart,
        restartVolumes,
        !restart && placeholder ? { ...placeholder, box: current } : undefined,
        ...(control.queued ? ([claim] as const) : []),
      )
      await this.store.locked(current.id, current.organizationId, async (locked) => {
        const intent = outboundRecord(locked.box).bootstrap
        if (!intent || intent.claim !== claim || intent.epoch || !this.ownsStart(locked.box, intent)) return
        await this.confirm(locked, intent, receipt)
      })
      return await this.release(current, control)
    } catch {
      // The persisted claim and pin remain the authority after a lost reply.
      return 'pending'
    }
  }

  private async recover(box: Box, control: ProtectedBootControl): Promise<StartResult> {
    const current = await this.store.read(box.id, box.organizationId)
    let previous = outboundRecord(current).bootstrap
    if (!previous?.claim || previous.epoch || !this.ownsStart(current, previous)) return 'pending'
    const queued =
      previous.launchJobId && previous.phase !== 'retiring'
        ? await control.recoverProtectedStart?.(box.id, previous.key, previous.launchJobId, previous.launchDeadlineMs)
        : undefined
    if (queued === 'pending') return 'pending'
    const receipt =
      queued ??
      (previous.nativeId || previous.launchDeadlineMs === undefined || previous.phase === 'retiring'
        ? await control.readProtectedBoot(box.id, previous.key).catch(() => undefined)
        : undefined)
    const installed = receipt?.outcome === 'confirmed' ? receipt : undefined
    if (previous.launchDeadlineMs !== undefined && previous.phase !== 'retiring') {
      const claim = previous.claim
      if (installed) {
        const confirmed = await this.store
          .locked(box.id, box.organizationId, async (locked) => {
            const intent = outboundRecord(locked.box).bootstrap
            if (intent?.claim !== claim || !this.ownsStart(locked.box, intent)) return false
            if (!intent.epoch) await this.confirm(locked, intent, installed)
            return outboundRecord(locked.box).bootstrap?.epoch === installed.epoch
          })
          .catch((error: unknown) => {
            if (error instanceof OutboundConfirmationExpired) return false
            throw error
          })
        if (confirmed) return this.release(box, control)
      }
      const retirement = await this.store.locked(box.id, box.organizationId, async (locked) => {
        const intent = outboundRecord(locked.box).bootstrap
        if (
          intent?.claim !== claim ||
          intent.epoch ||
          !this.ownsStart(locked.box, intent) ||
          intent.launchDeadlineMs === undefined
        )
          return undefined
        if (intent.phase === 'retiring') return intent
        const alreadyRetired =
          receipt?.outcome === 'retired' &&
          receipt.key.attempt_id === intent.key.attempt_id &&
          receipt.nativeId === intent.nativeId
        if (!alreadyRetired && (await primaryClockMs(locked.manager)) < intent.launchDeadlineMs) return undefined
        const retiring = { ...intent, phase: 'retiring' as const, startClaimed: !!intent.startClaimed }
        await locked.writeBootstrap(retiring)
        return retiring
      })
      if (!retirement) return 'pending'
      previous = retirement
    }
    const recoverStart = previous.phase === 'retiring' ? undefined : installed
    const retired = recoverStart ? undefined : await this.retireUnconfirmedLaunch(box.id, control, previous, installed)
    await this.store.locked(box.id, box.organizationId, async (locked) => {
      const record = outboundRecord(locked.box)
      const intent = record.bootstrap
      if (intent?.claim !== previous.claim || intent.epoch || !this.ownsStart(locked.box, intent)) return
      if (recoverStart) {
        await this.confirm(locked, intent, recoverStart)
        return
      }
      if (retired?.outcome !== 'retired' || (!intent.restart && !retired.allocationClosed)) return
      if (intent.launchDeadlineMs !== undefined) {
        if (intent.nativeId !== undefined && retired.nativeId !== intent.nativeId) return
        const pin = this.pin(locked.box, intent)
        if (pin) await this.registry.retireBootstrapInTransaction(locked.manager, pin)
        await locked.manager.update(
          Box,
          { id: box.id, organizationId: box.organizationId },
          {
            errorReason: UNCONFIRMED_PROTECTED_PLACEHOLDER,
          },
        )
        await locked.write(
          { ...record, bootstrap: undefined, bootstrapRetirement: retired },
          undefined,
          null,
          BoxState.ERROR,
        )
        return
      }
      if (intent.retainedProxyRevision) {
        const next = await this.transferBootstrap(locked, intent, intent.key.runner_id)
        await locked.write({ ...record, bootstrap: next }, undefined, new Date())
        return
      }
      const pin = this.pin(locked.box, intent)
      if (pin) await this.registry.retireBootstrapInTransaction(locked.manager, pin)
      const next = await this.makeIntent(locked.manager, locked.box, intent.proxyName, intent.recovery)
      await locked.write({ ...record, bootstrap: { ...next, restart: intent.restart } })
    })
    return this.release(box, control)
  }

  private async confirm(locked: LockedOutboundBox, intent: BootstrapIntent, receipt: ProtectedBootReceipt) {
    if (
      intent.phase === 'retiring' ||
      receipt.outcome !== 'confirmed' ||
      !receipt.epoch ||
      !receipt.nativeId ||
      receipt.nativeId !== intent.nativeId ||
      receipt.generation !== intent.generation ||
      receipt.epoch === intent.recovery?.epoch
    )
      return
    const pin = this.pin(locked.box, intent)
    if (pin)
      await this.registry.promoteBootstrapInTransaction(locked.manager, pin, receipt.epoch, this.recoveryPin(intent))
    const { key, generation } = intent
    await locked.write(
      {
        ...outboundRecord(locked.box),
        revision: key.policy.revision,
        bootstrap: { ...intent, epoch: receipt.epoch },
        managed: {
          runnerId: key.runner_id,
          epoch: receipt.epoch,
          binding: pin
            ? {
                epoch: receipt.epoch,
                registration_id: pin.registrationId,
                registration_revision: String(pin.revision),
              }
            : null,
          launch: { key, generation, nativeId: receipt.nativeId },
        },
      },
      key.policy,
      undefined,
      undefined,
      intent.launchDeadlineMs,
    )
  }

  private async release(box: Box, control: ProtectedBootControl): Promise<StartResult> {
    const target = (current: Box) => {
      const { bootstrap, managed } = outboundRecord(current)
      if (
        !bootstrap ||
        bootstrap.phase === 'retiring' ||
        !bootstrap.epoch ||
        !managed ||
        bootstrap.epoch !== managed.epoch ||
        !this.ownsStart(current, bootstrap) ||
        bootstrap.recovery?.epoch === bootstrap.epoch
      )
        return
      return {
        bootstrap,
        outbound: { snapshot: persistedOutbound(current), binding: managed.binding },
      }
    }
    const send = (request: NonNullable<ReturnType<typeof target>>) =>
      control.changeProtectedBootGate(
        box.id,
        request.bootstrap.key,
        request.bootstrap.epoch,
        request.bootstrap.generation,
        'release',
        request.outbound,
      )
    // Queue authorization and completion acquire the Box lock in their own transactions.
    const queuedTarget = control.queued ? target(await this.store.read(box.id, box.organizationId)) : undefined
    if (control.queued && !queuedTarget) return 'pending'
    const queuedNative = queuedTarget ? await send(queuedTarget) : undefined
    let notification: Parameters<BoxRepository['publishCommittedUpdate']> | undefined
    const release = () =>
      this.store.locked<StartResult>(box.id, box.organizationId, async (locked) => {
        const record = outboundRecord(locked.box)
        const current = target(locked.box)
        if (!current || (queuedTarget && !isDeepStrictEqual(queuedTarget, current))) return 'pending'
        const { bootstrap } = current
        const nativeId = queuedTarget ? queuedNative : await send(current)
        if (!bootstrap.nativeId || nativeId !== bootstrap.nativeId) return 'pending'
        const previous = { ...locked.box }
        await locked.write(
          { ...record, bootstrap: undefined, bootstrapGeneration: bootstrap.key.attempt_id },
          undefined,
          null,
          BoxState.STARTED,
        )
        if (this.boxes && previous.state !== BoxState.STARTED) {
          await this.boxes.upsertLastActivity(locked.manager, box.id, locked.box.updatedAt)
          notification = [locked.box, previous]
        }
        return 'ready'
      })
    const result = await release().catch(async (error: unknown): Promise<StartResult> => {
      if (!(error instanceof OutboundCommitUnknown) || !notification) throw error
      const current = await this.store.read(box.id, box.organizationId)
      const [candidate] = notification
      if (
        current.state !== BoxState.STARTED ||
        !isDeepStrictEqual(outboundRecord(current), outboundRecord(candidate))
      ) {
        throw error
      }
      return 'ready'
    })
    if (notification) {
      const [started, before] = notification
      delete started.outboundControl
      await this.boxes.publishCommittedUpdate(started, before)
    }
    return result
  }

  async retire(box: Box, adapter: RunnerAdapter, purpose: Retirement, _force = false): Promise<boolean> {
    const control = adapter.protectedBootstrap
    if (!control) return false
    try {
      if (purpose === 'previous') {
        const settled = await this.retirePreviousBootstrap(box, control)
        if (settled !== undefined) return settled
      }
      const cancelled = purpose !== 'previous' && (await this.abandonUnconfirmed(box, control, purpose))
      const seal = (managed: NonNullable<ReturnType<typeof outboundRecord>['managed']>) =>
        control.sealProtectedEpoch(box.id, managed.launch.key, managed.epoch, managed.launch.generation)
      const queuedBox = control.queued ? await this.store.read(box.id, box.organizationId) : undefined
      const queuedManaged = queuedBox && outboundRecord(queuedBox).managed
      const queuedEvidence =
        queuedManaged?.launch &&
        !queuedManaged.retirement &&
        this.ownsRetirement(queuedBox, queuedManaged.runnerId, purpose)
          ? await seal(queuedManaged)
          : undefined
      const sealed = await this.store.locked(box.id, box.organizationId, async (locked) => {
        const record = outboundRecord(locked.box)
        const managed = record.managed
        if (!managed?.launch || !this.ownsRetirement(locked.box, managed.runnerId, purpose)) return false
        if (managed.retirement) return true
        if (control.queued && (!queuedEvidence || !isDeepStrictEqual(queuedManaged, managed))) return false
        const evidence = queuedEvidence ?? (await seal(managed))
        await locked.write(
          { ...record, managed: { ...managed, retirement: { evidence, terminated: false } } },
          undefined,
          new Date(),
        )
        return true
      })
      if (!sealed) return cancelled
      const target = outboundRecord(await this.store.read(box.id, box.organizationId)).managed
      if (!target?.launch || !target.retirement) return false
      const receipt = target.retirement.terminated
        ? undefined
        : await control.retireProtectedBoot(box.id, target.launch.key, target.epoch).catch(() => undefined)
      const reconciled = await this.store.locked(box.id, box.organizationId, async (locked) => {
        const record = outboundRecord(locked.box)
        const managed = record.managed
        const retirement = managed?.retirement
        if (
          !retirement ||
          !managed.launch ||
          managed.launch.key.attempt_id !== target.launch.key.attempt_id ||
          managed.epoch !== target.epoch ||
          !this.ownsRetirement(locked.box, managed.runnerId, purpose)
        )
          return false
        if (!retirement.terminated) {
          if (
            receipt?.outcome !== 'retired' ||
            receipt.epoch !== managed.epoch ||
            receipt.generation !== managed.launch.generation ||
            receipt.nativeId !== managed.launch.nativeId
          )
            return false
          await locked.write({
            ...record,
            bootstrap: undefined,
            managed: { ...managed, retirement: { ...retirement, terminated: true } },
          })
        }
        if (!retirement.resolved) {
          if (!(await settleTerminatedOutbound(locked))) return false
          const current = outboundRecord(locked.box)
          await locked.write(
            {
              ...current,
              managed: { ...current.managed, retirement: { ...current.managed.retirement, resolved: true } },
            },
            undefined,
            purpose === 'stop' ? null : new Date(),
          )
        }
        return true
      })
      if (!reconciled || purpose === 'stop') return reconciled
      await control.removeRetiredEpoch(box.id, target.launch.key, target.epoch)
      return await this.store.locked(box.id, box.organizationId, async (locked) => {
        const record = outboundRecord(locked.box)
        const managed = record.managed
        if (
          !managed?.launch ||
          !managed.retirement?.resolved ||
          managed.launch.key.attempt_id !== target.launch.key.attempt_id ||
          managed.epoch !== target.epoch ||
          !this.ownsRetirement(locked.box, managed.runnerId, purpose)
        )
          return false
        if (purpose === 'previous') {
          const needsStart =
            locked.box.state === BoxState.STARTED && locked.box.desiredState === BoxDesiredState.STARTED
          await locked.manager.update(
            Box,
            { id: box.id, organizationId: box.organizationId },
            {
              prevRunnerId: null,
              ...(needsStart ? { state: BoxState.UNKNOWN, pending: true } : {}),
            },
          )
          box.prevRunnerId = null
          if (needsStart) {
            box.state = BoxState.UNKNOWN
            box.pending = true
          }
        }
        if (purpose === 'destroy' || locked.box.desiredState === BoxDesiredState.DESTROYED) {
          await this.registry.releaseRetiredBinding(
            locked.manager,
            box.organizationId,
            box.id,
            managed.runnerId,
            managed.binding,
          )
          await locked.write({ ...record, managed: undefined }, undefined, null)
        }
        return true
      })
    } catch {
      return false
    }
  }

  private async retirePreviousBootstrap(box: Box, control: ProtectedBootControl): Promise<boolean | undefined> {
    const previous = await this.store.locked(box.id, box.organizationId, async (locked) => {
      const { bootstrap, managed } = outboundRecord(locked.box)
      if (
        !bootstrap?.generation ||
        managed?.launch?.key.attempt_id === bootstrap.key.attempt_id ||
        !this.ownsRetirement(locked.box, bootstrap.key.runner_id, 'previous')
      ) {
        return
      }
      if (bootstrap.phase !== 'retiring') {
        await locked.writeBootstrap({ ...bootstrap, phase: 'retiring', startClaimed: !!bootstrap.startClaimed })
      }
      return { intent: bootstrap, generation: bootstrap.generation, replacement: locked.box.runnerId }
    })
    if (!previous) return

    const { intent, generation, replacement } = previous
    const receipt = await control.readProtectedBoot(box.id, intent.key).catch(() => undefined)
    if (receipt?.outcome === 'confirmed') {
      if (!receipt.epoch || receipt.nativeId !== intent.nativeId || receipt.generation !== generation) return false
      await control.sealProtectedEpoch(box.id, intent.key, receipt.epoch, generation)
    }
    const retired = await control.retireProtectedBoot(box.id, intent.key).catch(() => undefined)
    if (
      retired?.outcome !== 'retired' ||
      (intent.nativeId && retired.nativeId !== intent.nativeId) ||
      (receipt?.outcome === 'confirmed' && retired.epoch !== receipt.epoch) ||
      (retired.epoch === null ? !retired.noSpawn : retired.generation !== generation)
    ) {
      return false
    }

    return this.store.locked(box.id, box.organizationId, async (locked) => {
      const record = outboundRecord(locked.box)
      const retiring = record.bootstrap
      if (
        retiring?.key.attempt_id !== intent.key.attempt_id ||
        retiring.phase !== 'retiring' ||
        locked.box.runnerId !== replacement ||
        !this.ownsRetirement(locked.box, retiring.key.runner_id, 'previous')
      ) {
        return false
      }
      const pin = this.pin(locked.box, retiring)
      const managed = record.managed
      const predecessorStillOwnsAllocation =
        retiring.restart &&
        retired.noSpawn &&
        retired.epoch === null &&
        !!retiring.nativeId &&
        managed?.runnerId === retiring.key.runner_id &&
        managed.launch?.nativeId === retiring.nativeId &&
        (!pin ||
          (managed.binding?.registration_id === pin.registrationId &&
            managed.binding.registration_revision === String(pin.revision)))
      if (!retired.allocationClosed && !predecessorStillOwnsAllocation) return false
      if (record.managed) {
        if (pin) await this.registry.retireBootstrapInTransaction(locked.manager, pin)
        await locked.write({ ...record, bootstrap: undefined }, undefined, new Date())
        return
      }

      const shouldStart = locked.box.desiredState === BoxDesiredState.STARTED
      if (shouldStart && !replacement) return false
      const next = shouldStart && replacement ? await this.transferBootstrap(locked, retiring, replacement) : undefined
      if (!next && pin) await this.registry.retireBootstrapInTransaction(locked.manager, pin)
      await locked.manager.update(Box, { id: box.id, organizationId: box.organizationId }, { prevRunnerId: null })
      box.prevRunnerId = null
      if (next) box.state = BoxState.UNKNOWN
      await locked.write(
        { ...record, bootstrap: next, bootstrapGeneration: next?.key.attempt_id ?? retiring.key.attempt_id },
        undefined,
        next ? new Date() : null,
        next ? BoxState.UNKNOWN : undefined,
      )
      return true
    })
  }

  private async transferBootstrap(
    locked: LockedOutboundBox,
    intent: BootstrapIntent,
    runnerId: string,
  ): Promise<BootstrapIntent> {
    const attemptId = randomUUID()
    const pin = this.pin(locked.box, intent)
    if (pin) await this.registry.transferBootstrapInTransaction(locked.manager, pin, { runnerId, attemptId })
    return {
      proxyName: intent.proxyName,
      generation: randomUUID(),
      key: { ...intent.key, runner_id: runnerId, attempt_id: attemptId },
      retainedProxyRevision: pin ? true : undefined,
    }
  }

  private async abandonUnconfirmed(box: Box, control: ProtectedBootControl, purpose: 'stop' | 'destroy') {
    const observed = await this.store.read(box.id, box.organizationId)
    const target = outboundRecord(observed).bootstrap
    if (!target || target.epoch || !this.ownsRetirement(observed, target.key.runner_id, purpose)) return false
    const receipt = target.claim
      ? await control.readProtectedBoot(box.id, target.key).catch(() => undefined)
      : undefined
    const installed = receipt?.outcome === 'confirmed' ? receipt : undefined
    const promoteStart = target.phase === 'retiring' ? undefined : installed
    const retired =
      target.claim && !promoteStart ? await this.retireUnconfirmedLaunch(box.id, control, target, installed) : undefined
    return this.store.locked(box.id, box.organizationId, async (locked) => {
      const record = outboundRecord(locked.box)
      const intent = record.bootstrap
      if (
        !intent ||
        intent.key.attempt_id !== target.key.attempt_id ||
        intent.claim !== target.claim ||
        intent.epoch ||
        !this.ownsRetirement(locked.box, intent.key.runner_id, purpose)
      )
        return false
      const pin = this.pin(locked.box, intent)
      if (promoteStart) {
        await this.confirm(locked, intent, promoteStart)
        return false
      }
      if (
        intent.claim &&
        (retired?.outcome !== 'retired' || (!(intent.restart && purpose === 'stop') && !retired.allocationClosed))
      )
        return false
      if (pin) await this.registry.retireBootstrapInTransaction(locked.manager, pin)
      await locked.write({ ...record, bootstrap: undefined }, undefined, record.managed ? new Date() : null)
      return true
    })
  }

  private async retireUnconfirmedLaunch(
    boxId: string,
    control: ProtectedBootControl,
    intent: BootstrapIntent,
    installed?: ProtectedBootReceipt,
  ): Promise<ProtectedBootReceipt | undefined> {
    if (installed) {
      const { epoch, generation, nativeId } = installed
      if (!epoch || !generation || !nativeId || generation !== intent.generation || nativeId !== intent.nativeId) return
      await control.sealProtectedEpoch(boxId, intent.key, epoch, generation)
    }
    const retired = await control.retireProtectedBoot(boxId, intent.key, undefined, true).catch(() => undefined)
    if (
      installed &&
      (retired?.epoch !== installed.epoch ||
        retired?.generation !== installed.generation ||
        retired?.nativeId !== installed.nativeId)
    ) {
      return
    }
    return retired
  }

  private async beginRestart(box: Box): Promise<Box> {
    return this.store.locked(box.id, box.organizationId, async (locked) => {
      const record = outboundRecord(locked.box)
      const managed = record.managed
      if (
        record.bootstrap ||
        !managed?.retirement?.resolved ||
        locked.box.prevRunnerId ||
        locked.box.desiredState !== BoxDesiredState.STARTED
      )
        return locked.box
      const { binding, runnerId, epoch } = managed
      const name = binding
        ? await this.registry.nameForRegistration(locked.manager, box.organizationId, binding.registration_id)
        : null
      if (binding && !name) return locked.box
      const bootstrap = await this.makeIntent(locked.manager, locked.box, name, { binding, runnerId, epoch })
      const restart = locked.box.runnerId === runnerId
      await locked.write({
        ...record,
        bootstrap: { ...bootstrap, restart, nativeId: restart ? managed.launch?.nativeId : undefined },
      })
      return locked.box
    })
  }

  private ownsRetirement(box: Box, runnerId: string, purpose: Retirement): boolean {
    if (purpose === 'previous') {
      return (
        box.prevRunnerId === runnerId &&
        box.runnerId !== runnerId &&
        [BoxDesiredState.STARTED, BoxDesiredState.DESTROYED].includes(box.desiredState)
      )
    }
    return (
      box.runnerId === runnerId &&
      !box.prevRunnerId &&
      box.desiredState === (purpose === 'destroy' ? BoxDesiredState.DESTROYED : BoxDesiredState.STOPPED)
    )
  }

  private recoveryPin(intent: BootstrapIntent) {
    return intent.recovery?.binding
      ? { runnerId: intent.recovery.runnerId, binding: intent.recovery.binding }
      : undefined
  }

  private ownsStart(box: Box, intent: BootstrapIntent): boolean {
    return box.runnerId === intent.key.runner_id && !box.prevRunnerId && box.desiredState === BoxDesiredState.STARTED
  }

  private pin(box: Box, intent: BootstrapIntent): ProxyReservation<null> | null {
    const { key } = intent
    return key.registration_id === null
      ? null
      : {
          organizationId: box.organizationId,
          boxId: box.id,
          runnerId: key.runner_id,
          attemptId: key.attempt_id,
          runtimeEpoch: null,
          registrationId: key.registration_id,
          revision: Number(key.registration_revision),
        }
  }
}
