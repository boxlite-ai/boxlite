/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */
import { ForbiddenException, NotFoundException, ServiceUnavailableException } from '@nestjs/common'
import { randomUUID } from 'node:crypto'
import { isDeepStrictEqual } from 'node:util'
import { DataSource, EntityManager } from 'typeorm'
import { Box } from '../entities/box.entity'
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
import { proxyName, proxyPatch } from './proxy-registration.input'
import {
  Allocation,
  changed,
  checkInstallation,
  checkRoute,
  ProxyAttempt,
  ProxyOwner,
  ProxyPolicy,
} from './proxy-proof'

type Change = { proxy: string | null; udp?: ProxyPolicy['udp'] } | { rules: OutboundPolicy; udp?: ProxyPolicy['udp'] }
type Target = { boxId: string; organizationId: string; runnerId: string }
export type Ticket = Target & { attempt: string }
type Payload = (tx: EntityManager, box: Box, runner: Runner, restart: boolean) => Promise<unknown>
type Version = { id: string; revision: number }
type Reference = Version & {
  kind: 'committed' | 'pending'
  purpose: string
  udp: ProxyPolicy['udp']
  runner: string
  epoch: string
  attempt: string
  intent: Allocation | ProxyAttempt
}
type Publish = (box: Box, previous: Box) => Promise<void>

const denied = () => new ForbiddenException('Proxy grant refused')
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

async function references(tx: EntityManager, boxId: string) {
  const rows: Reference[] = await tx.query(
    `SELECT kind,purpose,udp,registration_id AS id,revision,runner_id AS runner,
    runtime_epoch AS epoch,attempt_id AS attempt,intent FROM outbound_proxy_reference WHERE box_id=$1 FOR UPDATE`,
    [boxId],
  )
  for (const ref of rows) {
    // A preview reference cannot prove either a binding or a direct route.
    if (ref.kind !== 'pending' && ref.kind !== 'committed') throw changed()
    const key = ref.intent?.key
    if (
      !key ||
      (key.binding ? key.udp !== ref.udp : key.udp !== null || ref.udp !== 'blocked') ||
      key.runner !== ref.runner ||
      key.gate?.epoch !== ref.epoch ||
      key.attempt !== ref.attempt ||
      (key.binding &&
        (key.binding.epoch !== ref.epoch ||
          key.binding.registration_id !== ref.id ||
          key.binding.registration_revision !== String(ref.revision))) ||
      ref.purpose === 'legacy'
    )
      throw changed()
  }
  return rows
}

async function versionFor(tx: EntityManager, org: string, name: string): Promise<Version> {
  const [version] = await tx.query(
    `SELECT id,current_revision AS revision FROM outbound_proxy_registration
    WHERE organization_id=$1 AND name=$2 FOR SHARE`,
    [org, proxyName(name)],
  )
  if (!version) throw new NotFoundException('Proxy registration not found')
  return version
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
  return isDeepStrictEqual(rulesOf(intent.expected), rulesOf(intent.policy)) ? { ...intent, policy: null } : intent
}

async function reserve(
  tx: EntityManager,
  target: Target,
  version: Version,
  intent: ProxyAttempt,
  boot: boolean,
): Promise<Ticket> {
  const { key } = intent
  await tx.query(
    `INSERT INTO outbound_proxy_reference
    (organization_id,box_id,kind,registration_id,revision,runner_id,runtime_epoch,attempt_id,purpose,udp,intent,retry_at)
    VALUES ($1,$2,'pending',$3,$4,$5,$6,$7,$8,$9,$10,clock_timestamp())`,
    [
      target.organizationId,
      target.boxId,
      version.id,
      version.revision,
      target.runnerId,
      key.gate.epoch,
      key.attempt,
      boot ? 'bootstrap' : 'update',
      key.udp ?? 'blocked',
      storedAttempt(intent),
    ],
  )
  return { ...target, attempt: key.attempt }
}

