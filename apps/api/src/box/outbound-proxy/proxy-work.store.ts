/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */
import { ForbiddenException, NotFoundException, ServiceUnavailableException } from '@nestjs/common'
import { randomUUID } from 'node:crypto'
import { isDeepStrictEqual } from 'node:util'
import { DataSource, EntityManager } from 'typeorm'
import { withPgOperation } from '../../common/utils/pg-operation'
import { Box } from '../entities/box.entity'
import { checkProxyAuthority } from '../../organization/proxy-authority'
import { OrganizationResourcePermission as Permission } from '../../organization/enums/organization-resource-permission.enum'
import { requiresExtendedOutbound, supportsExtendedOutbound, storedDenies } from '../utils/extended-outbound'
import { Runner } from '../entities/runner.entity'
import { BoxCreationAdmission } from '../enums/box-creation-admission.enum'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { BoxState } from '../enums/box-state.enum'
import type { OutboundPolicy } from '../runner-adapter/network-policy'
import { isBoxCommerciallyAdmitted } from '../utils/box-admission.util'
import { BOX_MONOTONIC_UPDATED_AT_SQL } from '../utils/box-monotonic-updated-at'
import { readyForProxy, supportsProxy } from '../utils/proxy-runner'
import { ProxyCredentialCipher } from './proxy-credential-cipher'
import { Reference, references } from './proxy-job'
import { proxyName, canonicalEndpoint } from './proxy-registration.input'
import {
  Allocation,
  changed,
  checkInstallation,
  checkRoute,
  ProxyAttempt,
  ProxyCaller,
  ProxyOwner,
  ProxyPolicy,
} from './proxy-proof'

type Change = { proxy: string | null; udp?: ProxyPolicy['udp'] } | { rules: OutboundPolicy; udp?: ProxyPolicy['udp'] }
type Target = { boxId: string; organizationId: string; runnerId: string }
type RequestTarget = Target & { caller?: ProxyCaller }
export type Ticket = Target & { attempt: string }
type Payload = (tx: EntityManager, box: Box, runner: Runner, restart: boolean) => Promise<unknown>
type RegistrationRow = { id: string }
type Publish = (box: Box, previous: Box) => Promise<void>

const denied = () => new ForbiddenException('Proxy grant refused')
const stopping = (box: Box) =>
  [BoxState.STARTED, BoxState.STOPPING].includes(box.state) &&
  [BoxDesiredState.STOPPED, BoxDesiredState.DESTROYED].includes(box.desiredState)
const policyOf = (box: Box, allocation?: Allocation): ProxyPolicy => ({
  mode: box.outboundEnabled ? 'enabled' : 'disabled',
  allow_net: box.outboundAllowNet ?? [],
  ...(box.outboundDenyNet != null && { deny_net: box.outboundDenyNet }),
  ...(allocation?.key.udp ? { udp: allocation.key.udp } : {}),
})

function requirePolicySupport(runner: Runner, policy: ProxyPolicy) {
  const saved = { outboundAllowNet: policy.allow_net, outboundDenyNet: policy.deny_net }
  if (requiresExtendedOutbound(saved) && !supportsExtendedOutbound(runner, saved)) throw denied()
}

function rulesOf({ mode, allow_net, deny_net }: ProxyPolicy): OutboundPolicy {
  return { mode, allow_net, ...(deny_net != null && { deny_net }) }
}

// Only a confirmed binding can restart under the organization's authority.
async function requireCaller(tx: EntityManager, organizationId: string, caller?: ProxyCaller) {
  if (!caller || caller.keyHash === undefined) throw denied()
  const { userId, keyHash } = caller
  await checkProxyAuthority(tx, { organizationId, userId, apiKey: keyHash === null ? undefined : { keyHash } }, [
    Permission.WRITE_BOXES,
  ])
  return { userId, keyHash }
}

async function lockBox(tx: EntityManager, target: Target): Promise<Box> {
  await tx.query("SET LOCAL lock_timeout = '5s'")
  const [row] = await tx.query('SELECT * FROM box WHERE id=$1 AND "organizationId"=$2 FOR UPDATE', [
    target.boxId,
    target.organizationId,
  ])
  if (!row || row.runnerId !== target.runnerId) throw changed()
  return Object.assign(Object.create(Box.prototype), row)
}

async function runnerFor(tx: EntityManager, id: string, token?: string, cleanup = false): Promise<Runner> {
  const runners: Runner[] =
    token === undefined
      ? await tx.query('SELECT * FROM runner WHERE id=$1 FOR SHARE', [id])
      : await tx.query('SELECT * FROM runner WHERE "apiKey"=$1 LIMIT 2 FOR SHARE', [token])
  const runner = runners[0]
  if (
    runners.length !== 1 ||
    runner.id !== id ||
    !runner.apiKey ||
    !(cleanup ? supportsProxy(runner) : readyForProxy(runner))
  )
    throw denied()
  return runner
}

async function registrationFor(tx: EntityManager, org: string, name: string): Promise<RegistrationRow> {
  const [registration] = await tx.query(
    `SELECT id FROM outbound_proxy_registration
    WHERE organization_id=$1 AND name=$2 FOR SHARE`,
    [org, proxyName(name)],
  )
  if (!registration) throw new NotFoundException('Proxy registration not found')
  return registration
}

