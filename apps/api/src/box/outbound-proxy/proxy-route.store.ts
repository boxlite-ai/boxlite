import { ConflictException, NotFoundException } from '@nestjs/common'
import { randomUUID } from 'node:crypto'
import { isDeepStrictEqual } from 'node:util'
import { DataSource, EntityManager } from 'typeorm'
import { Box } from '../entities/box.entity'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { BoxState } from '../enums/box-state.enum'
import { OutboundPolicy } from '../runner-adapter/network-policy'
import { isBoxCommerciallyAdmitted } from '../utils/box-admission.util'
import { BOX_MONOTONIC_UPDATED_AT_SQL } from '../utils/box-monotonic-updated-at'
import { proxyName } from './proxy-registration.input'
import type { Allocation } from './proxy-boot.store'

type Pin = { registration_id: string; revision: number }
export type Rotation = Pin & { box_id: string; organization_id: string; name: string; attempt_id: string }
export type Binding = { registration_id: string; registration_revision: string; epoch: string }
type Route = { snapshot: { policy: OutboundPolicy; revision: string }; binding: Binding | null }
type Assignment = { organizationId: string; boxId: string; runnerId: string; epoch: string }
type Update = { attempt_id: string; reserved_at_ms: number; predecessor: Route; candidate: Route }
type Reference = Pin & {
  kind: string
  runner_id: string
  runtime_epoch: string
  udp: string
  intent?: object
  attempt_id: string
}
export type RouteAttempt = Assignment & { update: Update }
type VerifyOwner = (tx: EntityManager, box: Box, attempt: RouteAttempt) => Promise<void>
export type AppliedRoute = RouteObservation & {
  last_applied: Update | null
  drained_attempt?: string | null
  retired_attempt?: string | null
}
export type RouteChange = { proxy: string | null } | OutboundPolicy

// The caller authenticates a specific process and checks operator access. Only
// a read-only observation is allowed here. Delivery follows a separate commit.
export type RouteObservation = {
  owner?: Allocation
  runner_id: string
  epoch: string
  durable: Route
  installed: Route | null
  ordinary_pending: boolean
  pending_attempt: string | null
  unbind_settlement: string | null
}

const conflict = () => new ConflictException('Proxy assignment or outbound policy changed')
const token = (value: unknown) => typeof value === 'string' && /^[a-zA-Z0-9_-]{1,128}(?![\s\S])/.test(value)

function binding(pin: Pin | undefined, epoch: string): Binding | null {
  return pin ? { registration_id: pin.registration_id, registration_revision: String(pin.revision), epoch } : null
}

function requireApplied(attempt: RouteAttempt, receipt: AppliedRoute, settlement: string | null) {
  const { update } = attempt
  if (
    receipt.runner_id !== attempt.runnerId ||
    receipt.epoch !== attempt.epoch ||
    receipt.pending_attempt !== null ||
    receipt.ordinary_pending !== false ||
    receipt.unbind_settlement !== settlement ||
    !isDeepStrictEqual(receipt.last_applied, update) ||
    !isDeepStrictEqual(receipt.durable, update.candidate) ||
    !isDeepStrictEqual(receipt.installed, update.candidate)
  )
    throw conflict()
}

async function lockRunningBox(tx: EntityManager, owner: Assignment): Promise<Box> {
  await tx.query("SET LOCAL lock_timeout = '5s'")
  const box = await tx.findOne(Box, {
    where: { id: owner.boxId, organizationId: owner.organizationId },
    lock: { mode: 'pessimistic_write' },
    loadEagerRelations: false,
  })
  if (!box) throw new NotFoundException('Box not found')
  if (
    !isBoxCommerciallyAdmitted(box) ||
    box.pending ||
    box.state !== BoxState.STARTED ||
    box.desiredState !== BoxDesiredState.STARTED ||
    !box.runnerId ||
    box.runnerId !== owner.runnerId ||
    !token(owner.epoch)
  )
    throw conflict()
  return box
}

async function currentVersion(tx: EntityManager, organizationId: string, name: string): Promise<Pin> {
  const [row] = await tx.query(
    `SELECT id AS registration_id, current_revision AS revision FROM outbound_proxy_registration
     WHERE organization_id = $1 AND name = $2 FOR UPDATE`,
    [organizationId, proxyName(name)],
  )
  if (!row) throw new NotFoundException('Proxy registration not found')
  return row
}