const bindingFor = (version: Version, epoch: string) => ({
  epoch,
  registration_id: version.id,
  registration_revision: String(version.revision),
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

  async waitForUpdate(ticket: Ticket, runner: Runner, unbind: boolean) {
    const deadline = Date.now() + 30000
    while (Date.now() < deadline) {
      // A pending row only delays verification. Only the locked read can confirm the change.
      const [pending] = await this.db.query(
        "SELECT 1 FROM outbound_proxy_reference WHERE box_id=$1 AND kind='pending' AND attempt_id=$2",
        [ticket.boxId, ticket.attempt],
      )
      if (pending) {
        await new Promise((resolve) => setTimeout(resolve, 150))
        continue
      }
      const status = await this.db.transaction(async (tx) => {
        const box = await lockBox(tx, ticket)
        requireAdmission(box, false)
        const rows = await references(tx, ticket.boxId)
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
    target: Target,
    selection: string | undefined,
    udp: ProxyPolicy['udp'] = 'blocked',
  ) {
    const box = await lockBox(tx, target)
    requireAdmission(box, true)
    if (!this.cipher.keyIds.length) throw denied()
    requirePolicySupport(await runnerFor(tx, target.runnerId), policyOf(box))
    const rows = await references(tx, box.id)
    const stopped = rows.find((r) => r.kind === 'committed')
    if (rows.some((r) => r.kind !== 'committed')) throw changed()
    let version: Version
    if (stopped) {
      if (
        selection !== undefined ||
        stopped.intent.phase !== 'stopped' ||
        stopped.runner !== target.runnerId ||
        stopped.intent.key.organization !== box.organizationId ||
        !stopped.intent.key.binding
      )
        throw changed()
      version = stopped
    } else {
      if (selection === undefined) throw changed()
      version = await versionFor(tx, box.organizationId, selection)
    }
    const preference = stopped?.intent.key.udp ?? udp
    const attempt = randomUUID()
    const gate = { epoch: randomUUID(), generation: attempt }
    const key: ProxyOwner = {
      organization: box.organizationId,
      runner: target.runnerId,
      attempt,
      gate,
      binding: bindingFor(version, gate.epoch),
      udp: preference,
    }
    const expected = policyOf(box, stopped?.intent as Allocation | undefined)
    return reserve(
      tx,
      target,
      version,
      {
        key,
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
  async reserveUpdate(target: Target, change: Change, proof: unknown) {
    return this.db.transaction(async (tx) => {
      const box = await lockBox(tx, target)
      requireAdmission(box, false)
      if (!this.cipher.keyIds.length) throw denied()
      const runner = await runnerFor(tx, target.runnerId)
      requirePolicySupport(runner, policyOf(box))
      const rows = await references(tx, box.id)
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
      const version =
        'proxy' in change && change.proxy !== null ? await versionFor(tx, box.organizationId, change.proxy) : current
      if (!version) throw changed()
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
        binding: unbind ? null : bindingFor(version, gate.epoch),
        udp,
      }
      return reserve(
        tx,
        target,
        version,
        { key, previous, expected, policy, phase: 'reserved', deadline: Date.now() + 30000 },
        false,
      )
    })
  }

  // Ordinary completions and reconciliation never stand in for an
  // installation or stop receipt. Native destruction can follow a proven
  // stop, but its reference stays pinned through successful deletion.
  async blocksOrdinaryLifecycle(boxId: string, destroyRunner?: string): Promise<boolean> {
    const rows = await this.db.query(
      `SELECT 1 FROM outbound_proxy_reference p JOIN box b ON b.id=p.box_id
       WHERE p.box_id=$1 AND NOT COALESCE((
         $2::text IS NOT NULL AND p.kind='committed' AND p.runner_id=$2
         AND b."runnerId"::text=p.runner_id AND b."desiredState"='destroyed'
         AND b.state IN ('stopped','destroying','error') AND p.intent->>'phase'='stopped'
       ),false) LIMIT 1`,
      [boxId, destroyRunner ?? null],
    )
    return rows.length > 0
  }

  async ownsLifecycle(candidate: Box) {
    const target = { boxId: candidate.id, runnerId: candidate.runnerId, organizationId: candidate.organizationId }
    return this.db.transaction(async (tx) => {
      const box = await lockBox(tx, target)
      const refs = await references(tx, box.id)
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
    })
  }

  async poll(runnerId: string, token: string): Promise<Ticket | undefined> {
    if (!token) throw denied()
    return this.db.transaction(async (tx) => {
      await runnerFor(tx, runnerId, token, true)
      // Retry time chooses a candidate only. Neither this result nor a cached
      // notification authorizes access to the credentials.
      const [ticket] = await tx.query(
        `WITH candidate AS (
        SELECT box_id FROM outbound_proxy_reference WHERE kind='pending' AND runner_id=$1
        AND retry_at <= clock_timestamp() ORDER BY retry_at,box_id LIMIT 1 FOR UPDATE SKIP LOCKED
      ), due AS (
        UPDATE outbound_proxy_reference r SET retry_at=clock_timestamp()+interval '2 seconds'
        FROM candidate c WHERE r.box_id=c.box_id AND r.kind='pending'
        RETURNING r.box_id AS "boxId", r.organization_id AS "organizationId",r.runner_id AS "runnerId",r.attempt_id AS attempt
      ) SELECT * FROM due`,
        [runnerId],
      )
      if (ticket) return ticket
      const [stop] = await tx.query(
        `SELECT p.box_id AS "boxId",p.organization_id AS "organizationId",p.runner_id AS "runnerId",p.attempt_id AS attempt
         FROM outbound_proxy_reference p JOIN box b ON p.box_id=b.id
         WHERE p.runner_id=$1 AND p.kind='committed' AND b."runnerId"::text=p.runner_id AND b."desiredState" IN ('stopped','destroyed')
         AND b.state IN ('started','stopping') AND p.intent->>'phase'='running'
         AND NOT EXISTS (SELECT 1 FROM outbound_proxy_reference q WHERE q.box_id=b.id AND q.kind='pending')
         ORDER BY b."updatedAt" LIMIT 1`,
        [runnerId],
      )
      return stop
    })
  }

  private async pending(tx: EntityManager, ticket: Ticket, token: string, box: Box, rows: Reference[]) {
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
    const runner = await runnerFor(tx, ticket.runnerId, token, retiring)
    if (!retiring) {
      requirePolicySupport(runner, intent.expected)
      requirePolicySupport(runner, intent.policy)
      requireAdmission(box, boot)
      const current = rows.find((r) => r.kind === 'committed')
      const predecessor = current?.intent as Allocation | undefined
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
      if (!this.cipher.keyIds.length) throw denied()
    }
    return { box, intent, boot, retiring }
  }

  private async save(tx: EntityManager, box: Box, intent: ProxyAttempt) {
    await tx.query(
      `UPDATE outbound_proxy_reference SET intent=$2,retry_at=clock_timestamp()
      WHERE box_id=$1 AND kind='pending' AND attempt_id=$3`,
      [box.id, storedAttempt(intent), intent.key.attempt],
    )
  }

  async authorize(ticket: Ticket, token: string, prepare?: Payload) {
    return this.db.transaction(async (tx) => {
      if (!token) throw denied()
      const locked = await lockBox(tx, ticket)
      const pins = await references(tx, ticket.boxId)
      if ([BoxDesiredState.STOPPED, BoxDesiredState.DESTROYED].includes(locked.desiredState)) {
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
          return { operation: 'stop', owner: pin.intent.key }
        }
      }
      const { box, intent, boot, retiring } = await this.pending(tx, ticket, token, locked, pins)
      const { key, phase, previous, expected, policy } = intent
      if (retiring) {
        await this.save(tx, box, { ...intent, phase: 'retire' })
        const predecessor = (await references(tx, box.id)).find((r) => r.kind === 'committed')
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
          preserve: previous !== null,
          predecessor: intent.disk ? null : (predecessor?.intent.key ?? null),
        }
      }
      if (phase === 'release' || phase === 'release_udp' || phase === 'settle_unbind')
        return {
          operation: 'gate',
          owner: key,
          action: phase,
          relay: phase === 'release_udp' ? intent.relay : undefined,
        }
      if (phase !== 'reserved' && phase !== 'granted') throw changed()
      // Never reapply an expired switch. The same installed attempt can
      // still be proved after a lost reply, without disclosing credentials.
      if (intent.deadline <= Date.now()) return { operation: 'inspect' }
      const payload =
        boot && prepare
          ? await prepare(tx, box, await runnerFor(tx, ticket.runnerId, token), previous !== null)
          : undefined
      if (Date.now() >= intent.deadline) throw changed()
      const route = await this.route(tx, key)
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
  }

  private async route(tx: EntityManager, key: ProxyOwner) {
    if (!key.binding) return null
    const [version] = await tx.query(
      `SELECT registration_id AS id,organization_id AS "organizationId",revision,url,envelope
      FROM outbound_proxy_revision WHERE organization_id=$1 AND registration_id=$2 AND revision=$3 FOR SHARE`,
      [key.organization, key.binding.registration_id, key.binding.registration_revision],
    )
    if (!version || proxyPatch({ url: version.url }).url !== version.url) throw changed()
    const url = new URL(version.url)
    const scheme = url.protocol.slice(0, -1)
    return {
      binding: key.binding,
      scheme,
      host: url.hostname.replace(/^\[|\]$/g, ''),
      port: Number(url.port || (scheme === 'socks5' ? 1080 : scheme === 'https' ? 443 : 80)),
      credential: version.envelope ? this.cipher.open(version.envelope, version) : undefined,
      doh_url: 'https://cloudflare-dns.com/dns-query',
      doh_address: '1.1.1.1:443',
    }
  }

  async confirm(ticket: Ticket, token: string, proof: unknown) {
    const result = await this.db.transaction(async (tx) => {
      if (!token) throw denied()
      const locked = await lockBox(tx, ticket)
      const pins = await references(tx, locked.id)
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
      const relay = checkInstallation(proof, intent, boot)
      const { phase, key, policy } = intent
      if (boot && phase === 'granted') {
        await this.save(tx, box, { ...intent, relay, phase: 'release' })
        return { status: 'release' as const }
      }
      let updated: Box | undefined
      if (!boot && phase === 'granted') {
        updated = await this.write(tx, box, policy, false)
      }
      if (!key.binding && phase === 'granted') {
        await this.save(tx, box, { ...intent, phase: 'settle_unbind' })
        return { status: 'settle_unbind' as const, box, updated }
      }
      if (relay && phase !== 'release_udp') {
        await this.save(tx, box, { ...intent, relay, phase: 'release_udp' })
        return { status: 'release_udp' as const, box, updated }
      }
      if (boot) updated = await this.write(tx, box, policy, true)
      await tx.query(`DELETE FROM outbound_proxy_reference WHERE box_id=$1 AND kind='committed'`, [box.id])
      if (!key.binding) {
        await tx.query(`DELETE FROM outbound_proxy_reference WHERE box_id=$1 AND kind='pending'`, [box.id])
      } else {
        const allocation: Allocation = { phase: 'running', key, relay }
        const [saved] = await tx.query(
          `WITH installed AS (UPDATE outbound_proxy_reference
          SET kind='committed',intent=$2,retry_at=NULL WHERE box_id=$1 AND kind='pending'
          AND attempt_id=$3 AND (NOT $4::boolean OR clock_timestamp()<to_timestamp($5::double precision/1000))
          RETURNING box_id) SELECT * FROM installed`,
          [box.id, allocation, key.attempt, boot, intent.deadline],
        )
        if (!saved) throw changed()
      }
      return { status: 'confirmed' as const, box, updated }
    })
    if (result.updated) await this.publish(result.updated, result.box)
    return result.status
  }

  // Only a retirement receipt can discard an expired boot. A stopped disk
  // and its prior pin remain available for another authorized restart.
  async retired(ticket: Ticket, token: string, proof: unknown) {
    const { box, updated } = await this.db.transaction(async (tx) => {
      const locked = await lockBox(tx, ticket)
      const rows = await references(tx, locked.id)
      const { box, intent, boot } = await this.pending(tx, ticket, token, locked, rows)
      const restart = intent.previous !== null
      const expected = {
        box_id: box.id,
        owner: intent.key,
        outcome: 'retired',
        ...(restart ? { preserved: true } : { removed: true, volumes_removed: true }),
      }
      if (
        !boot ||
        intent.phase !== 'retire' ||
        !isDeepStrictEqual(proof, expected) ||
        ![BoxState.UNKNOWN, BoxState.STARTING, BoxState.CREATING, BoxState.RESTORING].includes(box.state)
      )
        throw changed()
      const old = rows.find((r) => r.kind === 'committed')
      if (
        restart
          ? !old ||
            old.attempt !== intent.previous ||
            old.runner !== ticket.runnerId ||
            old.intent.phase !== 'stopped' ||
            !isDeepStrictEqual(old.intent.disk, intent.disk)
          : !!old
      )
        throw changed()
      const [row] = await tx.query(
        `WITH terminal AS (UPDATE box SET
        state=$2,pending=$4,"desiredState"=$3,"updatedAt"=${BOX_MONOTONIC_UPDATED_AT_SQL}
        WHERE id=$1 RETURNING *) SELECT * FROM terminal`,
        [
          box.id,
          restart ? BoxState.STOPPED : BoxState.ERROR,
          box.desiredState === BoxDesiredState.DESTROYED
            ? box.desiredState
            : restart
              ? BoxDesiredState.STOPPED
              : box.desiredState,
          box.desiredState === BoxDesiredState.DESTROYED,
        ],
      )
      const updated: Box = Object.assign(Object.create(Box.prototype), row)
      updated.assertValid()
      await tx.query("DELETE FROM outbound_proxy_reference WHERE box_id=$1 AND kind='pending' AND attempt_id=$2", [
        box.id,
        ticket.attempt,
      ])
      return { box, updated }
    })
    await this.publish(updated, box)
  }

  async stopped(target: Target, token: string, proof: unknown) {
    if (!token) throw denied()
    const { box, updated } = await this.db.transaction(async (tx) => {
      const box = await lockBox(tx, target)
      await runnerFor(tx, target.runnerId, token, true)
      const rows = await references(tx, box.id)
      const [pin] = rows
      if (
        rows.length !== 1 ||
        pin.kind !== 'committed' ||
        pin.runner !== target.runnerId ||
        pin.intent.phase !== 'running' ||
        !pin.intent.key.binding ||
        pin.intent.key.organization !== target.organizationId ||
        ![BoxState.STARTED, BoxState.STOPPING].includes(box.state) ||
        ![BoxDesiredState.STOPPED, BoxDesiredState.DESTROYED].includes(box.desiredState) ||
        !isDeepStrictEqual(proof, { box_id: box.id, owner: pin.intent.key, outcome: 'stopped' })
      )
        throw changed()
      const [row] = await tx.query(
        `WITH terminal AS (UPDATE box SET state='stopped',pending=("desiredState"='destroyed'),
        "updatedAt"=${BOX_MONOTONIC_UPDATED_AT_SQL}
        WHERE id=$1 RETURNING *) SELECT * FROM terminal`,
        [box.id],
      )
      const updated: Box = Object.assign(Object.create(Box.prototype), row)
      updated.assertValid()
      await tx.query(`UPDATE outbound_proxy_reference SET intent=$2 WHERE box_id=$1 AND kind='committed'`, [
        box.id,
        { key: pin.intent.key, phase: 'stopped' },
      ])
      return { box, updated }
    })
    await this.publish(updated, box)
  }

  private async write(tx: EntityManager, box: Box, policy: ProxyPolicy, boot: boolean): Promise<Box> {
    const [row] = await tx.query(
      `WITH saved AS (UPDATE box SET
      "outboundEnabled"=$2,"outboundAllowNet"=$3,"outboundDenyNet"=$4,"updatedAt"=${BOX_MONOTONIC_UPDATED_AT_SQL}
      ${boot ? ",state='started',pending=false" : ''} WHERE id=$1 RETURNING *) SELECT * FROM saved`,
      [box.id, policy.mode === 'enabled', policy.allow_net.length ? policy.allow_net : null, policy.deny_net ?? null],
    )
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