function requireAdmission(box: Box, boot: boolean) {
  if (
    !isBoxCommerciallyAdmitted(box) ||
    box.desiredState !== BoxDesiredState.STARTED ||
    (boot
      ? box.creationAdmission !== BoxCreationAdmission.ADMITTED ||
        ![BoxState.UNKNOWN, BoxState.STARTING, BoxState.CREATING, BoxState.RESTORING].includes(box.state)
      : box.state !== BoxState.STARTED)
  )
    throw changed()
}

// A binding change shares the existing rules. Keep a second copy only for
// actual rule replacement, where both policies are needed to verify a retry.
function storedAttempt(intent: ProxyAttempt) {
  if (intent.policy === null) return intent
  return isDeepStrictEqual(rulesOf(intent.expected), rulesOf(intent.policy)) ? { ...intent, policy: null } : intent
}

async function reserve(
  tx: EntityManager,
  target: Target,
  registration: RegistrationRow,
  intent: ProxyAttempt,
  boot: boolean,
  previousPin?: string,
): Promise<Ticket> {
  const { key } = intent
  await tx.query(
    `INSERT INTO job (id,version,type,status,"runnerId","resourceType","resourceId",payload,"directDispatching","startedAt","updatedAt")
     VALUES ($1,1,'OUTBOUND_PROXY','IN_PROGRESS',$2,'BOX',$3,$4,true,clock_timestamp(),clock_timestamp()-interval '2 seconds')`,
    [
      key.attempt,
      target.runnerId,
      target.boxId,
      {
        purpose: boot ? 'bootstrap' : 'update',
        pin: registration.id,
        previousPin,
        udp: key.udp ?? 'blocked',
        intent: storedAttempt(intent),
      },
    ],
  )
  const { organizationId, runnerId, boxId } = target
  return { organizationId, runnerId, boxId, attempt: key.attempt }
}

const bindingFor = (registration: RegistrationRow, epoch: string) => ({
  epoch,
  registration_id: registration.id,
})

/** A Redis wakeup is optional. Only the locked primary reference can issue a route. */
export class ProxyWorkStore {
  constructor(
    private readonly db: DataSource,
    private readonly cipher: ProxyCredentialCipher,
    private readonly publish: Publish,
  ) {}

  async boundProxies(boxes: Box[]): Promise<Map<string, { proxy: string; udp: 'blocked' | 'proxy' }>> {
    if (!boxes.length) return new Map()
    const rows: { box_id: string; organization_id: string; name: string; udp: 'blocked' | 'proxy' }[] =
      await this.db.query(
        `SELECT b.id AS box_id, b."organizationId" AS organization_id, r.name,
          CASE WHEN b."outboundProxyUdp" THEN 'proxy' ELSE 'blocked' END AS udp
         FROM box b JOIN outbound_proxy_registration r
          ON r.organization_id=b."organizationId" AND r.id=b."outboundProxyId"
         WHERE b.id=ANY($1::varchar[])`,
        [boxes.map((box) => box.id)],
      )
    const owners = new Map(boxes.map((box) => [box.id, box.organizationId]))
    return new Map(
      rows
        .filter((row) => owners.get(row.box_id) === row.organization_id)
        .map((row) => [row.box_id, { proxy: row.name, udp: row.udp }]),
    )
  }

  async waitForUpdate(ticket: Ticket, runner: Runner, unbind: boolean) {
    const deadline = Date.now() + 10000
    while (Date.now() < deadline) {
      // A pending row only delays verification. Only the locked read can confirm the change.
      const [pending] = await this.db.query(
        `SELECT 1 FROM job WHERE "resourceId"=$1 AND "resourceType"='BOX' AND type='OUTBOUND_PROXY' AND "completedAt" IS NULL AND id=$2`,
        [ticket.boxId, ticket.attempt],
      )
      if (pending) {
        await new Promise((resolve) => setTimeout(resolve, 150))
        continue
      }
      const status = await this.db.transaction(async (tx) => {
        const box = await lockBox(tx, ticket)
        requireAdmission(box, false)
        const rows = await references(tx, box)
        const installed = rows.find((r) => r.kind === 'committed')
        if (rows.length !== (unbind ? 0 : 1) || (!unbind && installed?.attempt !== ticket.attempt)) throw changed()
        return box
      })
      // Removing the reference does not by itself prove which operation released direct traffic.
      if (unbind && checkRoute(await inspectRoute(runner, ticket.boxId), policyOf(status)).attempt !== ticket.attempt)
        throw changed()
      return status
    }
    throw new ServiceUnavailableException({ boxId: ticket.boxId, message: 'Proxy update is unconfirmed' })
  }

