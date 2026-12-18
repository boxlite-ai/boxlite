/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */
import { ConflictException, ForbiddenException, Injectable, NotFoundException } from '@nestjs/common'
import { randomUUID, timingSafeEqual } from 'node:crypto'
import { isDeepStrictEqual } from 'node:util'
import { DataSource, EntityManager } from 'typeorm'
import { Box } from '../entities/box.entity'
import { Checkpoint, CheckpointArchive } from '../entities/checkpoint.entity'
import { BoxCheckpointState } from '../entities/box-checkpoint-state.entity'
import { captureCommand, checkpointBinding } from './proxy-checkpoint'
import { BoxLastActivity } from '../entities/box-last-activity.entity'
import { BOX_MONOTONIC_UPDATED_AT_SQL } from '../utils/box-monotonic-updated-at'
import type { BoxStateCause } from '../events/box-state-updated.event'
import { Runner } from '../entities/runner.entity'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { BoxState } from '../enums/box-state.enum'
import { BoxRepository } from '../repositories/box.repository'
import { ProxyRouteClient } from '../runner-adapter/proxy-route'
import { isBoxCommerciallyAdmitted } from '../utils/box-admission.util'
import { ProxyCredentialCipher } from './proxy-credential-cipher'
import { ProxyExchange } from './proxy-exchange'
import { readyForProxy, supportsProxy } from '../utils/proxy-runner'
import { proxyName } from './proxy-registration.input'
import { proxyMaterial } from './proxy-route.service'
import type { ProxyPolicy } from '../runner-adapter/network-policy'

export type BootKey = {
  runner_id: string
  attempt_id: string
  registration_id: string
  registration_revision: string
  policy: { policy: ProxyPolicy; revision: string }
}
export type BootIntent = {
  key: BootKey
  generation: string
  phase: 'reserved' | 'armed' | 'prepared' | 'claimed' | 'opening' | 'retiring'
  deadline: string
  prepare?: string
  start?: string
  nativeId?: string
  epoch?: string
  claimed?: boolean
  restart?: boolean
  restore?: {
    operationId: string
    targetSequence: number
    targetBoxId: string
    mode: 'create'
    kind: 'disk'
    archive: CheckpointArchive
    platformEnv: Record<string, string>
  }
}
export type BootAuthorization = {
  operation: 'prepare' | 'start' | 'receipt' | 'retire' | 'release-gate'
  epoch?: string
  generation?: string
  box_id: string
  key: BootKey
  fingerprint?: string
  native_id?: string
}

type OwnerKey =
  | BootKey
  | (Omit<BootKey, 'registration_id' | 'registration_revision'> & {
      registration_id: null
      registration_revision: null
    })
export type Allocation = {
  key: OwnerKey
  generation: string
  epoch: string
  nativeId: string
  phase: 'running' | 'stopped'
  imported?: boolean
  migration?: import('./proxy-migration').Transfer
}

const conflict = () => new ConflictException('Proxy boot ownership or deadline changed')
const forbidden = () => new ForbiddenException('Proxy boot authorization denied')
const policyOf = (box: Box, udp: ProxyPolicy['udp']): ProxyPolicy => ({
  ...(udp === 'proxy' ? { udp } : {}),
  mode: box.outboundEnabled ? 'enabled' : 'disabled',
  allow_net: box.outboundAllowNet ?? [],
})

function sameRequest(expected?: string, actual?: string): boolean {
  return (
    !!expected &&
    typeof actual === 'string' &&
    /^[0-9a-f]{64}$/.test(actual) &&
    timingSafeEqual(Buffer.from(expected, 'hex'), Buffer.from(actual, 'hex'))
  )
}

async function lockBox(tx: EntityManager, boxId: string): Promise<Box> {
  await tx.query("SET LOCAL lock_timeout = '5s'")
  const box = await tx.findOne(Box, {
    where: { id: boxId },
    lock: { mode: 'pessimistic_write' },
    loadEagerRelations: false,
  })
  if (!box) throw conflict()
  return box
}