function predecessor(box: Box, epoch: string, pin: Reference | undefined, proof: RouteObservation): Route {
  const revision = proof?.durable?.snapshot?.revision
  if (
    !token(revision) ||
    proof.runner_id !== box.runnerId ||
    proof.epoch !== epoch ||
    proof.ordinary_pending !== false ||
    proof.pending_attempt !== null ||
    proof.unbind_settlement !== null
  ) {
    throw conflict()
  }
  const policy: OutboundPolicy = {
    mode: box.outboundEnabled ? 'enabled' : 'disabled',
    allow_net: box.outboundAllowNet ?? [],
  }
  const expected = { snapshot: { policy, revision }, binding: binding(pin, epoch) }
  if (!isDeepStrictEqual(proof.durable, expected) || !isDeepStrictEqual(proof.installed, expected)) throw conflict()
  return expected
}

export class ProxyRouteStore {
  constructor(private readonly db: DataSource) {}

  // Discovery alone gives no right to change a Box. Pending boots keep the
  // registration due even when no running guest can be handed over yet.
  async claimRotations(): Promise<Rotation[]> {
    return this.db.query(`
      WITH due AS (
        SELECT organization_id, id FROM outbound_proxy_registration
        WHERE rollout_pending AND rollout_check_after <= now()
        ORDER BY rollout_check_after, organization_id, id LIMIT 8 FOR UPDATE SKIP LOCKED
      ), claimed AS (
        UPDATE outbound_proxy_registration r SET rollout_check_after = now() + interval '30 seconds',
          rollout_pending = EXISTS (
            SELECT 1 FROM outbound_proxy_reference p WHERE p.organization_id = r.organization_id
              AND p.registration_id = r.id AND p.revision < r.current_revision AND p.kind IN ('committed','pending')
          )
        FROM due WHERE r.organization_id = due.organization_id AND r.id = due.id
        RETURNING r.organization_id, r.id, r.name, r.current_revision
      )
      SELECT p.organization_id, p.registration_id, p.revision, p.box_id, p.attempt_id, r.name
      FROM claimed r JOIN outbound_proxy_reference p ON p.organization_id = r.organization_id AND p.registration_id = r.id
      JOIN box b ON b.id = p.box_id AND b."organizationId" = p.organization_id
      WHERE p.kind = 'committed' AND p.revision < r.current_revision AND NOT b.pending AND b.state = 'started'
        AND (p.intent #>> '{rotation,revision}' IS DISTINCT FROM r.current_revision::text
          OR (p.intent #>> '{rotation,after}')::numeric <= extract(epoch FROM statement_timestamp()))
        AND NOT EXISTS (SELECT 1 FROM outbound_proxy_reference other WHERE other.box_id = p.box_id AND other.kind <> 'committed')
      ORDER BY random() LIMIT 8`)
  }