  async reserveBoot(
    tx: EntityManager,
    target: RequestTarget,
    selection: string | undefined,
    udp: ProxyPolicy['udp'] = 'blocked',
  ) {
    const box = await lockBox(tx, target)
    requireAdmission(box, true)
    if (!this.cipher.keyIds.length) throw denied()
    requirePolicySupport(await runnerFor(tx, target.runnerId), policyOf(box))
    const rows = await references(tx, box)
    const stopped = rows.find((r) => r.kind === 'committed')
    if (rows.some((r) => r.kind !== 'committed')) throw changed()
    let registration: RegistrationRow
    if (stopped) {
      if (
        selection !== undefined ||
        stopped.intent.phase !== 'stopped' ||
        stopped.runner !== target.runnerId ||
        stopped.intent.key.organization !== box.organizationId ||
        !stopped.intent.key.binding
      )
        throw changed()
      registration = stopped
    } else {
      if (selection === undefined) throw changed()
      registration = await registrationFor(tx, box.organizationId, selection)
    }
    const preference = stopped?.intent.key.udp ?? udp
    const attempt = randomUUID()
    const gate = { epoch: randomUUID(), generation: attempt }
    const key: ProxyOwner = {
      organization: box.organizationId,
      runner: target.runnerId,
      attempt,
      gate,
      binding: bindingFor(registration, gate.epoch),
      udp: preference,
    }
    const expected = policyOf(box, stopped?.intent as Allocation | undefined)
    return reserve(
      tx,
      target,
      registration,
      {
        key,
        caller: stopped ? undefined : await requireCaller(tx, box.organizationId, target.caller),
        previous: stopped?.attempt ?? null,
        disk: (stopped?.intent as Allocation | undefined)?.disk,
        expected,
        policy: { ...expected, udp: preference },
        phase: 'reserved',
        deadline: Date.now() + 30000,
      },
      true,
    )
  }

  // Probe over the registered control connection outside this transaction.
  // Re-read under the row lock so a concurrent policy edit cannot be lost.
  async reserveUpdate(target: RequestTarget, change: Change, proof: unknown) {
    return this.db.transaction(async (tx) => {
      const box = await lockBox(tx, target)
      requireAdmission(box, false)
      if (!this.cipher.keyIds.length) throw denied()
      const runner = await runnerFor(tx, target.runnerId)
      requirePolicySupport(runner, policyOf(box))
      const rows = await references(tx, box)
      const current = rows.find((r) => r.kind === 'committed')
      if (
        rows.some((r) => r.kind === 'pending') ||
        (current && (current.runner !== target.runnerId || current.intent.key.organization !== box.organizationId)) ||
        (!current && (!('proxy' in change) || change.proxy === null))
      )
        throw changed()
      if (
        (
          await tx.query(`SELECT 1 FROM checkpoint WHERE "sourceBoxId"=$1 AND state='creating' AND kind='full'`, [
            box.id,
          ])
        ).length
      )
        throw changed()
      const allocation = current?.intent as Allocation | undefined
      const expected = policyOf(box, allocation)
      const { gate, attempt: previous } = checkRoute(proof, expected, allocation)
      const unbind = 'proxy' in change && change.proxy === null
      if (unbind && change.udp !== undefined) throw changed()
      const registration =
        'proxy' in change && change.proxy !== null
          ? await registrationFor(tx, box.organizationId, change.proxy)
          : current
      if (!registration) throw changed()
      const udp = unbind ? null : (change.udp ?? allocation?.key.udp ?? 'blocked')
      let policy = policyOf(box)
      if ('rules' in change) {
        if (box.outboundDenyNet?.length && change.rules.deny_net === undefined) throw changed()
        const { mode, allow_net, deny_net } = change.rules
        const saved = storedDenies(allow_net, deny_net)
        policy = { mode, allow_net, ...(saved != null && { deny_net: saved }) }
        requirePolicySupport(runner, policy)
      }
      if (udp) policy.udp = udp
      if (udp === 'proxy' && policy.mode !== 'enabled' && change.udp) throw changed()
      const key: ProxyOwner = {
        organization: box.organizationId,
        runner: target.runnerId,
        gate,
        attempt: randomUUID(),
        binding: unbind ? null : bindingFor(registration, gate.epoch),
        udp,
      }
      return reserve(
        tx,
        target,
        registration,
        {
          key,
          caller: await requireCaller(tx, box.organizationId, target.caller),
          previous,
          expected,
          policy,
          phase: 'reserved',
          deadline: Date.now() + 30000,
          ...(!('proxy' in change) && { keepRoute: true as const }),
        },
        false,
        current?.id,
      )
    })
  }

  // Ordinary completions and reconciliation never stand in for an
  // installation or stop receipt. Native destruction can follow a proven
  // stop, but its reference stays pinned through successful deletion.
  async blocksOrdinaryLifecycle(boxId: string, destroyRunner?: string): Promise<boolean> {
    const rows = await withPgOperation({ name: 'box.proxy_completion_check_pg_query' }, () =>
      this.db.query(
        `SELECT 1 FROM box b LEFT JOIN job j ON j."resourceId"=b.id AND j."resourceType"='BOX' AND j.type='OUTBOUND_PROXY'
       WHERE b.id=$1 AND (b."outboundProxyId" IS NOT NULL OR j.id IS NOT NULL)
       AND NOT COALESCE((
         $2::text IS NOT NULL AND j."completedAt" IS NOT NULL AND j."runnerId"=$2
         AND b."runnerId"::text=$2 AND b."desiredState"='destroyed'
         AND b.state IN ('stopped','destroying','error') AND j."resultMetadata"::jsonb->>'phase'='stopped'
       ),false) LIMIT 1`,
        [boxId, destroyRunner ?? null],
      ),
    )
    return rows.length > 0
  }