export async function authenticatedRunner(tx: EntityManager, token: string, runnerId: string, cleanup = false) {
  if (!token || !runnerId) throw forbidden()
  const runners = await tx.find(Runner, { where: { apiKey: token }, take: 2, lock: { mode: 'pessimistic_read' } })
  if (
    runners.length !== 1 ||
    runners[0].id !== runnerId ||
    !(cleanup ? supportsProxy(runners[0]) : readyForProxy(runners[0]))
  )
    throw forbidden()
  return runners[0]
}

async function writeState(tx: EntityManager, box: Box, state: BoxState) {
  const previous = { ...box }
  box.state = state
  const changes = box.enforceInvariants()
  box.assertValid()
  const update = await tx
    .createQueryBuilder()
    .update(Box)
    .set({ state, ...changes, updatedAt: () => BOX_MONOTONIC_UPDATED_AT_SQL })
    .where('id = :boxId', { boxId: box.id })
    .returning(['updatedAt'])
    .execute()
  box.updatedAt = update.raw[0].updatedAt
  await tx.upsert(BoxLastActivity, { boxId: box.id, lastActivityAt: box.updatedAt }, ['boxId'])
  return { box, previous }
}

export function validBootToken(token: unknown): token is string {
  return typeof token === 'string' && /^[a-zA-Z0-9_-]{1,128}(?![\s\S])/.test(token)
}

@Injectable()
export class ProxyBootStore {
  constructor(
    readonly db: DataSource,
    private readonly cipher: ProxyCredentialCipher,
    private readonly boxes: BoxRepository,
    readonly exchange: ProxyExchange,
  ) {}

  requireKeyring() {
    if (!this.cipher.keyIds.length) throw forbidden()
  }

  async verifyProbe(runnerId: string, token: string) {
    await this.db.transaction((tx) => authenticatedRunner(tx, token, runnerId))
  }

  // Runs inside the Box INSERT. An uncommitted Box cannot reach dispatch.
  async reserve(
    tx: EntityManager,
    box: Box,
    runner: Runner,
    selection: string | Checkpoint,
    preference?: ProxyPolicy['udp'],
  ) {
    if (
      !this.cipher.keyIds.length ||
      !box.runnerId ||
      runner.id !== box.runnerId ||
      !isBoxCommerciallyAdmitted(box) ||
      box.state !== BoxState.UNKNOWN ||
      box.desiredState !== BoxDesiredState.STARTED
    )
      throw conflict()
    await new ProxyRouteClient(runner, box.id, this.exchange).verify(tx)
    const [registration] =
      typeof selection === 'string'
        ? await tx.query(
            'SELECT id, current_revision FROM outbound_proxy_registration WHERE organization_id = $1 AND name = $2 FOR SHARE',
            [box.organizationId, proxyName(selection)],
          )
        : [await checkpointBinding(tx, selection, box)]
    if (!registration) throw new NotFoundException('Proxy registration not found')
    const udp = typeof selection === 'string' ? (preference ?? 'blocked') : selection.environment.outboundProxy?.udp
    if (!udp) throw conflict()
    const key: BootKey = {
      runner_id: runner.id,
      attempt_id: randomUUID(),
      registration_id: registration.id,
      registration_revision: String(registration.current_revision),
      policy: { policy: policyOf(box, udp), revision: randomUUID() },
    }
    let restore: BootIntent['restore']
    if (typeof selection !== 'string') {
      if (!selection.archive || !(await proxyMaterial(this.cipher, tx, box.organizationId, key))) throw conflict()
      restore = {
        operationId: key.attempt_id,
        targetSequence: 1,
        targetBoxId: box.id,
        mode: 'create',
        kind: 'disk',
        archive: selection.archive,
        platformEnv: {
          BOXLITE_BOX_ID: box.id,
          BOXLITE_ORGANIZATION_ID: box.organizationId,
          BOXLITE_REGION_ID: box.region,
        },
      }
    }
    await tx.query(
      `INSERT INTO outbound_proxy_reference
         (organization_id, box_id, kind, purpose, registration_id, revision, runner_id, attempt_id, intent, retry_at, udp)
       VALUES ($1, $2, 'pending', 'bootstrap', $3, $4, $5, $6,
          $7::jsonb || jsonb_build_object('deadline', statement_timestamp() + interval '30 seconds'),
          statement_timestamp() + interval '30 seconds', $8)`,
      [
        box.organizationId,
        box.id,
        registration.id,
        registration.current_revision,
        runner.id,
        key.attempt_id,
        { key, generation: randomUUID(), phase: 'reserved', restore },
        udp,
      ],
    )
  }