  async reserve(
    owner: Assignment,
    change: RouteChange,
    observe: (tx: EntityManager, box: Box) => Promise<RouteObservation>,
    rotation?: Rotation,
  ): Promise<RouteAttempt> {
    const attemptId = randomUUID()
    return this.db.transaction(async (tx) => {
      const box = await lockRunningBox(tx, owner)
      const pins: Reference[] = await tx.query(
        `SELECT kind, registration_id, revision, runner_id, runtime_epoch, udp, intent, attempt_id FROM outbound_proxy_reference
         WHERE organization_id = $1 AND box_id = $2 FOR UPDATE`,
        [box.organizationId, box.id],
      )
      const [prior] = pins
      if (
        rotation &&
        (rotation.organization_id !== box.organizationId ||
          rotation.box_id !== box.id ||
          prior?.attempt_id !== rotation.attempt_id ||
          prior.registration_id !== rotation.registration_id ||
          prior.revision !== rotation.revision)
      )
        throw conflict()
      if (
        pins.length > 1 ||
        (prior &&
          (prior.kind !== 'committed' || prior.runner_id !== owner.runnerId || prior.runtime_epoch !== owner.epoch))
      )
        throw conflict()
      const observation = await observe(tx, box)
      if (prior?.intent && !isDeepStrictEqual(prior.intent, observation.owner)) throw conflict()
      const before = predecessor(box, owner.epoch, prior, observation)
      const target =
        'proxy' in change
          ? change.proxy === null
            ? undefined
            : await currentVersion(tx, box.organizationId, change.proxy)
          : prior
      // Unbind still needs its original pin until the exact removal is settled.
      const pin = target ?? prior
      if (!pin) throw conflict()
      if (
        rotation &&
        (!target || target.registration_id !== rotation.registration_id || target.revision <= rotation.revision)
      )
        throw conflict()
      const policy = 'proxy' in change ? before.snapshot.policy : { mode: change.mode, allow_net: change.allow_net }
      const stamp = await tx
        .createQueryBuilder()
        .update(Box)
        .set({ updatedAt: () => BOX_MONOTONIC_UPDATED_AT_SQL })
        .where('id = :id', { id: box.id })
        .returning(['updatedAt'])
        .execute()
      const reserved = stamp.raw[0]?.updatedAt?.getTime()
      if (!Number.isSafeInteger(reserved) || reserved <= box.updatedAt.getTime()) throw conflict()
      const update: Update = {
        attempt_id: attemptId,
        reserved_at_ms: reserved,
        predecessor: before,
        candidate: { snapshot: { policy, revision: randomUUID() }, binding: binding(target, owner.epoch) },
      }
      await tx.query(
        `INSERT INTO outbound_proxy_reference
         (organization_id, box_id, kind, registration_id, revision, runner_id, runtime_epoch, attempt_id,
          purpose, udp, intent, retry_at)
         VALUES ($1, $2, 'pending', $3, $4, $5, $6, $7, 'update', $8,
           $9::jsonb || jsonb_build_object('deadline', clock_timestamp() + interval '30 seconds'),
           clock_timestamp() + interval '30 seconds')`,
        [
          box.organizationId,
          box.id,
          pin.registration_id,
          pin.revision,
          box.runnerId,
          owner.epoch,
          update.attempt_id,
          target ? (prior?.udp ?? 'blocked') : 'blocked',
          { phase: 'reserved', update },
        ],
      )
      return { ...owner, update }
    })
  }

  async verifyPoll(
    boxId: string,
    runnerId: string,
    epoch: string | undefined,
    command: Record<string, unknown>,
    stage: 'poll' | 'grant' | 'complete',
    verify: (tx: EntityManager) => Promise<unknown>,
  ) {
    return this.db.transaction(async (tx) => {
      const box = await tx.findOne(Box, {
        where: { id: boxId },
        lock: { mode: 'pessimistic_write' },
        loadEagerRelations: false,
      })
      if (
        !box ||
        !isBoxCommerciallyAdmitted(box) ||
        box.runnerId !== runnerId ||
        box.pending ||
        box.state !== BoxState.STARTED ||
        box.desiredState !== BoxDesiredState.STARTED
      )
        throw conflict()
      const rows = await tx.query(
        `SELECT kind, runner_id, runtime_epoch, purpose, attempt_id, intent,
          (intent->>'deadline')::timestamptz > clock_timestamp() AS timely
         FROM outbound_proxy_reference WHERE organization_id = $1 AND box_id = $2 FOR UPDATE`,
        [box.organizationId, box.id],
      )
      await verify(tx)
      if (rows.some((pin: Reference) => pin.runner_id !== runnerId || pin.runtime_epoch !== epoch)) throw conflict()
      if (command.operation === 'inspect' && Object.keys(command).length === 1) return
      const pending = rows.find((pin: Reference) => pin.kind === 'pending')
      if (!epoch || pending?.purpose !== 'update') throw conflict()
      const { update, phase } = pending.intent
      if (pending.attempt_id !== update.attempt_id) throw conflict()
      if (
        command.operation === 'prepare' &&
        phase === 'reserved' &&
        pending.timely &&
        isDeepStrictEqual(command.update, update)
      )
        return
      if (command.attempt_id !== pending.attempt_id) throw conflict()
      if (
        command.operation === 'settle_unbind' &&
        phase === 'release' &&
        command.revision === update.candidate.snapshot.revision &&
        !update.candidate.binding
      )
        return
      if (
        command.operation === 'retire_prepared' &&
        pending.timely === false &&
        ['reserved', 'authorized'].includes(phase) &&
        command.reserved_at_ms === update.reserved_at_ms &&
        isDeepStrictEqual(command.predecessor, update.predecessor)
      )
        return
      if (
        command.operation !== 'apply' ||
        !pending.timely ||
        phase !== (stage === 'complete' ? 'authorized' : 'reserved')
      )
        throw conflict()
      return { organizationId: box.organizationId, runnerId, boxId, epoch, update } as RouteAttempt
    })
  }