  // Ordinary snapshots can be stale. Ask the current owner to prove exit,
  // without changing desired state or sending a stop command.
  async requestExitCheck(box: Box) {
    await this.db.query(
      `UPDATE job SET payload=jsonb_set(payload::jsonb,'{verifyExit}','true')::text,
         "updatedAt"=clock_timestamp()-interval '2 seconds'
       WHERE "resourceId"=$1 AND "runnerId"=$2 AND "resourceType"='BOX' AND type='OUTBOUND_PROXY'
         AND "completedAt" IS NOT NULL AND "resultMetadata"::jsonb->>'phase'='running'
         AND "resultMetadata"::jsonb #>> '{key,organization}'=$3
         AND NOT (payload::jsonb ? 'verifyExit')`,
      [box.id, box.runnerId, box.organizationId],
    )
  }

  async ownsLifecycle(candidate: Box) {
    const target = { boxId: candidate.id, runnerId: candidate.runnerId, organizationId: candidate.organizationId }
    return withPgOperation({ name: 'box.proxy_lifecycle_check_pg_txn' }, () =>
      this.db.transaction(async (tx) => {
        const box = await lockBox(tx, target)
        const refs = await references(tx, box)
        if (!refs.length) return false
        if (
          refs.length === 1 &&
          refs[0].kind === 'committed' &&
          refs[0].intent.phase === 'stopped' &&
          box.state === BoxState.STOPPED &&
          box.desiredState === BoxDesiredState.STARTED
        ) {
          await tx.query("UPDATE box SET state='starting',pending=true WHERE id=$1", [box.id])
          await this.reserveBoot(tx, target, undefined)
        }
        return true
      }),
    )
  }

  // A Runner may disappear before its first poll. The scan only selects
  // candidates. A grant or promotion can win before the Box lock is taken.
  async expireReservations() {
    const tickets: Ticket[] = await this.db.query(`
      SELECT j.id AS attempt,j."resourceId" AS "boxId",j."runnerId",b."organizationId"
      FROM job j JOIN box b ON b.id=j."resourceId" AND b."runnerId"::text=j."runnerId"
      WHERE j."resourceType"='BOX' AND j.type='OUTBOUND_PROXY' AND j."completedAt" IS NULL
        AND (j.payload::jsonb #>> '{intent,deadline}')::bigint <= extract(epoch from clock_timestamp())*1000
        AND (j.payload::jsonb #>> '{intent,phase}'='reserved'
          OR (j.payload::jsonb->>'purpose'='bootstrap' AND j.payload::jsonb #>> '{intent,phase}' <> 'retire'))
      ORDER BY j."createdAt" LIMIT 100`)
    for (const ticket of tickets) {
      const change = await this.db.transaction(async (tx) => {
        const box = await lockBox(tx, ticket)
        const rows = await references(tx, box)
        const job = rows.find((r) => r.kind === 'pending' && r.attempt === ticket.attempt)
        if (!job || !('deadline' in job.intent) || job.intent.deadline > Date.now()) return
        const intent = job.intent
        if (intent.phase === 'reserved') {
          if (job.purpose === 'bootstrap') return this.finishFailedBoot(tx, box, intent, rows)
          await this.removePending(tx, box.id, job.attempt)
        } else if (job.purpose === 'bootstrap' && intent.phase !== 'retire') {
          await this.save(tx, box, { ...intent, phase: 'retire' })
        }
      })
      if (change) await this.publish(change.updated, change.box)
    }
  }

  async poll(runnerId: string, token: string): Promise<Ticket | undefined> {
    if (!token) throw denied()
    return this.db.transaction(async (tx) => {
      await runnerFor(tx, runnerId, token, true)
      // Retry time chooses a candidate only. Neither this result nor a cached
      // notification authorizes access to the credentials.
      const [ticket] = await tx.query(
        `WITH candidate AS (
          SELECT j.id FROM job j JOIN box b ON b.id=j."resourceId"
          WHERE j."resourceType"='BOX' AND j.type='OUTBOUND_PROXY' AND j."runnerId"=$1 AND b."runnerId"::text=$1
          AND (j."updatedAt" <= clock_timestamp()-interval '2 seconds' OR j."updatedAt" <= j."completedAt")
          AND (j."completedAt" IS NULL OR (
            (b."desiredState" IN ('stopped','destroyed') OR j.payload::jsonb->>'verifyExit'='true')
            AND b.state IN ('started','stopping')
            AND j."resultMetadata"::jsonb->>'phase'='running'
            AND NOT EXISTS (SELECT 1 FROM job q WHERE q."resourceId"=b.id AND q."resourceType"='BOX' AND q.type='OUTBOUND_PROXY' AND q."completedAt" IS NULL)
          ))
          ORDER BY j."updatedAt",j.id LIMIT 1 FOR UPDATE OF b SKIP LOCKED
        ), due AS (
          UPDATE job j SET "updatedAt"=clock_timestamp() FROM candidate c
          WHERE j.id=c.id RETURNING j.*
        ) SELECT d."resourceId" AS "boxId",b."organizationId",d."runnerId",d.id AS attempt
          FROM due d JOIN box b ON b.id=d."resourceId"`,
        [runnerId],
      )
      return ticket
    })
  }

