import { ConflictException } from '@nestjs/common'
import { randomUUID } from 'node:crypto'
import type { ProxyRegistryStore } from '../outbound-proxy/proxy-registry.store'
import type { OutboundControlRecord } from '../entities/outbound-control-record'
import { proxiesUdp } from '../runner-adapter/network-policy'
import {
  authenticatedRollback,
  ManagedBinding,
  ManagedCommand,
  ManagedReceipt,
  ManagedSnapshot,
  ManagedUpdate,
  sameManagedSnapshot,
} from '../runner-adapter/protected-outbound'
import { LockedOutboundBox, outboundRecord, persistedOutbound } from '../stores/outbound-policy.store'

export type ManagedRunnerControl = (command: ManagedCommand) => Promise<ManagedReceipt>
export type ConfirmedManagedUpdate = { update: ManagedUpdate; runnerId: string; epoch: string }

export function managedUnbindMarker(update: ManagedUpdate): string | null {
  return update.predecessor.binding && !update.candidate.binding ? update.attempt_id : null
}

export function confirmsManagedApply(receipt: ManagedReceipt, update: ManagedUpdate): boolean {
  return (
    receipt.pending_attempt === null &&
    receipt.installed !== null &&
    receipt.unbind_settlement === managedUnbindMarker(update) &&
    sameManagedSnapshot(receipt.durable, update.candidate) &&
    sameManagedSnapshot(receipt.installed, update.candidate)
  )
}

export async function recoverManagedPublication(
  locked: LockedOutboundBox,
  registry: ProxyRegistryStore,
  { update: failed, runnerId, epoch }: ConfirmedManagedUpdate,
  verify?: () => Promise<boolean>,
) {
  const { box, manager } = locked
  const record = outboundRecord(box)
  const managed = record.managed
  if (
    managed?.runnerId !== runnerId ||
    managed.epoch !== epoch ||
    runnerId !== box.runnerId ||
    box.prevRunnerId ||
    record.bootstrap
  )
    return undefined
  const current = { snapshot: persistedOutbound(box), binding: managed.binding }
  if (!managed.pending && sameManagedSnapshot(current, failed.candidate)) return { box, committed: true }
  const pending = managed.pending
  if (
    managed.retirement ||
    managed.restoration ||
    pending?.attempt_id !== failed.attempt_id ||
    !sameManagedSnapshot(current, failed.predecessor) ||
    !sameManagedSnapshot(pending.predecessor, failed.predecessor) ||
    !sameManagedSnapshot(pending.candidate, failed.candidate)
  )
    return undefined
  const owner = {
    organizationId: box.organizationId,
    boxId: box.id,
    runnerId,
    runtimeEpoch: epoch,
    attemptId: failed.attempt_id,
  }
  const restoration = {
    attempt_id: randomUUID(),
    predecessor: failed.candidate,
    candidate: { ...failed.predecessor, snapshot: { ...failed.predecessor.snapshot, revision: randomUUID() } },
  }
  await registry.reserveRestoration(manager, owner, failed, restoration)
  if (verify && !(await verify())) throw new ConflictException('Managed outbound state is unavailable or unresolved')
  await locked.write({ ...record, managed: { ...managed, restoration, claim: undefined } }, undefined, new Date())
  return { box, committed: false }
}

type Pin = {
  kind: 'pending' | 'committed' | 'retained'
  registration_id: string
  revision: number
  runner_id: string
  runtime_epoch: string | null
  attempt_id: string
}

function matchesPin(pin: Pin | undefined, binding: ManagedBinding | null, runner: string): boolean {
  if (!binding) return !pin
  return (
    !!pin &&
    pin.runner_id === runner &&
    pin.runtime_epoch === binding.epoch &&
    pin.registration_id === binding.registration_id &&
    String(pin.revision) === binding.registration_revision
  )
}