  async verifyCapture(boxId: string, runnerId: string, token: string, body: string, nativeId?: string) {
    this.requireKeyring()
    return this.db.transaction(async (tx) => {
      const box = await lockBox(tx, boxId)
      await authenticatedRunner(tx, token, runnerId)
      const state = await tx.findOneBy(BoxCheckpointState, { boxId })
      if (!state?.activeJobId || !box.pending || box.runnerId !== runnerId || !isBoxCommerciallyAdmitted(box))
        throw forbidden()
      const checkpoint = await tx.findOneBy(Checkpoint, {
        activeJobId: state.activeJobId,
        exportJobId: state.activeJobId,
        state: 'creating',
        organizationId: box.organizationId,
        sourceRunnerId: runnerId,
        sourceBoxId: boxId,
      })
      if (!checkpoint?.environment.outboundProxy) throw forbidden()
      const command = await captureCommand(tx, box, checkpoint)
      if (
        !command ||
        !isDeepStrictEqual(command, JSON.parse(body)) ||
        (nativeId && nativeId !== command.source.nativeId)
      )
        throw forbidden()
      return { native_id: command.source.nativeId }
    })
  }

  async hasReference(boxId: string): Promise<boolean> {
    return (await this.db.query('SELECT 1 FROM outbound_proxy_reference WHERE box_id = $1 LIMIT 1', [boxId])).length > 0
  }

  async boundProxies(boxes: Box[]): Promise<Map<string, { proxy: string; udp: 'blocked' | 'proxy' }>> {
    if (!boxes.length) return new Map()
    const rows: { box_id: string; organization_id: string; name: string; udp: 'blocked' | 'proxy' }[] =
      await this.db.query(
        `SELECT p.box_id, p.organization_id, p.udp, r.name
       FROM outbound_proxy_reference p JOIN outbound_proxy_registration r
         ON r.organization_id = p.organization_id AND r.id = p.registration_id
       WHERE p.box_id = ANY($1::varchar[]) AND p.kind = 'committed'`,
        [boxes.map((box) => box.id)],
      )
    const owners = new Map(boxes.map((box) => [box.id, box.organizationId]))
    return new Map(
      rows
        .filter((row) => owners.get(row.box_id) === row.organization_id)
        .map((row) => [row.box_id, { proxy: row.name, udp: row.udp }]),
    )
  }

  async pending(boxId: string): Promise<BootIntent | null> {
    const [pin] = await this.db.query(
      `SELECT purpose, kind, intent FROM outbound_proxy_reference WHERE box_id = $1
       ORDER BY (kind = 'pending') DESC LIMIT 1`,
      [boxId],
    )
    if (!pin) return null
    if (pin.kind !== 'pending' || pin.purpose !== 'bootstrap' || !pin.intent?.key) throw conflict()
    return pin.intent
  }

  // The current credential pin can change while the identity needed to stop
  // the guest remains the one from its original boot.
  private async allocation(tx: EntityManager, box: Box) {
    const rows = await tx.query(
      `SELECT runner_id, registration_id, revision, udp, runtime_epoch, kind, intent
       FROM outbound_proxy_reference WHERE box_id = $1 AND organization_id = $2 FOR UPDATE`,
      [box.id, box.organizationId],
    )
    const pin = rows.find((row) => row.kind === 'committed')
    const owner: Allocation = pin?.intent
    if (
      !owner?.key ||
      owner.migration ||
      owner.key.runner_id !== box.runnerId ||
      !validBootToken(owner.nativeId) ||
      pin.runner_id !== box.runnerId ||
      owner.epoch !== pin.runtime_epoch ||
      pin.kind !== 'committed' ||
      rows.some(
        (row) =>
          (row.kind !== 'retained' && row !== pin) ||
          row.runner_id !== box.runnerId ||
          row.runtime_epoch !== owner.epoch,
      )
    )
      throw conflict()
    return { owner, pin }
  }

