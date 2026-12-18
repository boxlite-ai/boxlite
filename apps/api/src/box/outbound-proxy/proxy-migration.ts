// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { ConflictException, Injectable } from '@nestjs/common'
import { randomBytes, randomUUID } from 'node:crypto'
import { isDeepStrictEqual } from 'node:util'
import { EntityManager } from 'typeorm'
import { Box } from '../entities/box.entity'
import { BoxMigration } from '../entities/box-migration.entity'
import { CheckpointArchive } from '../entities/checkpoint.entity'
import { Runner } from '../entities/runner.entity'
import { BoxMigrationState as State } from '../enums/box-migration-state.enum'
import { JobType } from '../enums/job-type.enum'
import { ProxyRouteClient } from '../runner-adapter/proxy-route'
import { BoxMigrationJobReceiver } from '../services/box-migration-job-receiver.service'
import { validateArchive } from '../services/checkpoint-job-receiver.service'
import { readyForProxy, supportsProxy } from '../utils/proxy-runner'
import { Allocation, authenticatedRunner, BootKey, ProxyBootStore, validBootToken } from './proxy-boot.store'
import type { ProxyWork } from './proxy-exchange'

// The migration row drives the same five jobs as a direct Box. The committed
// pin holds the immutable disk identity across lost replies and API restarts.
export type Transfer = {
  source: Allocation
  reference: Pick<CheckpointArchive, 'checkpointId' | 'exportJobId' | 'sourceBoxId' | 'arcPath'> & { kind: 'disk' }
  nonce: string
  archive?: CheckpointArchive
  target?: BootKey
}

const conflict = () => new ConflictException('Proxy migration ownership changed')
const lock = { lock: { mode: 'pessimistic_write' as const }, loadEagerRelations: false }

async function locked(tx: EntityManager, boxId: string) {
  const box = await tx.findOneOrFail(Box, { where: { id: boxId }, ...lock })
  const row = await tx.findOneOrFail(BoxMigration, { where: { boxId }, ...lock })
  const pins = await tx.query(
    `SELECT kind, udp, registration_id, revision, runner_id, runtime_epoch, intent FROM outbound_proxy_reference
     WHERE box_id=$1 AND organization_id=$2 FOR UPDATE`,
    [boxId, box.organizationId],
  )
  const [pin] = pins
  const owner: Allocation = pin?.intent
  if (
    pins.length !== 1 ||
    pin.kind !== 'committed' ||
    owner?.phase !== 'stopped' ||
    !owner.key?.attempt_id ||
    !validBootToken(owner.nativeId) ||
    !owner.epoch ||
    pin.runtime_epoch !== owner.epoch ||
    owner.key.runner_id !== box.runnerId ||
    pin.runner_id !== box.runnerId
  )
    throw conflict()
  return {
    box,
    row,
    owner,
    udp: pin.udp as 'proxy' | 'blocked',
    registrationId: pin.registration_id as string,
    revision: String(pin.revision),
  }
}

type Locked = Awaited<ReturnType<typeof locked>>

async function saveOwner(tx: EntityManager, boxId: string, owner: Allocation) {
  await tx.query(
    `UPDATE outbound_proxy_reference SET runner_id=$2, intent=$3, attempt_id=CASE WHEN runner_id<>$2 THEN $4 ELSE attempt_id END
    WHERE box_id=$1 AND kind='committed'`,
    [boxId, owner.key.runner_id, owner, owner.key.attempt_id],
  )
}