  async authorize<T>(
    attempt: RouteAttempt,
    verify: (tx: EntityManager, box: Box, attempt: RouteAttempt) => Promise<T>,
  ): Promise<T> {
    return this.db.transaction(async (tx) => {
      const box = await lockRunningBox(tx, attempt)
      await this.lockReferences(tx, attempt)
      const material = await verify(tx, box, attempt)
      await this.advance(tx, attempt, 'reserved', 'authorized')
      return material
    })
  }

  // A response arriving after a timeout is evidence for recovery only. Keep
  // both pins on disagreement or until an exact unbind settlement is observed.
  async confirm(attempt: RouteAttempt, receipt: AppliedRoute, verify: VerifyOwner): Promise<Box> {
    return this.db.transaction(async (tx) => {
      const box = await lockRunningBox(tx, attempt)
      const old = await this.lockReferences(tx, attempt)
      await verify(tx, box, attempt)
      return this.commitRoute(tx, box, old, attempt, receipt, 'delivery')
    })
  }

  // A lease holder may itself be waiting for the Box row. Read and retire
  // outside SQL and recheck the exact expired reservation at each boundary.
  async reconcile(
    attempt: RouteAttempt,
    verify: VerifyOwner,
    read: (command: Record<string, unknown>) => Promise<AppliedRoute>,
  ): Promise<'retired' | 'committed' | 'release'> {
    const { update, epoch } = attempt
    const check = async (tx: EntityManager) => {
      const box = await lockRunningBox(tx, attempt)
      const old = await this.lockReferences(tx, attempt)
      await verify(tx, box, attempt)
      const [row] = await tx.query(
        `SELECT intent->>'phase' AS phase FROM outbound_proxy_reference
         WHERE box_id = $1 AND kind = 'pending' AND purpose = 'update' AND attempt_id = $2
           AND intent->'update' = $3::jsonb AND (intent->>'deadline')::timestamptz <= clock_timestamp()`,
        [box.id, update.attempt_id, update],
      )
      if (!row || !['reserved', 'authorized'].includes(row.phase)) throw conflict()
      return { box, old, phase: row.phase }
    }
    await this.db.transaction(check)
    const live = await read({ operation: 'inspect' })
    const outcome = await this.db.transaction(async (tx) => {
      const { box, old, phase } = await check(tx)
      if (
        live.epoch !== epoch ||
        live.runner_id !== attempt.runnerId ||
        live.ordinary_pending !== false ||
        (old?.intent && !isDeepStrictEqual(old.intent, live.owner))
      )
        throw conflict()
      if (isDeepStrictEqual(live.last_applied, update)) {
        if (phase !== 'authorized') throw conflict()
        await this.commitRoute(tx, box, old, attempt, live, 'recovery')
        return update.candidate.binding ? 'committed' : 'release'
      }
      if (
        (live.pending_attempt !== null && live.pending_attempt !== update.attempt_id) ||
        !isDeepStrictEqual(live.installed, update.predecessor) ||
        !isDeepStrictEqual(live.durable, update.predecessor)
      )
        throw conflict()
      return 'retire'
    })
    if (outcome !== 'retire') return outcome
    const proof = await read({
      operation: 'retire_prepared',
      attempt_id: update.attempt_id,
      predecessor: update.predecessor,
      reserved_at_ms: update.reserved_at_ms,
    })
    return this.db.transaction(async (tx) => {
      const { box } = await check(tx)
      if (
        proof.epoch !== epoch ||
        proof.runner_id !== attempt.runnerId ||
        proof.retired_attempt !== update.attempt_id ||
        proof.pending_attempt !== null ||
        proof.ordinary_pending !== false ||
        proof.unbind_settlement !== null ||
        !isDeepStrictEqual(proof.owner, live.owner) ||
        !isDeepStrictEqual(proof.installed, update.predecessor) ||
        !isDeepStrictEqual(proof.durable, update.predecessor)
      )
        throw conflict()
      await tx.query(
        "DELETE FROM outbound_proxy_reference WHERE box_id = $1 AND kind = 'pending' AND attempt_id = $2",
        [box.id, update.attempt_id],
      )
      return 'retired' as const
    })
  }