async function retireUdpReleasePins(
  { box, manager }: LockedOutboundBox,
  managed: NonNullable<OutboundControlRecord['managed']>,
) {
  for (const [kind, attempt] of Object.entries(managed.udpRelease?.pins ?? {})) {
    const [removed] = await manager.query(
      `WITH removed AS (
         DELETE FROM outbound_proxy_reference
         WHERE organization_id = $1 AND box_id = $2 AND kind = $3
           AND attempt_id = $4 AND runner_id = $5 AND runtime_epoch = $6
         RETURNING kind
       ) SELECT kind FROM removed`,
      [box.organizationId, box.id, kind, attempt, managed.runnerId, managed.epoch],
    )
    if (!removed) throw new ConflictException('UDP release reference ownership differs')
  }
}

/** Reconcile exact observations from the assigned Runner under the primary Box lock. */
export async function reconcileManagedOutbound(
  locked: LockedOutboundBox,
  control: ManagedRunnerControl,
  observed?: ManagedReceipt,
  confirmed?: (update: ConfirmedManagedUpdate) => void,
): Promise<boolean> {
  const { box } = locked
  const record = outboundRecord(box)
  const managed = record.managed
  if (!managed || managed.runnerId !== box.runnerId || box.prevRunnerId || record.pending || record.bootstrap)
    return false

  const current = { snapshot: persistedOutbound(box), binding: managed.binding }
  const receipt = observed ?? (await control({ operation: 'inspect' }).catch(() => undefined))
  if (
    !receipt ||
    receipt.runner_id !== managed.runnerId ||
    receipt.epoch !== managed.epoch ||
    receipt.pending_attempt !== null ||
    !receipt.installed ||
    !sameManagedSnapshot(receipt.durable, receipt.installed)
  )
    return false

  if (managed.unbindRelease) {
    const { attemptId, revision } = managed.unbindRelease
    if (revision !== current.snapshot.revision || !sameManagedSnapshot(receipt.durable, current)) return false
    if (receipt.unbind_settlement !== null) {
      if (receipt.unbind_settlement !== attemptId) return false
      const released = await control({ operation: 'settle_unbind', attempt_id: attemptId, revision }).catch(
        () => undefined,
      )
      if (
        !released ||
        released.runner_id !== managed.runnerId ||
        released.epoch !== managed.epoch ||
        released.pending_attempt !== null ||
        released.unbind_settlement !== null ||
        !released.installed ||
        !sameManagedSnapshot(released.durable, current) ||
        !sameManagedSnapshot(released.installed, current)
      )
        return false
    }
    await locked.write({ ...record, managed: { ...managed, unbindRelease: undefined } }, undefined, null)
    return true
  }

  if (managed.udpRelease) {
    const { generation, revision } = managed.udpRelease
    if (
      revision !== current.snapshot.revision ||
      !proxiesUdp(current.snapshot.policy) ||
      receipt.unbind_settlement !== null ||
      !sameManagedSnapshot(receipt.durable, current) ||
      receipt.proxy_udp?.epoch !== managed.epoch ||
      receipt.proxy_udp?.generation !== generation
    )
      return false
    const released =
      receipt.proxy_udp.phase === 'open'
        ? receipt
        : await control({
            operation: 'release_udp',
            expected: current,
            generation,
          }).catch(() => undefined)
    if (
      !released ||
      released.runner_id !== managed.runnerId ||
      released.epoch !== managed.epoch ||
      released.pending_attempt !== null ||
      released.unbind_settlement !== null ||
      !released.installed ||
      !sameManagedSnapshot(released.durable, current) ||
      !sameManagedSnapshot(released.installed, current) ||
      released.proxy_udp?.epoch !== managed.epoch ||
      released.proxy_udp?.generation !== generation ||
      released.proxy_udp.phase !== 'open'
    )
      return false
    await retireUdpReleasePins(locked, managed)
    await locked.write({ ...record, managed: { ...managed, udpRelease: undefined } }, undefined, null)
    return true
  }

  const pending = managed.pending
  if (!pending || !sameManagedSnapshot(pending.predecessor, current)) return false
  if (managed.restoration) {
    const restore = managed.restoration
    if (!confirmsManagedApply(receipt, restore)) return false
    const marker = managedUnbindMarker(restore)
    const revision = restore.candidate.snapshot.revision
    const unbindRelease = marker ? { attemptId: marker, revision } : undefined
    const udp = proxiesUdp(restore.candidate.snapshot.policy)
    if (udp && receipt.proxy_udp?.phase !== 'installed_closed') return false
    const udpRelease = udp ? { revision, generation: receipt.proxy_udp.generation } : undefined
    await settlePinChange(locked, restore.candidate, false, { unbindRelease, udpRelease })
    return !unbindRelease
  }
  const restored = authenticatedRollback(receipt, managed.runnerId, managed.epoch, pending)
  const marker = managedUnbindMarker(pending)
  const applied = confirmsManagedApply(receipt, pending)
  const retired =
    receipt.retired_attempt === pending.attempt_id &&
    receipt.unbind_settlement === null &&
    sameManagedSnapshot(receipt.durable, current)
  if (!applied && !restored && !retired) return false
  const next = applied ? pending.candidate : (restored ?? current)
  const revision = next.snapshot.revision
  const unbindRelease = applied && marker ? { attemptId: marker, revision } : undefined
  const udp = !retired && proxiesUdp(next.snapshot.policy)
  if (udp && receipt.proxy_udp?.phase !== 'installed_closed') return false
  const udpRelease = udp ? { revision, generation: receipt.proxy_udp.generation } : undefined
  if (applied) confirmed?.({ update: pending, runnerId: managed.runnerId, epoch: managed.epoch })
  await settlePinChange(locked, next, applied, { unbindRelease, udpRelease })
  return !unbindRelease
}