function command({ box, row, owner, registrationId, revision }: Locked, type: JobType, runnerId: string) {
  const move = owner.migration
  if (!move || move.reference.sourceBoxId !== box.id || row.arcPath !== move.reference.arcPath) throw conflict()
  const { reference, source, target, archive } = move
  const base = { type, reference }
  const fromSource = runnerId === source.key.runner_id
  const toTarget = runnerId === target?.runner_id && !fromSource
  const original =
    box.runnerId === source.key.runner_id &&
    source.nativeId === owner.nativeId &&
    owner.key.attempt_id === source.key.attempt_id
  switch (type) {
    case JobType.EXPORT_BOX:
      if (!original || !fromSource || row.state !== State.PENDING_EXPORT || !row.isUndisturbedBy(box)) throw conflict()
      return {
        ...base,
        source: {
          boxId: box.id,
          runnerId,
          nativeId: source.nativeId,
          attemptId: source.key.attempt_id,
          epoch: source.epoch,
        },
      }
    case JobType.IMPORT_BOX:
      if (
        !original ||
        !toTarget ||
        !archive ||
        !target ||
        row.runnerId !== runnerId ||
        row.state !== State.PENDING_IMPORT ||
        !row.isUndisturbedBy(box) ||
        target.registration_id !== registrationId ||
        target.registration_revision !== revision
      )
        throw conflict()
      return {
        ...base,
        restore: {
          operationId: reference.checkpointId,
          targetSequence: 1,
          targetBoxId: box.id,
          mode: 'migrate',
          kind: 'disk',
          archive,
          platformEnv: {
            BOXLITE_BOX_ID: box.id,
            BOXLITE_ORGANIZATION_ID: box.organizationId,
            BOXLITE_REGION_ID: box.region,
          },
        },
      }
    case JobType.ROLLBACK_IMPORT_BOX:
      if (!original || !toTarget || row.runnerId !== runnerId || row.state !== State.PENDING_ROLLBACK) throw conflict()
      return { ...base, key: target }
    case JobType.ROLLBACK_EXPORT_BOX:
      if (!original || !fromSource || row.runnerId || row.state !== State.PENDING_ROLLBACK) throw conflict()
      return base
    case JobType.DISCARD_EXPORTED_BOX:
      if (
        !fromSource ||
        row.runnerId !== runnerId ||
        box.runnerId !== target?.runner_id ||
        row.state !== State.PENDING_DISCARD_EXPORTED
      )
        throw conflict()
      return { ...base, key: source.key }
    default:
      throw conflict()
  }
}

function transfersDisk(type: JobType) {
  return type === JobType.EXPORT_BOX || type === JobType.IMPORT_BOX
}

export function verifyMigration(
  store: ProxyBootStore,
  work: ProxyWork,
  token: string,
  stage: string,
  nativeId?: string,
) {
  return store.db.transaction(async (tx) => {
    const current = await locked(tx, work.box_id)
    const request = JSON.parse(work.body)
    if (stage === 'grant' && transfersDisk(request.type)) store.requireKeyring()
    const move = current.owner.migration
    if (
      !move ||
      !isDeepStrictEqual(request, command(current, request.type, work.runner_id)) ||
      work.nonce !== move.nonce
    )
      throw conflict()
    await authenticatedRunner(tx, token, work.runner_id, request.type !== JobType.IMPORT_BOX)
    const source = move.source
    if (request.type === JobType.EXPORT_BOX || request.type === JobType.DISCARD_EXPORTED_BOX) {
      if (
        stage === 'grant' &&
        nativeId !== source.nativeId &&
        !(request.type === JobType.DISCARD_EXPORTED_BOX && !nativeId)
      )
        throw conflict()
      return {
        native_id: source.nativeId,
        start_claimed: !source.imported,
        epoch: source.imported ? undefined : source.epoch,
      }
    }
    return { start_claimed: false, native_id: nativeId }
  })
}

@Injectable()
export class ProxyMigration {
  constructor(
    private readonly store: ProxyBootStore,
    private readonly receiver: BoxMigrationJobReceiver,
  ) {}

  handles(boxId: string) {
    return this.store.hasReference(boxId)
  }

  // A start or destroy must be able to cancel the transfer even when the
  // scheduler has no available target or its live probe never answers.
  async cancelIfTouched(migration: BoxMigration) {
    await this.store.db.transaction(async (tx) => {
      const { row, box } = await locked(tx, migration.boxId)
      if (row.state === migration.state && (!row.isUndisturbedBy(box) || box.pending))
        await tx.update(BoxMigration, { boxId: box.id }, { state: State.PENDING_ROLLBACK })
    })
  }