  private async commitRoute(
    tx: EntityManager,
    box: Box,
    old: Reference | undefined,
    attempt: RouteAttempt,
    receipt: AppliedRoute,
    source: 'delivery' | 'recovery',
  ): Promise<Box> {
    const { update, boxId } = attempt
    const candidate = update.candidate
    requireApplied(attempt, receipt, candidate.binding ? null : update.attempt_id)
    if (old?.intent && !isDeepStrictEqual(old.intent, receipt.owner)) throw conflict()

    // Existing connections may redial with their captured credential. Only
    // a matching bridge drain or epoch termination can retire a distinct pin.
    if (old) {
      const same = isDeepStrictEqual(candidate.binding, update.predecessor.binding)
      const drained = candidate.binding && receipt.drained_attempt === update.attempt_id
      await tx.query(
        same || drained
          ? "DELETE FROM outbound_proxy_reference WHERE box_id = $1 AND kind = 'committed'"
          : "UPDATE outbound_proxy_reference SET kind = 'retained', intent = NULL WHERE box_id = $1 AND kind = 'committed'",
        [boxId],
      )
    }
    const policy = candidate.snapshot.policy
    const fields = {
      outboundEnabled: policy.mode === 'enabled',
      outboundAllowNet: policy.allow_net.length ? policy.allow_net : null,
    }
    const result = await tx
      .createQueryBuilder()
      .update(Box)
      .set({ ...fields, updatedAt: () => BOX_MONOTONIC_UPDATED_AT_SQL })
      .where('id = :id', { id: boxId })
      .returning(['updatedAt'])
      .execute()
    if (result.affected !== 1) throw conflict()
    // Check the primary clock after all potentially blocking writes. A
    // timeout rolls the Box and the retained predecessor back together.
    await this.advance(tx, attempt, 'authorized', candidate.binding ? 'confirming' : 'release', source)
    if (candidate.binding) {
      await tx.query(
        "UPDATE outbound_proxy_reference SET kind = 'committed', intent = $2, retry_at = NULL WHERE box_id = $1 AND kind = 'pending'",
        [boxId, old?.intent ?? receipt.owner ?? null],
      )
    }
    return Object.assign(box, fields, { updatedAt: result.raw[0].updatedAt })
  }

  // A lost release request or reply must survive the original dispatch deadline.
  async claimReleases(): Promise<RouteAttempt[]> {
    return this.claimDue(['release'])
  }

  async claimUnresolved(): Promise<RouteAttempt[]> {
    return this.claimDue(['reserved', 'authorized'])
  }

  private async claimDue(phases: string[]): Promise<RouteAttempt[]> {
    return this.db.query(
      `WITH due AS (
         SELECT box_id FROM outbound_proxy_reference
         WHERE retry_at <= now() AND kind = 'pending' AND purpose = 'update' AND intent->>'phase' = ANY($1::text[])
         ORDER BY retry_at, box_id LIMIT 8 FOR UPDATE SKIP LOCKED
       ), claimed AS (
         UPDATE outbound_proxy_reference AS p SET retry_at = clock_timestamp() + interval '30 seconds'
         FROM due WHERE p.box_id = due.box_id AND p.kind = 'pending'
         RETURNING p.organization_id AS "organizationId", p.box_id AS "boxId", p.runner_id AS "runnerId",
           p.runtime_epoch AS epoch, p.intent->'update' AS "update"
       ) SELECT * FROM claimed`,
      [phases],
    )
  }

  // Always rebuild the command from the primary, including on the first send.
  async pendingUnbind(owner: Assignment, verify: VerifyOwner): Promise<RouteAttempt | null> {
    return this.db.transaction(async (tx) => {
      const box = await lockRunningBox(tx, owner)
      const release = await this.lockRelease(tx, owner)
      if (release) await verify(tx, box, release)
      return release
    })
  }

