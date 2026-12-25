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
import { Allocation, changed } from './proxy-proof'

// Called under the existing Box lock. Never publish a half-installed binding
// in the export or infer a direct route from a malformed preview reference.
export async function stoppedBinding(tx: EntityManager, box: Box): Promise<CheckpointProxy | undefined> {
  const rows = await tx.query(
    `SELECT kind,registration_id,revision,runner_id,udp,runtime_epoch,attempt_id,intent
    FROM outbound_proxy_reference WHERE box_id=$1 FOR UPDATE`,
    [box.id],
  )
  if (!rows.length) return undefined
  const [pin] = rows
  const owner: Allocation = pin.intent
  const binding = owner?.key?.binding
  if (
    rows.length !== 1 ||
    pin.kind !== 'committed' ||
    owner?.phase !== 'stopped' ||
    !binding ||
    !isBoxCommerciallyAdmitted(box) ||
    box.state !== BoxState.STOPPED ||
    owner.key.organization !== box.organizationId ||
    owner.key.runner !== box.runnerId ||
    pin.runner_id !== box.runnerId ||
    pin.attempt_id !== owner.key.attempt ||
    pin.runtime_epoch !== owner.key.gate.epoch ||
    binding.epoch !== pin.runtime_epoch ||
    pin.registration_id !== binding.registration_id ||
    String(pin.revision) !== binding.registration_revision ||
    pin.udp !== owner.key.udp
  )
    throw changed()
  return {
    organizationId: box.organizationId,
    registrationId: pin.registration_id,
    revision: pin.revision,
    udp: pin.udp,
  }
}

async function lockVersion(tx: EntityManager, pin: CheckpointProxy) {
  if (!Number.isSafeInteger(pin.revision) || pin.revision < 1 || !['blocked', 'proxy'].includes(pin.udp))
    throw changed()
  const [version] = await tx.query(
    `SELECT 1 FROM outbound_proxy_registration r JOIN outbound_proxy_revision v
    ON r.organization_id=v.organization_id AND r.id=v.registration_id
    WHERE r.organization_id=$1 AND r.id=$2 AND v.revision=$3 FOR SHARE OF r,v`,
    [pin.organizationId, pin.registrationId, pin.revision],
  )
  if (!version) throw changed()
}

export async function captureBinding(tx: EntityManager, box: Box, runner: Runner, checkpoint: Checkpoint) {
  const pin = await stoppedBinding(tx, box)
  if (!pin) return
  if (checkpoint.kind !== 'disk' || runner.id !== box.runnerId || !readyForProxy(runner)) throw changed()
  await lockVersion(tx, pin)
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
      binding: { registration_id: pin.registrationId, registration_revision: String(pin.revision), epoch: operation },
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
  await tx.query(
    `UPDATE outbound_proxy_reference SET runner_id=$2,attempt_id=$3,runtime_epoch=$3,intent=$4
     WHERE box_id=$1 AND kind='committed'`,
    [box.id, runner.id, m.operationId, allocation],
  )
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
  await lockVersion(tx, pin)
  const owner = imported(box, box.runnerId, pin, operation, sequence, nativeId)
  await tx.query(
    `INSERT INTO outbound_proxy_reference
    (organization_id,box_id,kind,registration_id,revision,runner_id,runtime_epoch,attempt_id,purpose,udp,intent)
    VALUES ($1,$2,'committed',$3,$4,$5,$6,$6,'bootstrap',$7,$8)`,
    [box.organizationId, box.id, pin.registrationId, pin.revision, box.runnerId, operation, pin.udp, owner],
  )
}
