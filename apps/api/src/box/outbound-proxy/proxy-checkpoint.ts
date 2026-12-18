// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { ConflictException } from '@nestjs/common'
import { isDeepStrictEqual } from 'node:util'
import type { EntityManager } from 'typeorm'
import type { Box } from '../entities/box.entity'
import type { Checkpoint, CheckpointProxy } from '../entities/checkpoint.entity'
import { BoxState } from '../enums/box-state.enum'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import type { Allocation } from './proxy-boot.store'

const invalid = () => new ConflictException('Checkpoint proxy ownership or revision unavailable')

async function lockVersion(tx: EntityManager, pin: CheckpointProxy) {
  if (!Number.isSafeInteger(pin.revision) || pin.revision < 1 || (pin.udp !== 'blocked' && pin.udp !== 'proxy'))
    throw invalid()
  const [version] = await tx.query(
    `SELECT r.id, v.revision AS current_revision FROM outbound_proxy_registration r
     JOIN outbound_proxy_revision v ON v.organization_id = r.organization_id AND v.registration_id = r.id
     WHERE r.organization_id = $1 AND r.id = $2 AND v.revision = $3 FOR SHARE OF r, v`,
    [pin.organizationId, pin.registrationId, pin.revision],
  )
  if (!version) throw invalid()
  return version
}

export async function checkpointBinding(tx: EntityManager, checkpoint: Checkpoint, box: Box) {
  const { archive, environment, organizationId } = checkpoint
  const pin = environment.outboundProxy
  if (
    !pin ||
    pin.organizationId !== organizationId ||
    organizationId !== box.organizationId ||
    checkpoint.state !== 'ready' ||
    checkpoint.kind !== 'disk' ||
    !archive ||
    (archive.kind ?? 'disk') !== 'disk' ||
    archive.checkpointId !== checkpoint.id ||
    archive.sourceBoxId !== checkpoint.sourceBoxId ||
    archive.exportJobId !== checkpoint.exportJobId ||
    archive.arcPath !== checkpoint.arcPath ||
    archive.sourceBoxId === box.id ||
    environment.outboundEnabled !== box.outboundEnabled ||
    !isDeepStrictEqual(environment.outboundAllowNet, box.outboundAllowNet)
  )
    throw invalid()
  return lockVersion(tx, pin)
}

// The caller holds the Box lock. The current registration may differ from
// the boot key after a live switch. Only use that key to identify the disk.
export async function captureCommand(tx: EntityManager, box: Box, checkpoint: Checkpoint) {
  const rows = await tx.query(
    `SELECT runner_id, registration_id, revision, udp, runtime_epoch, kind, intent
       FROM outbound_proxy_reference WHERE box_id = $1 AND organization_id = $2 FOR UPDATE`,
    [box.id, box.organizationId],
  )
  if (!rows.length) return null
  const [row] = rows
  const owner: Allocation = row.intent
  if (
    rows.length !== 1 ||
    row.kind !== 'committed' ||
    owner?.phase !== 'stopped' ||
    owner.migration ||
    owner.imported ||
    !owner.nativeId ||
    !owner.key?.attempt_id ||
    !owner.epoch ||
    owner.epoch !== row.runtime_epoch ||
    owner.key.runner_id !== row.runner_id ||
    box.runnerId !== row.runner_id ||
    box.state !== BoxState.STOPPED ||
    box.desiredState !== BoxDesiredState.STOPPED ||
    box.volumes?.length ||
    box.secrets?.length ||
    checkpoint.kind !== 'disk' ||
    checkpoint.environment.outboundEnabled !== box.outboundEnabled ||
    !isDeepStrictEqual(checkpoint.environment.outboundAllowNet, box.outboundAllowNet)
  )
    throw invalid()
  const pin: CheckpointProxy = {
    organizationId: box.organizationId,
    registrationId: row.registration_id,
    revision: row.revision,
    udp: row.udp,
  }
  const previous = checkpoint.environment.outboundProxy
  if (previous && !isDeepStrictEqual(previous, pin)) throw invalid()
  await lockVersion(tx, pin)
  checkpoint.environment.outboundProxy = pin
  return {
    reference: {
      checkpointId: checkpoint.id,
      exportJobId: checkpoint.exportJobId,
      sourceBoxId: box.id,
      arcPath: checkpoint.arcPath,
      kind: checkpoint.kind,
    },
    source: {
      boxId: box.id,
      runnerId: row.runner_id,
      nativeId: owner.nativeId,
      attemptId: owner.key.attempt_id,
      epoch: owner.epoch,
    },
  }
}