  async submit(migration: BoxMigration, type: JobType, runnerId: string, path?: string) {
    const { boxId } = migration
    if (transfersDisk(type)) this.store.requireKeyring()
    const { db, exchange } = this.store
    const runner = await db.getRepository(Runner).findOneByOrFail({ id: runnerId })
    const importing = type === JobType.IMPORT_BOX
    const client = new ProxyRouteClient(runner, boxId, exchange)
    if (importing && readyForProxy(runner)) {
      await client.checkSupport(['migration', 'start', 'receipt', 'retire', 'release-gate', 'restart-volumes'])
    }
    const prepare = await db.transaction(async (tx) => {
      const current = await locked(tx, boxId)
      const { box, row, owner, registrationId, revision } = current
      if (row.state !== migration.state || row.arcPath !== migration.arcPath || row.runnerId !== migration.runnerId)
        return
      if (transfersDisk(type) && (!row.isUndisturbedBy(box) || box.pending)) {
        await tx.update(BoxMigration, { boxId }, { state: State.PENDING_ROLLBACK })
        return
      }
      if (importing && (!readyForProxy(runner) || (current.udp === 'proxy' && !client.supportsUdp))) {
        // Only a previously assigned target can hold a copy that needs rollback.
        if (row.runnerId) await tx.update(BoxMigration, { boxId }, { state: State.PENDING_ROLLBACK })
        return
      }
      await authenticatedRunner(tx, runner.apiKey, runnerId, !importing)
      if (type === JobType.EXPORT_BOX && !owner.migration) {
        if (!path || box.volumes?.length || box.secrets?.length || !runner.draining) throw conflict()
        const id = randomUUID()
        row.arcPath = path.replace(/\.boxlite$/, '.' + id + '.boxlite')
        owner.migration = {
          source: { ...owner },
          nonce: randomBytes(32).toString('base64url'),
          reference: {
            checkpointId: id,
            exportJobId: randomUUID(),
            arcPath: row.arcPath,
            sourceBoxId: boxId,
            kind: 'disk',
          },
        }
        await tx.update(BoxMigration, { boxId }, { arcPath: row.arcPath })
        await saveOwner(tx, boxId, owner)
      }
      const move = owner.migration
      if (!move) throw conflict()
      if (importing && !move.target) {
        row.runnerId = runnerId
        move.target = {
          runner_id: runnerId,
          attempt_id: move.reference.checkpointId,
          registration_id: registrationId,
          registration_revision: revision,
          policy: {
            revision: randomUUID(),
            policy: {
              ...(current.udp === 'proxy' ? { udp: current.udp } : {}),
              mode: box.outboundEnabled ? 'enabled' : 'disabled',
              allow_net: box.outboundAllowNet ?? [],
            },
          },
        }
        await tx.update(BoxMigration, { boxId }, { runnerId })
        await saveOwner(tx, boxId, owner)
      }
      return { body: command(current, type, runnerId), nonce: move.nonce }
    })
    if (!prepare) return
    const result = await exchange.request(runner, boxId, 'migration', prepare.body, prepare.nonce)
    const moved = await db.transaction(async (tx) => {
      const current = await locked(tx, boxId)
      const { row, owner, box } = current
      const move = owner.migration
      if (!move || move.nonce !== prepare.nonce || row.state !== migration.state) return
      const peer = await tx.findOneOrFail(Runner, { where: { id: runnerId }, lock: { mode: 'pessimistic_read' } })
      const accepted = peer.apiKey === runner.apiKey && result?.box_id === boxId
      if (
        transfersDisk(type) &&
        (!accepted ||
          !row.isUndisturbedBy(box) ||
          box.pending ||
          (importing ? !readyForProxy(peer) : !peer.draining || !supportsProxy(peer)))
      ) {
        await tx.update(BoxMigration, { boxId }, { state: State.PENDING_ROLLBACK })
        return
      }
      if (!accepted || !supportsProxy(peer) || !isDeepStrictEqual(command(current, type, runnerId), prepare.body))
        throw conflict()
      if (type === JobType.EXPORT_BOX) {
        const archive = validateArchive(result.receipt, { ...move.reference, id: move.reference.checkpointId })
        if (!archive || result.native_id !== owner.nativeId) throw conflict()
        move.archive = archive
        await saveOwner(tx, boxId, owner)
        await tx.update(BoxMigration, { boxId }, { state: State.PENDING_IMPORT })
      } else if (importing) {
        if (!validBootToken(result.native_id) || !move.target) throw conflict()
        await saveOwner(tx, boxId, { ...owner, key: move.target, nativeId: result.native_id, imported: true })
        return this.receiver.commitImport(tx, box, runnerId)
      } else {
        if (type !== JobType.ROLLBACK_EXPORT_BOX) {
          const proof = result.receipt
          const discard = type === JobType.DISCARD_EXPORTED_BOX
          if (
            proof?.outcome !== 'retired' ||
            proof.allocationClosed !== true ||
            !isDeepStrictEqual(proof.key, discard ? move.source.key : move.target) ||
            (discard && proof.nativeId !== move.source.nativeId) ||
            (discard && !move.source.imported
              ? proof.epoch !== move.source.epoch || proof.generation !== move.source.generation
              : proof.noSpawn !== true || proof.epoch != null)
          )
            throw conflict()
          if (!discard) {
            await tx.update(BoxMigration, { boxId }, { runnerId: null })
            return
          }
        }
        delete owner.migration
        await saveOwner(tx, boxId, owner)
        if (type === JobType.ROLLBACK_EXPORT_BOX) await tx.delete(BoxMigration, { boxId })
        else await tx.update(BoxMigration, { boxId }, { state: State.COMPLETED, arcPath: '', runnerId: null })
      }
    })
    if (moved) await this.receiver.invalidateMoved(moved)
  }
}