  async restart(box: Box, runner: Runner, client: ProxyRouteClient): Promise<BootIntent> {
    return this.db.transaction(async (tx) => {
      const current = await lockBox(tx, box.id)
      if (
        !this.cipher.keyIds.length ||
        !current.pending ||
        current.state !== BoxState.STOPPED ||
        current.desiredState !== BoxDesiredState.STARTED ||
        current.runnerId !== runner.id ||
        !isBoxCommerciallyAdmitted(current)
      )
        throw conflict()
      const { pin, owner } = await this.allocation(tx, current)
      if (owner.phase !== 'stopped') throw conflict()
      await client.verify(tx)
      if (pin.udp === 'proxy' && !client.supportsUdp) throw conflict()
      const key: BootKey = {
        runner_id: runner.id,
        attempt_id: randomUUID(),
        registration_id: pin.registration_id,
        registration_revision: String(pin.revision),
        policy: { policy: policyOf(current, pin.udp), revision: randomUUID() },
      }
      const [reservation] = await tx.query(
        `INSERT INTO outbound_proxy_reference (organization_id, box_id, kind, purpose, registration_id, revision,
           runner_id, attempt_id, udp, intent, retry_at)
         VALUES ($1, $2, 'pending', 'bootstrap', $3, $4, $5, $6, $7,
           $8::jsonb || jsonb_build_object('deadline', statement_timestamp() + interval '30 seconds'),
           statement_timestamp() + interval '30 seconds') RETURNING intent`,
        [
          current.organizationId,
          box.id,
          pin.registration_id,
          pin.revision,
          runner.id,
          key.attempt_id,
          pin.udp,
          { key, generation: randomUUID(), phase: 'reserved', restart: true, nativeId: owner.nativeId },
        ],
      )
      return reservation.intent
    })
  }

  private async stopping(tx: EntityManager, boxId: string, runnerId: string) {
    const box = await lockBox(tx, boxId)
    const destroy = box.desiredState === BoxDesiredState.DESTROYED
    if (box.runnerId !== runnerId || !box.pending || (!destroy && box.desiredState !== BoxDesiredState.STOPPED))
      throw conflict()
    const { owner } = await this.allocation(tx, box)
    if (!destroy && (owner.phase !== 'running' || box.state !== BoxState.STARTED)) throw conflict()
    return { box, owner, destroy }
  }

  async stopTarget(boxId: string, runnerId: string, client: ProxyRouteClient) {
    return this.db.transaction(async (tx) => {
      const { owner } = await this.stopping(tx, boxId, runnerId)
      await client.verify(tx)
      return owner.key
    })
  }

  async stopped(boxId: string, key: OwnerKey, client: ProxyRouteClient, response: unknown, cause?: BoxStateCause) {
    const changed = await this.db.transaction(async (tx) => {
      const { box, owner, destroy } = await this.stopping(tx, boxId, key.runner_id)
      await client.verify(tx)
      const result = response as {
        box_id: string
        receipt: {
          key: BootKey
          outcome: string
          noSpawn?: boolean
          allocationClosed?: boolean
          nativeId: string
          epoch: string
          generation: string
        }
      }
      const proof = result?.receipt
      if (
        result?.box_id !== boxId ||
        proof?.outcome !== 'retired' ||
        !isDeepStrictEqual(owner.key, key) ||
        !isDeepStrictEqual(proof.key, key) ||
        proof.nativeId !== owner.nativeId ||
        (owner.imported
          ? !destroy || proof.noSpawn !== true || proof.epoch != null
          : proof.epoch !== owner.epoch || proof.generation !== owner.generation) ||
        (destroy ? proof.allocationClosed !== true : proof.allocationClosed !== undefined)
      )
        throw conflict()
      await tx.query("DELETE FROM outbound_proxy_reference WHERE box_id = $1 AND (kind = 'retained' OR $2)", [
        boxId,
        destroy,
      ])
      if (!destroy)
        await tx.query(
          `UPDATE outbound_proxy_reference SET intent = jsonb_set(intent, '{phase}', '"stopped"'::jsonb)
         WHERE box_id = $1 AND kind = 'committed'`,
          [boxId],
        )
      return writeState(tx, box, destroy ? BoxState.DESTROYED : BoxState.STOPPED)
    })
    await this.boxes.publishCommittedUpdate(changed.box, changed.previous, cause)
    return changed.box
  }