  private async pending(
    tx: EntityManager,
    ticket: Ticket,
    token: string,
    box: Box,
    rows: Reference[],
    dispatch = false,
  ) {
    if (!token) throw denied()
    const ref = rows.find((r) => r.kind === 'pending')
    if (
      !ref ||
      ref.attempt !== ticket.attempt ||
      ref.runner !== ticket.runnerId ||
      ref.intent.key.organization !== ticket.organizationId
    )
      throw changed()
    const intent = ref.intent as ProxyAttempt
    if (!intent.expected || intent.policy === undefined) throw changed()
    // Explicit null means reuse the previous rules. Existing rows include
    // the entire target policy. Missing fields are not a grant.
    if (intent.policy === null) {
      intent.policy = rulesOf(intent.expected)
      if (intent.key.udp) intent.policy.udp = intent.key.udp
    }
    const boot = ref.purpose === 'bootstrap'
    const retiring =
      boot &&
      (intent.phase === 'retire' ||
        intent.deadline <= Date.now() ||
        box.creationAdmission !== BoxCreationAdmission.ADMITTED ||
        box.desiredState !== BoxDesiredState.STARTED)
    const liveGrant = !boot && intent.phase === 'granted'
    const expiredGrant = liveGrant && intent.deadline <= Date.now()
    const cleanup = retiring || expiredGrant || intent.phase === 'abort' || stopping(box)
    const runner = await runnerFor(tx, ticket.runnerId, token, cleanup)
    if (intent.phase === 'reserved' && intent.deadline <= Date.now()) return { box, intent, boot, retiring }
    if (!retiring) {
      const current = rows.find((r) => r.kind === 'committed')
      const predecessor = current?.intent as Allocation | undefined
      if (
        intent.keepRoute &&
        (boot || !intent.key.binding || !isDeepStrictEqual(intent.key.binding, predecessor?.key.binding))
      )
        throw changed()
      if (
        current &&
        (current.attempt !== intent.previous ||
          current.runner !== ticket.runnerId ||
          predecessor?.key.organization !== box.organizationId)
      )
        throw changed()
      const installed = !boot && ['settle_unbind', 'release_udp'].includes(intent.phase)
      if (
        !isDeepStrictEqual(
          policyOf(box, installed ? undefined : predecessor),
          installed ? rulesOf(intent.policy) : intent.expected,
        )
      )
        throw changed()
      // Only a proven predecessor or a verified stop settles an abandoned
      // installation. Never resume it if authority is restored later.
      if (!boot && intent.phase === 'abort') return { box, intent, boot, retiring }
      if (installed && stopping(box)) return { box, intent, boot, retiring }
      let abort = expiredGrant || (liveGrant && box.desiredState !== BoxDesiredState.STARTED)
      if (!installed && (!boot || intent.previous === null)) {
        try {
          await requireCaller(tx, box.organizationId, intent.caller)
        } catch (err) {
          if (!(err instanceof ForbiddenException) || !dispatch || !liveGrant) throw err
          abort = true
        }
      }
      if (abort) {
        if (!dispatch) throw changed()
        intent.phase = 'abort'
        await this.save(tx, box, intent)
        return { box, intent, boot, retiring }
      }
      requirePolicySupport(runner, intent.expected)
      requirePolicySupport(runner, intent.policy)
      requireAdmission(box, boot)
      if (!this.cipher.keyIds.length) throw denied()
    }
    return { box, intent, boot, retiring }
  }

  private async save(tx: EntityManager, box: Box, intent: ProxyAttempt) {
    await tx.query(
      `UPDATE job SET payload=jsonb_set(payload::jsonb,'{intent}',$2::jsonb)::text,
         "updatedAt"=clock_timestamp()-interval '2 seconds',version=version+1
       WHERE "resourceId"=$1 AND "resourceType"='BOX' AND type='OUTBOUND_PROXY' AND "completedAt" IS NULL AND id=$3`,
      [box.id, storedAttempt(intent), intent.key.attempt],
    )
  }