/** A sealed, terminated epoch can no longer publish any of its pending stages. */
export async function settleTerminatedOutbound(locked: LockedOutboundBox): Promise<boolean> {
  const record = outboundRecord(locked.box)
  const managed = record.managed
  const retired = managed?.retirement
  if (!retired?.terminated || retired.evidence.ordinary_pending || record.pending) return false
  const { evidence } = retired
  const current = { snapshot: persistedOutbound(locked.box), binding: managed.binding }
  const pending = managed.pending
  if (!pending) {
    if (evidence.pending || !sameManagedSnapshot(evidence.durable, current)) return false
    if (managed.unbindRelease || managed.udpRelease) {
      await retireUdpReleasePins(locked, managed)
      await locked.write(
        { ...record, managed: { ...managed, unbindRelease: undefined, udpRelease: undefined } },
        undefined,
        null,
      )
    }
    return true
  }
  if (!sameManagedSnapshot(pending.predecessor, current)) return false
  if (managed.restoration) {
    const restore = managed.restoration
    if (
      evidence.pending &&
      (evidence.pending.attempt_id !== restore.attempt_id ||
        !sameManagedSnapshot(evidence.pending.predecessor, restore.predecessor) ||
        !sameManagedSnapshot(evidence.pending.candidate, restore.candidate))
    )
      return false
    const restored = !evidence.pending && sameManagedSnapshot(evidence.durable, restore.candidate)
    if (!restored && !sameManagedSnapshot(evidence.durable, pending.candidate)) {
      const rolledBack = authenticatedRollback(
        {
          ...evidence,
          runner_id: managed.runnerId,
          epoch: managed.epoch,
          pending_attempt: evidence.pending?.attempt_id ?? null,
          retired_attempt: null,
        },
        managed.runnerId,
        managed.epoch,
        restore,
      )
      if (!rolledBack) return false
    }
    await settlePinChange(locked, restored ? restore.candidate : current, false)
    return true
  }
  if (
    evidence.pending &&
    (evidence.pending.attempt_id !== pending.attempt_id ||
      !sameManagedSnapshot(evidence.pending.predecessor, pending.predecessor) ||
      !sameManagedSnapshot(evidence.pending.candidate, pending.candidate))
  )
    return false

  if (!evidence.pending && sameManagedSnapshot(evidence.durable, pending.candidate)) {
    await settlePinChange(locked, pending.candidate, true)
    return true
  }
  if (sameManagedSnapshot(evidence.durable, current)) {
    await settlePinChange(locked, current, false)
    return true
  }
  const restored = authenticatedRollback(
    {
      ...evidence,
      runner_id: managed.runnerId,
      epoch: managed.epoch,
      pending_attempt: evidence.pending?.attempt_id ?? null,
      retired_attempt: null,
    },
    managed.runnerId,
    managed.epoch,
    pending,
  )
  if (!restored) return false
  await settlePinChange(locked, restored, false)
  return true
}