  private async locked<T>(
    boxId: string,
    key: BootKey,
    run: (tx: EntityManager, box: Box, intent: BootIntent) => Promise<T>,
    cleanup = false,
  ): Promise<T> {
    return this.db.transaction(async (tx) => {
      const box = await lockBox(tx, boxId)
      const [pin] = await tx.query(
        `SELECT intent, udp, registration_id, revision, runner_id, attempt_id, runtime_epoch,
           (intent->>'deadline')::timestamptz > clock_timestamp() AS timely
         FROM outbound_proxy_reference WHERE box_id = $1 AND organization_id = $2 AND kind = 'pending'
           AND purpose = 'bootstrap' FOR UPDATE`,
        [boxId, box.organizationId],
      )
      const intent: BootIntent = pin?.intent
      if (
        !intent ||
        !isDeepStrictEqual(intent.key, key) ||
        pin.runner_id !== key.runner_id ||
        pin.attempt_id !== key.attempt_id ||
        pin.registration_id !== key.registration_id ||
        String(pin.revision) !== key.registration_revision ||
        pin.runtime_epoch !== (intent.epoch ?? null)
      )
        throw conflict()
      if (
        !cleanup &&
        (!pin.timely ||
          intent.phase === 'retiring' ||
          !isBoxCommerciallyAdmitted(box) ||
          box.runnerId !== key.runner_id ||
          !box.pending ||
          box.desiredState !== BoxDesiredState.STARTED ||
          box.state !== (intent.restart ? BoxState.STOPPED : BoxState.UNKNOWN) ||
          !isDeepStrictEqual(policyOf(box, pin.udp), key.policy.policy))
      )
        throw conflict()
      return run(tx, box, intent)
    })
  }

  private async write(tx: EntityManager, boxId: string, intent: BootIntent) {
    const rows = await tx.query(
      `WITH changed AS (
        UPDATE outbound_proxy_reference SET intent = $3, runtime_epoch = $4
        WHERE box_id = $1 AND kind = 'pending' AND attempt_id = $2
          AND ($5 OR (intent->>'deadline')::timestamptz > clock_timestamp())
        RETURNING attempt_id
      ) SELECT * FROM changed`,
      [boxId, intent.key.attempt_id, intent, intent.epoch ?? null, intent.phase === 'retiring'],
    )
    if (rows.length !== 1) throw conflict()
  }

  async transition(
    boxId: string,
    key: BootKey,
    client: ProxyRouteClient,
    from: BootIntent['phase'],
    change: Partial<Pick<BootIntent, 'phase' | 'prepare' | 'start' | 'nativeId' | 'epoch'>>,
  ) {
    return this.locked(boxId, key, async (tx, _, intent) => {
      if (intent.phase !== from) throw conflict()
      await client.verify(tx)
      await this.write(tx, boxId, { ...intent, ...change })
    })
  }

