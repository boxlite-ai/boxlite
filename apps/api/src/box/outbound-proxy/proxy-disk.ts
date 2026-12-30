/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */
import { isDeepStrictEqual } from 'node:util'
import { EntityManager } from 'typeorm'
import { Box } from '../entities/box.entity'
import { BoxMigration } from '../entities/box-migration.entity'
import { Checkpoint, CheckpointProxy } from '../entities/checkpoint.entity'
import { Runner } from '../entities/runner.entity'
import { BoxState } from '../enums/box-state.enum'
import { isBoxCommerciallyAdmitted } from '../utils/box-admission.util'
import { requiresExtendedOutbound, supportsExtendedOutbound } from '../utils/extended-outbound'
import { readyForProxy, supportsProxy } from '../utils/proxy-runner'
import { recordImport, references } from './proxy-job'
import { Allocation, changed } from './proxy-proof'

// Called under the existing Box lock. Never publish a half-installed binding
// in the export or infer a direct route from a malformed preview reference.
export async function stoppedBinding(tx: EntityManager, box: Box): Promise<CheckpointProxy | undefined> {
  const rows = await references(tx, box)
  if (!rows.length) return undefined
  const [owner] = rows
  if (
    rows.length !== 1 ||
    owner.kind !== 'committed' ||
    owner.intent.phase !== 'stopped' ||
    !isBoxCommerciallyAdmitted(box) ||
    box.state !== BoxState.STOPPED
  )
    throw changed()
  return { organizationId: box.organizationId, registrationId: owner.id, udp: owner.udp }
}

async function lockRegistration(tx: EntityManager, pin: CheckpointProxy) {
  if ('revision' in pin || !['blocked', 'proxy'].includes(pin.udp)) throw changed()
  const [registration] = await tx.query(
    `SELECT id FROM outbound_proxy_registration WHERE organization_id=$1 AND id=$2 FOR SHARE`,
    [pin.organizationId, pin.registrationId],
  )
  if (!registration) throw changed()
}

export async function captureBinding(tx: EntityManager, box: Box, runner: Runner, checkpoint: Checkpoint) {
  const pin = await stoppedBinding(tx, box)
  if (!pin) return
  if (checkpoint.kind !== 'disk' || runner.id !== box.runnerId || !readyForProxy(runner)) throw changed()
  await lockRegistration(tx, pin)
  checkpoint.environment.outboundProxy = pin
}

function imported(
  box: Box,
  runner: string,
  pin: CheckpointProxy,
  operation: string,
  sequence: number,
  nativeId: string,
): Allocation {
  if (!operation || !Number.isSafeInteger(sequence) || sequence < 1 || !/^[A-Za-z0-9_-]{1,128}$/.test(nativeId))
    throw changed()
  return {
    phase: 'stopped',
    disk: { nativeId, restoreKey: box.id + '/' + sequence + '/' + operation },
    key: {
      organization: box.organizationId,
      runner,
      attempt: operation,
      gate: { epoch: operation, generation: operation },
      binding: { registration_id: pin.registrationId, epoch: operation },
      udp: pin.udp,
    },
  }
}

// Commit disk provenance and placement together. A rollback before this point
// leaves the source owner unchanged. Import itself never authorizes startup.
export async function moveBinding(tx: EntityManager, box: Box, m: BoxMigration, runner: Runner, nativeId: string) {
  const pin = await stoppedBinding(tx, box)
  if (!pin) return true
  if (
    !readyForProxy(runner) ||
    m.sourceRunnerId !== box.runnerId ||
    m.runnerId !== runner.id ||
    m.archive?.sourceBoxId !== box.id ||
    m.archive?.checkpointId !== m.operationId ||
    m.archive.exportJobId !== m.exportJobId ||
    m.archive.arcPath !== m.arcPath ||
    !m.isUndisturbedBy(box)
  )
    return false
  const allocation = imported(box, runner.id, pin, m.operationId, m.targetSequence, nativeId)
  await lockRegistration(tx, pin)
  await recordImport(tx, box, allocation)
  return true
}

export async function restoreBinding(
  tx: EntityManager,
  box: Box,
  checkpoint: Checkpoint,
  operation: string,
  sequence: number,
  nativeId: string,
) {
  const { environment, archive } = checkpoint
  const pin = environment.outboundProxy
  if (!pin) return
  if (
    checkpoint.organizationId !== box.organizationId ||
    pin.organizationId !== box.organizationId ||
    !box.runnerId ||
    !isBoxCommerciallyAdmitted(box) ||
    !archive ||
    checkpoint.kind !== 'disk' ||
    (archive.kind ?? 'disk') !== 'disk' ||
    archive.checkpointId !== checkpoint.id ||
    archive.sourceBoxId !== checkpoint.sourceBoxId ||
    archive.sourceBoxId === box.id ||
    archive.exportJobId !== checkpoint.exportJobId ||
    archive.arcPath !== checkpoint.arcPath ||
    box.outboundEnabled !== environment.outboundEnabled ||
    !isDeepStrictEqual(box.outboundAllowNet ?? [], environment.outboundAllowNet ?? []) ||
    !isDeepStrictEqual(box.outboundDenyNet ?? null, environment.outboundDenyNet ?? null)
  )
    throw changed()
  const runner = await tx.findOne(Runner, { where: { id: box.runnerId }, lock: { mode: 'pessimistic_read' } })
  if (!runner || !supportsProxy(runner) || (requiresExtendedOutbound(box) && !supportsExtendedOutbound(runner, box)))
    throw changed()
  await lockRegistration(tx, pin)
  await recordImport(tx, box, imported(box, box.runnerId, pin, operation, sequence, nativeId))
}