  async authorize(ticket: Ticket, token: string, prepare?: Payload) {
    const command = await this.db.transaction(async (tx) => {
      if (!token) throw denied()
      const locked = await lockBox(tx, ticket)
      const pins = await references(tx, locked)
      if (stopping(locked) || pins[0]?.verifyExit) {
        const pin = pins[0]
        if (
          pins.length === 1 &&
          pin.kind === 'committed' &&
          pin.intent.phase === 'running' &&
          pin.runner === ticket.runnerId &&
          pin.attempt === ticket.attempt &&
          pin.intent.key.organization === ticket.organizationId &&
          [BoxState.STARTED, BoxState.STOPPING].includes(locked.state)
        ) {
          await runnerFor(tx, ticket.runnerId, token, true)
          if (!stopping(locked)) {
            await tx.query(`UPDATE job SET payload=(payload::jsonb-'verifyExit')::text WHERE id=$1`, [ticket.attempt])
            return { operation: 'verify_exit', owner: pin.intent.key }
          }
          return { operation: 'stop', owner: pin.intent.key }
        }
      }
      const { box, intent, boot, retiring } = await this.pending(tx, ticket, token, locked, pins, true)
      const { key, phase, previous, expected, policy } = intent
      // The new policy is already committed. Stop under its identity without
      // opening a closed UDP relay or releasing a pending direct route.
      if (!boot && stopping(box)) {
        if (phase === 'release_udp') return { operation: 'stop', owner: key }
        if (phase === 'settle_unbind')
          return { operation: 'abort_update', owner: key, predecessor: null, previous, expected: policy }
      }
      if (!boot && phase === 'abort') {
        const predecessor = pins.find((p) => p.kind === 'committed')?.intent.key ?? null
        return { operation: 'abort_update', owner: key, predecessor, previous, expected }
      }
      if (phase === 'reserved' && (retiring || intent.deadline <= Date.now())) {
        // No grant committed, so the Runner cannot have allocated a disk.
        if (boot) return { cancelled: await this.finishFailedBoot(tx, box, intent, pins) }
        await this.removePending(tx, box.id, key.attempt)
        return { cancelled: null }
      }
      if (retiring) {
        await this.save(tx, box, { ...intent, phase: 'retire' })
        const predecessor = (await references(tx, box)).find((r) => r.kind === 'committed')
        if (
          previous !== null &&
          (predecessor?.attempt !== previous ||
            predecessor.intent.phase !== 'stopped' ||
            predecessor.runner !== ticket.runnerId ||
            !isDeepStrictEqual(predecessor.intent.disk, intent.disk))
        )
          throw changed()
        return {
          operation: 'retire',
          owner: key,
          disk: intent.disk,
          preserve: previous !== null,
          predecessor: intent.disk ? null : (predecessor?.intent.key ?? null),
        }
      }
      if (phase === 'release' || phase === 'release_udp' || phase === 'settle_unbind')
        return {
          operation: 'gate',
          owner: key,
          action: phase,
          policy: phase === 'settle_unbind' ? policy : undefined,
          relay: phase === 'release_udp' ? intent.relay : undefined,
        }
      if (phase !== 'reserved' && phase !== 'granted') throw changed()
      // Never reapply an expired switch. The same installed attempt can
      // still be proved after a lost reply, without disclosing credentials.
      // A boot can include a single-use application secret. Once granted,
      // recover from the installed proof, never issue another create payload.
      if ((boot && phase === 'granted') || intent.deadline <= Date.now()) return { operation: 'inspect' }
      const payload =
        boot && prepare
          ? await prepare(tx, box, await runnerFor(tx, ticket.runnerId, token), previous !== null)
          : undefined
      // A rules PUT cannot silently install an administrator's newer login.
      const route = intent.keepRoute ? ('keep' as const) : await this.route(tx, key)
      if (Date.now() >= intent.deadline) throw changed()
      if (phase === 'reserved') await this.save(tx, box, { ...intent, phase: 'granted' })
      return boot
        ? {
            operation: 'boot',
            payload,
            disk: intent.disk,
            organization: key.organization,
            runner: key.runner,
            previous: intent.disk ? null : previous,
            gate: key.gate,
            route,
            udp: key.udp,
          }
        : { operation: 'apply', owner: key, previous, expected, policy, route }
    })
    if ('cancelled' in command) {
      if (command.cancelled) await this.publish(command.cancelled.updated, command.cancelled.box)
      throw changed()
    }
    return command
  }

  private async route(tx: EntityManager, key: ProxyOwner) {
    if (!key.binding) return null
    const [registration] = await tx.query(
      `SELECT id,organization_id AS "organizationId",url,envelope
       FROM outbound_proxy_registration WHERE organization_id=$1 AND id=$2 FOR SHARE`,
      [key.organization, key.binding.registration_id],
    )
    if (!registration || canonicalEndpoint(registration.url) !== registration.url) throw changed()
    const url = new URL(registration.url)
    const scheme = url.protocol.slice(0, -1)
    return {
      binding: key.binding,
      scheme,
      host: url.hostname.replace(/^\[|\]$/g, ''),
      port: Number(url.port || (scheme === 'socks5' ? 1080 : scheme === 'https' ? 443 : 80)),
      credential: registration.envelope ? this.cipher.open(registration.envelope, registration) : undefined,
      doh_url: 'https://cloudflare-dns.com/dns-query',
      doh_address: '1.1.1.1:443',
    }
  }

  async confirm(ticket: Ticket, token: string, proof: unknown) {
    const result = await this.db.transaction(async (tx) => {
      if (!token) throw denied()
      const locked = await lockBox(tx, ticket)
      const pins = await references(tx, locked)
      const [pin] = pins
      // A lost opening acknowledgement may reach another replica. Only
      // replay the exact committed route, without writing or notifying.
      if (
        pins.length === 1 &&
        pin.kind === 'committed' &&
        pin.attempt === ticket.attempt &&
        pin.runner === ticket.runnerId &&
        pin.intent.key.organization === ticket.organizationId &&
        pin.intent.phase === 'running'
      ) {
        await runnerFor(tx, ticket.runnerId, token)
        requireAdmission(locked, false)
        checkRoute(proof, policyOf(locked, pin.intent), pin.intent)
        return { status: 'confirmed' as const }
      }
      const { box, intent, boot, retiring } = await this.pending(tx, ticket, token, locked, pins)
      if (retiring) {
        await this.save(tx, box, { ...intent, phase: 'retire' })
        return { status: 'retire' as const }
      }
      if (!boot && stopping(box) && intent.phase === 'release_udp') throw changed()
      if (!boot && stopping(box) && intent.phase === 'settle_unbind') {
        const stopped = isDeepStrictEqual(proof, {
          box_id: box.id,
          owner: intent.key,
          outcome: 'aborted',
          predecessor: null,
          policy: intent.policy,
        })
        // A lost release response can leave an already direct Box. Verify
        // that exact release before handing its stop back to normal sync.
        if (!stopped) checkInstallation(proof, intent, false)
        await this.finishInstallation(tx, box, intent)
        const updated = stopped ? await this.recordStop(tx, box) : box
        return { status: 'confirmed' as const, box, updated }
      }
      if (!boot && intent.phase === 'abort') {
        const predecessor = pins.find((p) => p.kind === 'committed')?.intent as Allocation | undefined
        const stopped = isDeepStrictEqual(proof, {
          box_id: box.id,
          owner: intent.key,
          outcome: 'aborted',
          predecessor: predecessor?.key ?? null,
          policy: intent.expected,
        })
        if (!stopped) {
          const route = checkRoute(proof, intent.expected, predecessor)
          if (route.attempt !== intent.previous || !isDeepStrictEqual(route.gate, intent.key.gate)) throw changed()
        }
        await this.removePending(tx, box.id, ticket.attempt)
        const updated = stopped ? await this.recordStop(tx, box, predecessor?.key) : undefined
        return { status: 'confirmed' as const, box, updated }
      }
      const relay = checkInstallation(proof, intent, boot)
      const { phase, key } = intent
      if (boot && phase === 'granted') {
        await this.save(tx, box, { ...intent, relay, phase: 'release' })
        return { status: 'release' as const }
      }
      let updated: Box | undefined
      if (!boot && phase === 'granted') {
        updated = await this.write(tx, box, intent, false)
      }
      if (!key.binding && phase === 'granted') {
        await this.save(tx, box, { ...intent, phase: 'settle_unbind' })
        return { status: 'settle_unbind' as const, box, updated }
      }
      if (relay && phase !== 'release_udp') {
        await this.save(tx, box, { ...intent, relay, phase: 'release_udp' })
        return { status: 'release_udp' as const, box, updated }
      }
      if (boot) updated = await this.write(tx, box, intent, true)
      await this.finishInstallation(tx, box, intent, { phase: 'running', key, relay }, boot)
      return { status: 'confirmed' as const, box, updated }
    })
    if (result.updated) await this.publish(result.updated, result.box)
    return result.status
  }