  async authorize(
    runnerId: string,
    token: string,
    request: BootAuthorization,
    stage: 'poll' | 'grant' | 'complete' = 'grant',
  ) {
    const { key, operation, box_id: boxId } = request
    if (!token || !key || runnerId !== key.runner_id) throw forbidden()
    if (stage === 'grant' && operation !== 'retire') this.requireKeyring()
    if (operation === 'retire' && !(await this.hasPendingBoot(boxId))) {
      return this.db.transaction(async (tx) => {
        const { owner, destroy } = await this.stopping(tx, boxId, runnerId)
        await authenticatedRunner(tx, token, runnerId, true)
        if (
          !isDeepStrictEqual(key, owner.key) ||
          (stage === 'grant' && owner.nativeId !== request.native_id && (!destroy || request.native_id))
        )
          throw forbidden()
        return {
          runner_id: runnerId,
          native_id: owner.nativeId,
          start_claimed: !owner.imported,
          epoch: owner.imported ? undefined : owner.epoch,
          preserve_allocation: !destroy,
          route: undefined,
        }
      })
    }
    return this.locked(
      boxId,
      key,
      async (tx, box, intent) => {
        await authenticatedRunner(tx, token, runnerId, operation === 'retire')
        let route
        switch (operation) {
          case 'prepare':
            if (intent.phase !== 'armed' || !sameRequest(intent.prepare, request.fingerprint)) throw forbidden()
            break
          case 'start': {
            if (
              intent.phase !== (stage === 'complete' ? 'claimed' : 'prepared') ||
              !sameRequest(intent.start, request.fingerprint) ||
              !validBootToken(intent.nativeId) ||
              (stage === 'grant' && request.native_id !== intent.nativeId)
            )
              throw forbidden()
            if (stage !== 'grant') break
            const material = await proxyMaterial(this.cipher, tx, box.organizationId, key)
            if (!material) throw forbidden()
            route = {
              scheme: material.scheme,
              host: material.host,
              port: material.port,
              credential: material.credential,
            }
            intent.claimed = true
            intent.nativeId = request.native_id
            intent.phase = 'claimed'
            await this.write(tx, boxId, intent)
            break
          }
          case 'receipt':
            if (!intent.claimed || (stage === 'grant' && intent.nativeId !== request.native_id)) throw forbidden()
            break
          case 'release-gate':
            if (
              intent.phase !== 'opening' ||
              !intent.claimed ||
              intent.epoch !== request.epoch ||
              intent.generation !== request.generation ||
              (stage === 'grant' && intent.nativeId !== request.native_id)
            )
              throw forbidden()
            break
          case 'retire':
            if (intent.phase !== 'retiring') throw forbidden()
            break
          default:
            throw forbidden()
        }
        return {
          runner_id: runnerId,
          native_id: intent.nativeId,
          start_claimed: !!intent.claimed,
          epoch: intent.epoch,
          ...(operation === 'retire' && intent.restart ? { preserve_allocation: true } : {}),
          ...(route ? { route } : {}),
        }
      },
      operation === 'retire',
    )
  }

  async hasPendingBoot(boxId: string): Promise<boolean> {
    const rows = await this.db.query(
      "SELECT 1 FROM outbound_proxy_reference WHERE box_id = $1 AND kind = 'pending' AND purpose = 'bootstrap'",
      [boxId],
    )
    return rows.length > 0
  }

  async finish(boxId: string, key: BootKey, client: ProxyRouteClient, evidence: unknown, cause?: BoxStateCause) {
    const changed = await this.locked(boxId, key, async (tx, box, intent) => {
      await client.verify(tx)
      if (
        !this.cipher.keyIds.length ||
        intent.phase !== 'opening' ||
        !intent.claimed ||
        !intent.nativeId ||
        !intent.epoch
      )
        throw conflict()
      const result = evidence as {
        box_id: string
        native_id: string
        receipt: {
          boot: unknown
          generation: string
          closed: boolean
          sealed: boolean
          outbound: unknown
        }
      }
      const receipt = result?.receipt
      const { generation, epoch } = intent
      const binding = { registration_id: key.registration_id, registration_revision: key.registration_revision, epoch }
      if (
        result?.box_id !== boxId ||
        result.native_id !== intent.nativeId ||
        receipt?.generation !== generation ||
        receipt.closed !== false ||
        receipt.sealed !== false ||
        !isDeepStrictEqual(receipt.boot, { key, generation, epoch, outcome: 'confirmed' }) ||
        !isDeepStrictEqual(receipt.outbound, { snapshot: key.policy, binding })
      )
        throw conflict()
      const state = await writeState(tx, box, BoxState.STARTED)
      const allocation: Allocation = { key, generation, epoch, nativeId: intent.nativeId, phase: 'running' }
      if (intent.restart) {
        const deleted = await tx.query(
          `WITH old AS (DELETE FROM outbound_proxy_reference WHERE box_id = $1 AND kind = 'committed'
            AND runner_id = $2 AND registration_id = $3 AND revision = $4 AND runtime_epoch <> $5
            AND intent->>'phase' = 'stopped' AND intent->>'nativeId' = $6 RETURNING box_id)
           SELECT * FROM old`,
          [boxId, key.runner_id, key.registration_id, key.registration_revision, epoch, intent.nativeId],
        )
        if (!deleted.length) throw conflict()
      }
      // Recheck the primary clock after every potentially blocking write.
      const confirmed = await tx.query(
        `WITH changed AS (
           UPDATE outbound_proxy_reference SET kind = 'committed', intent = $3, retry_at = NULL
           WHERE box_id = $1 AND kind = 'pending' AND attempt_id = $2 AND
             (intent->>'deadline')::timestamptz > clock_timestamp()
           RETURNING box_id
         ) SELECT * FROM changed`,
        [boxId, key.attempt_id, allocation],
      )
      if (!confirmed.length) throw conflict()
      return state
    })
    await this.boxes.publishCommittedUpdate(changed.box, changed.previous, cause)
    return changed.box
  }