  async settleUnbind(attempt: RouteAttempt, receipt: AppliedRoute, verify: VerifyOwner): Promise<void> {
    requireApplied(attempt, receipt, null)
    await this.db.transaction(async (tx) => {
      const box = await lockRunningBox(tx, attempt)
      const release = await this.lockRelease(tx, attempt)
      if (!release || !isDeepStrictEqual(release.update, attempt.update)) throw conflict()
      await verify(tx, box, release)
      // A settled route does not prove old streams have stopped redialing.
      // The retained pin is owned by the bridge drain, independently of this acknowledgment.
      await tx.query("DELETE FROM outbound_proxy_reference WHERE box_id = $1 AND kind = 'pending'", [box.id])
      if (receipt.drained_attempt === release.update.attempt_id) {
        await tx.query("DELETE FROM outbound_proxy_reference WHERE box_id = $1 AND kind = 'retained'", [box.id])
      }
    })
  }

  private async lockRelease(tx: EntityManager, owner: Assignment): Promise<RouteAttempt | null> {
    const { boxId, organizationId, runnerId, epoch } = owner
    const [row] = await tx.query(
      `SELECT p.intent->'update' AS change, p.attempt_id, p.registration_id, p.revision
       FROM outbound_proxy_reference p
       JOIN outbound_proxy_reference r USING (organization_id, box_id, runner_id, runtime_epoch, registration_id, revision)
       WHERE p.box_id = $1 AND p.organization_id = $2 AND p.runner_id = $3 AND p.runtime_epoch = $4
         AND p.kind = 'pending' AND r.kind = 'retained' AND p.purpose = 'update'
         AND p.intent->>'phase' = 'release' FOR UPDATE OF p, r`,
      [boxId, organizationId, runnerId, epoch],
    )
    if (!row) return null
    const update: Update = row.change
    if (
      update?.attempt_id !== row.attempt_id ||
      update.candidate?.binding !== null ||
      !token(update.candidate?.snapshot?.revision) ||
      !isDeepStrictEqual(update.predecessor?.binding, binding(row, epoch))
    )
      throw conflict()
    return { boxId, organizationId, runnerId, epoch, update }
  }

  private async lockReferences(tx: EntityManager, attempt: RouteAttempt): Promise<Reference | undefined> {
    const { organizationId, boxId, runnerId, epoch, update } = attempt
    const pins: Reference[] = await tx.query(
      `SELECT kind, registration_id, revision, runner_id, runtime_epoch, udp, intent FROM outbound_proxy_reference
       WHERE organization_id = $1 AND box_id = $2 FOR UPDATE`,
      [organizationId, boxId],
    )
    const old = pins.find((row) => row.kind === 'committed')
    const pending = pins.find((row) => row.kind === 'pending')
    if (
      !pending ||
      pins.some((p) => p.runner_id !== runnerId || p.runtime_epoch !== epoch || p.kind === 'retained') ||
      !isDeepStrictEqual(binding(old, epoch), update.predecessor.binding) ||
      !isDeepStrictEqual(binding(pending, epoch), update.candidate.binding ?? update.predecessor.binding)
    )
      throw conflict()
    return old
  }

  private async advance(
    tx: EntityManager,
    attempt: RouteAttempt,
    from: string,
    to: string,
    source: 'delivery' | 'recovery' = 'delivery',
  ): Promise<void> {
    const { organizationId, boxId, runnerId, epoch, update } = attempt
    const rows = await tx.query(
      `WITH advanced AS (
         UPDATE outbound_proxy_reference SET intent = jsonb_set(intent, '{phase}', to_jsonb($8::text))
         WHERE organization_id = $1 AND box_id = $2 AND runner_id = $3 AND runtime_epoch = $4
           AND kind = 'pending' AND purpose = 'update' AND attempt_id = $5 AND intent->'update' = $6::jsonb
           AND intent->>'phase' = $7 AND ((intent->>'deadline')::timestamptz > clock_timestamp()) = $9
         RETURNING attempt_id
       ) SELECT * FROM advanced`,
      [organizationId, boxId, runnerId, epoch, update.attempt_id, update, from, to, source === 'delivery'],
    )
    if (!rows.length) throw conflict()
  }
}