async function settlePinChange(
  locked: LockedOutboundBox,
  next: ManagedSnapshot,
  applied: boolean,
  {
    unbindRelease,
    udpRelease,
  }: Pick<NonNullable<OutboundControlRecord['managed']>, 'unbindRelease' | 'udpRelease'> = {},
) {
  const { box, manager } = locked
  const record = outboundRecord(box)
  const managed = record.managed
  const pending = managed?.pending
  if (!pending) throw new ConflictException('Managed outbound attempt is missing')
  const pins: Pin[] = await manager.query(
    `SELECT kind, registration_id, revision, runner_id, runtime_epoch, attempt_id
    FROM outbound_proxy_reference WHERE organization_id = $1 AND box_id = $2`,
    [box.organizationId, box.id],
  )
  const committed = pins.find((pin) => pin.kind === 'committed')
  const shadowKind = managed.restoration ? 'retained' : 'pending'
  const candidate = pins.find((pin) => pin.kind === shadowKind)
  const restorationPin = managed.restoration && pins.find((pin) => pin.kind === 'pending')
  if (
    (!managed.restoration && pins.some((pin) => pin.kind === 'retained')) ||
    !matchesPin(committed, managed.binding, managed.runnerId) ||
    !matchesPin(candidate, pending.candidate.binding, managed.runnerId) ||
    (candidate && candidate.attempt_id !== pending.attempt_id) ||
    (managed.restoration &&
      (!matchesPin(restorationPin, managed.restoration.candidate.binding, managed.runnerId) ||
        (restorationPin && restorationPin.attempt_id !== managed.restoration.attempt_id)))
  )
    throw new ConflictException('Managed outbound reference ownership differs')

  const registrationIds = [...new Set(pins.map((pin) => pin.registration_id))].sort()
  if (registrationIds.length) {
    const lockedRegistrations = await manager.query(
      `SELECT id FROM outbound_proxy_registration
      WHERE organization_id = $1 AND id = ANY($2::uuid[]) ORDER BY id FOR SHARE`,
      [box.organizationId, registrationIds],
    )
    if (lockedRegistrations.length !== registrationIds.length) {
      throw new ConflictException('Managed outbound registration ownership differs')
    }
  }

  const releasePins: Partial<Record<'pending' | 'retained', string>> = {}
  if (udpRelease) {
    if (applied && committed) releasePins.retained = committed.attempt_id
    if (!applied && candidate) releasePins[shadowKind] = candidate.attempt_id
    if (restorationPin) releasePins.pending = restorationPin.attempt_id
  }
  if (applied && committed) {
    await manager.query(
      udpRelease
        ? "UPDATE outbound_proxy_reference SET kind = 'retained' WHERE organization_id = $1 AND box_id = $2 AND kind = 'committed'"
        : "DELETE FROM outbound_proxy_reference WHERE organization_id = $1 AND box_id = $2 AND kind = 'committed'",
      [box.organizationId, box.id],
    )
  }
  if (candidate && (applied || !udpRelease)) {
    await manager.query(
      applied
        ? "UPDATE outbound_proxy_reference SET kind = 'committed' WHERE organization_id = $1 AND box_id = $2 AND kind = 'pending'"
        : 'DELETE FROM outbound_proxy_reference WHERE organization_id = $1 AND box_id = $2 AND kind = $3',
      applied ? [box.organizationId, box.id] : [box.organizationId, box.id, shadowKind],
    )
  }
  if (restorationPin && !udpRelease) {
    await manager.query(
      "DELETE FROM outbound_proxy_reference WHERE organization_id = $1 AND box_id = $2 AND kind = 'pending'",
      [box.organizationId, box.id],
    )
  }
  await locked.write(
    {
      ...record,
      revision: next.snapshot.revision,
      managed: {
        ...managed,
        binding: next.binding,
        pending: undefined,
        restoration: undefined,
        claim: undefined,
        unbindRelease,
        ...(udpRelease
          ? { udpRelease: Object.keys(releasePins).length ? { ...udpRelease, pins: releasePins } : udpRelease }
          : {}),
      },
    },
    next.snapshot,
    unbindRelease || udpRelease ? new Date() : null,
  )
}