  async expired(): Promise<{ boxId: string; intent: BootIntent }[]> {
    return this.db.query(
      `WITH due AS (
        SELECT box_id FROM outbound_proxy_reference
        WHERE kind = 'pending' AND purpose = 'bootstrap' AND retry_at <= now()
          AND (intent->>'deadline')::timestamptz <= clock_timestamp()
        ORDER BY retry_at, box_id LIMIT 8 FOR UPDATE SKIP LOCKED
      ), retiring AS (
        UPDATE outbound_proxy_reference p SET intent = jsonb_set(intent, '{phase}', '"retiring"'::jsonb),
          retry_at = clock_timestamp() + interval '30 seconds'
        FROM due WHERE p.box_id = due.box_id AND p.kind = 'pending'
        RETURNING p.box_id AS "boxId", p.intent
      ) SELECT * FROM retiring`,
    )
  }

  async retirementClient(boxId: string, key: BootKey) {
    return this.locked(
      boxId,
      key,
      async (tx, _, intent) => {
        if (intent.phase !== 'retiring') throw conflict()
        const runner = await tx.findOneBy(Runner, { id: key.runner_id })
        if (!runner) throw conflict()
        return new ProxyRouteClient(runner, boxId, this.exchange, true)
      },
      true,
    )
  }

  async retired(boxId: string, key: BootKey, client: ProxyRouteClient, response: unknown) {
    const changed = await this.locked(
      boxId,
      key,
      async (tx, box, intent) => {
        await client.verify(tx)
        const result = response as {
          box_id: string
          receipt: {
            key: BootKey
            outcome: string
            allocationClosed: boolean
            nativeId?: string
            noSpawn?: boolean
            epoch: string | null
            generation?: string
          }
        }
        const proof = result?.receipt
        if (
          intent.phase !== 'retiring' ||
          result?.box_id !== boxId ||
          proof?.outcome !== 'retired' ||
          !isDeepStrictEqual(proof.key, key) ||
          (intent.restart ? proof.allocationClosed !== undefined : proof.allocationClosed !== true) ||
          (intent.nativeId && proof.nativeId !== intent.nativeId) ||
          (intent.epoch && proof.epoch !== intent.epoch) ||
          (proof.epoch === null
            ? proof.noSpawn !== true
            : !intent.claimed || !validBootToken(proof.epoch) || proof.generation !== intent.generation)
        )
          throw conflict()
        // Never leave an ordinary UNKNOWN Box eligible for a second dispatch.
        // A successor assignment owns its own state.
        if (box.runnerId !== key.runner_id || box.state !== (intent.restart ? BoxState.STOPPED : BoxState.UNKNOWN))
          throw conflict()
        const previous = { ...box }
        box.state = BoxState.ERROR
        box.errorReason = 'Proxy startup timed out'
        box.recoverable = false
        const update = await tx
          .createQueryBuilder()
          .update(Box)
          .set({
            state: box.state,
            errorReason: box.errorReason,
            recoverable: false,
            ...box.enforceInvariants(),
            updatedAt: () => BOX_MONOTONIC_UPDATED_AT_SQL,
          })
          .where('id = :boxId', { boxId })
          .returning(['updatedAt'])
          .execute()
        box.updatedAt = update.raw[0].updatedAt
        await tx.upsert(BoxLastActivity, { boxId, lastActivityAt: box.updatedAt }, ['boxId'])
        await tx.query(
          "DELETE FROM outbound_proxy_reference WHERE box_id = $1 AND kind = 'pending' AND attempt_id = $2",
          [boxId, key.attempt_id],
        )
        return { box, previous }
      },
      true,
    )
    await this.boxes.publishCommittedUpdate(changed.box, changed.previous)
  }
}