  private async finishInstallation(
    tx: EntityManager,
    box: Box,
    intent: ProxyAttempt,
    allocation?: Allocation,
    boot = false,
  ) {
    const { key } = intent
    await tx.query(
      `DELETE FROM job WHERE "resourceId"=$1 AND "resourceType"='BOX' AND type='OUTBOUND_PROXY' AND "completedAt" IS NOT NULL`,
      [box.id],
    )
    if (!key.binding) {
      await this.removePending(tx, box.id, key.attempt)
    } else {
      if (!allocation) throw changed()
      const [saved] = await tx.query(
        `WITH installed AS (UPDATE job SET status='COMPLETED',"resultMetadata"=$2,
            payload=(payload::jsonb-'intent')::text,"completedAt"=clock_timestamp(),"updatedAt"=statement_timestamp(),version=version+1
            WHERE "resourceId"=$1 AND "resourceType"='BOX' AND type='OUTBOUND_PROXY' AND "completedAt" IS NULL AND id=$3
            AND (NOT $4::boolean OR clock_timestamp()<to_timestamp($5::double precision/1000))
            RETURNING id) SELECT id FROM installed`,
        [box.id, allocation, key.attempt, boot, intent.deadline],
      )
      if (!saved) throw changed()
    }
  }

  // Once a grant commits, only a matching retirement receipt can release the reservation.
  async retired(ticket: Ticket, token: string, proof: unknown) {
    const { box, updated } = await this.db.transaction(async (tx) => {
      const locked = await lockBox(tx, ticket)
      const rows = await references(tx, locked)
      const { box, intent, boot } = await this.pending(tx, ticket, token, locked, rows)
      const restart = intent.previous !== null
      const expected = {
        box_id: box.id,
        owner: intent.key,
        outcome: 'retired',
        ...(restart ? { preserved: true } : { removed: true, volumes_removed: true }),
      }
      if (!boot || intent.phase !== 'retire' || !isDeepStrictEqual(proof, expected)) throw changed()
      return this.finishFailedBoot(tx, box, intent, rows)
    })
    await this.publish(updated, box)
  }

  private async removePending(tx: EntityManager, boxId: string, attempt: string) {
    await tx.query(
      `DELETE FROM job WHERE "resourceId"=$1 AND "resourceType"='BOX' AND type='OUTBOUND_PROXY' AND "completedAt" IS NULL AND id=$2`,
      [boxId, attempt],
    )
  }

  private async finishFailedBoot(tx: EntityManager, box: Box, intent: ProxyAttempt, rows: Reference[]) {
    if (![BoxState.UNKNOWN, BoxState.STARTING, BoxState.CREATING, BoxState.RESTORING].includes(box.state))
      throw changed()
    const restart = intent.previous !== null
    const old = rows.find((r) => r.kind === 'committed')
    if (
      restart
        ? !old ||
          old.attempt !== intent.previous ||
          old.runner !== box.runnerId ||
          old.intent.phase !== 'stopped' ||
          !isDeepStrictEqual(old.intent.disk, intent.disk)
        : !!old
    )
      throw changed()
    const destroy = box.desiredState === BoxDesiredState.DESTROYED
    const discard = !restart && !destroy ? Box.getSoftDeleteUpdate(box) : undefined
    const [row] = await tx.query(
      `WITH terminal AS (UPDATE box SET
      state=$2,pending=$4,"desiredState"=$3,name=$5,"updatedAt"=${BOX_MONOTONIC_UPDATED_AT_SQL}
      WHERE id=$1 RETURNING *) SELECT * FROM terminal`,
      [
        box.id,
        restart ? BoxState.STOPPED : BoxState.ERROR,
        destroy || !restart ? BoxDesiredState.DESTROYED : BoxDesiredState.STOPPED,
        destroy || !restart,
        discard?.name ?? box.name,
      ],
    )
    const updated: Box = Object.assign(Object.create(Box.prototype), row)
    updated.assertValid()
    await this.removePending(tx, box.id, intent.key.attempt)
    return { box, updated }
  }

  async stopped(target: Ticket, token: string, proof: unknown) {
    if (!token) throw denied()
    const { box, updated } = await this.db.transaction(async (tx) => {
      const box = await lockBox(tx, target)
      await runnerFor(tx, target.runnerId, token, true)
      const rows = await references(tx, box)
      const [pin] = rows
      const settling = pin?.kind === 'pending' && pin.purpose === 'update' && pin.intent.phase === 'release_udp'
      const spontaneous = !settling && box.state === BoxState.STARTED && box.desiredState === BoxDesiredState.STARTED
      if (
        (!settling && (rows.length !== 1 || pin.kind !== 'committed' || pin.intent.phase !== 'running')) ||
        pin.runner !== target.runnerId ||
        pin.attempt !== target.attempt ||
        !pin.intent.key.binding ||
        pin.intent.key.organization !== target.organizationId ||
        (!spontaneous && !stopping(box)) ||
        !isDeepStrictEqual(proof, {
          box_id: box.id,
          owner: pin.intent.key,
          outcome: spontaneous ? 'exited' : 'stopped',
        })
      )
        throw changed()
      if (settling) {
        const { intent } = await this.pending(tx, target, token, box, rows)
        await this.finishInstallation(tx, box, intent, { phase: 'stopped', key: intent.key })
      }
      return { box, updated: await this.recordStop(tx, box, settling ? undefined : pin.intent.key) }
    })
    await this.publish(updated, box)
  }

  private async recordStop(tx: EntityManager, box: Box, key?: ProxyOwner) {
    const [row] = await tx.query(
      `WITH terminal AS (UPDATE box SET state='stopped',pending=("desiredState"='destroyed'),
        "desiredState"=CASE WHEN "desiredState"='destroyed' THEN "desiredState" ELSE 'stopped' END,
        "updatedAt"=${BOX_MONOTONIC_UPDATED_AT_SQL}
        WHERE id=$1 RETURNING *) SELECT * FROM terminal`,
      [box.id],
    )
    const updated: Box = Object.assign(Object.create(Box.prototype), row)
    updated.assertValid()
    if (key)
      await tx.query(
        `UPDATE job SET "resultMetadata"=$2, "updatedAt"=clock_timestamp(),version=version+1
        WHERE "resourceId"=$1 AND "resourceType"='BOX' AND type='OUTBOUND_PROXY' AND "completedAt" IS NOT NULL`,
        [box.id, { key, phase: 'stopped' }],
      )
    return updated
  }

  private async write(tx: EntityManager, box: Box, intent: ProxyAttempt, boot: boolean): Promise<Box> {
    const { policy, key, deadline } = intent
    // Authorization can wait on a Runner or caller lock. Check expiry at
    // the binding write, before granting a new relay or settling an unbind.
    const [row] = await tx.query(
      `WITH saved AS (UPDATE box SET
      "outboundEnabled"=$2,"outboundAllowNet"=$3,"outboundDenyNet"=$4,"outboundProxyId"=$5,"outboundProxyUdp"=$6,"updatedAt"=${BOX_MONOTONIC_UPDATED_AT_SQL}
      ${boot ? ",state='started',pending=false" : ''}
      WHERE id=$1 AND clock_timestamp()<to_timestamp($7::double precision/1000)
      RETURNING *) SELECT * FROM saved`,
      [
        box.id,
        policy.mode === 'enabled',
        policy.allow_net.length ? policy.allow_net : null,
        policy.deny_net ?? null,
        key.binding?.registration_id ?? null,
        key.udp === 'proxy',
        deadline,
      ],
    )
    if (!row) throw changed()
    const updated: Box = Object.assign(Object.create(Box.prototype), row)
    updated.assertValid()
    if (boot)
      await tx.query(
        `INSERT INTO box_last_activity ("boxId","lastActivityAt") VALUES ($1,$2)
      ON CONFLICT ("boxId") DO UPDATE SET "lastActivityAt"=excluded."lastActivityAt"`,
        [box.id, updated.updatedAt],
      )
    return updated
  }
}

export async function inspectRoute(runner: Runner, boxId: string): Promise<unknown> {
  if (!readyForProxy(runner) || !runner.apiKey) throw changed()
  try {
    const endpoint = new URL(runner.apiUrl || runner.proxyUrl)
    if (endpoint.protocol !== 'https:' || endpoint.username || endpoint.password || endpoint.search || endpoint.hash)
      throw changed()
    endpoint.pathname =
      endpoint.pathname.replace(/\/$/, '') + '/v1/boxes/' + encodeURIComponent(boxId) + '/network/proxy-proof'
    const response = await fetch(endpoint, {
      method: 'POST',
      redirect: 'error',
      headers: { Authorization: 'Bearer ' + runner.apiKey },
      signal: AbortSignal.timeout(5000),
    })
    if (response.ok) return await response.json()
  } catch {
    // A transport error may carry authorization headers.
  }
  throw new ServiceUnavailableException(
    'Proxy readiness could not be verified. Restart older Boxes on a current V2 Runner.',
  )
}
