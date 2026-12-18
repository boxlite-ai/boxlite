/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */
import { ConflictException, Injectable, Logger, ServiceUnavailableException } from '@nestjs/common'
import { Cron, CronExpression } from '@nestjs/schedule'
import { isDeepStrictEqual } from 'node:util'
import { DataSource, EntityManager } from 'typeorm'
import { Box } from '../entities/box.entity'
import { Runner } from '../entities/runner.entity'
import { ProxyRouteClient } from '../runner-adapter/proxy-route'
import { ProxyCredentialCipher } from './proxy-credential-cipher'
import { ProxyExchange } from './proxy-exchange'
import { proxyPatch } from './proxy-registration.input'
import { Binding, forwardsUdp, ProxyRouteStore, Rotation, RouteAttempt, RouteChange } from './proxy-route.store'

const conflict = () => new ConflictException('Proxy route owner or version changed')

@Injectable()
export class ProxyRouteService {
  private readonly routes: ProxyRouteStore

  constructor(
    private readonly db: DataSource,
    private readonly cipher: ProxyCredentialCipher,
    private readonly exchange: ProxyExchange,
  ) {
    this.routes = new ProxyRouteStore(db)
  }

  async verifyPoll(
    boxId: string,
    runnerId: string,
    body: string,
    stage: 'poll' | 'grant' | 'complete',
    verify: (tx: EntityManager) => Promise<Runner>,
  ) {
    const { runner_id, epoch, command } = JSON.parse(body)
    if (runner_id !== runnerId) throw conflict()
    if (stage === 'grant' && !this.cipher.keyIds.length && !['inspect', 'retire_prepared'].includes(command.operation))
      throw new ServiceUnavailableException('Proxy registry unavailable')
    const attempt = await this.routes.verifyPoll(boxId, runnerId, epoch, command, stage, verify)
    if (!attempt || stage !== 'grant') return { epoch }
    const { organizationId, update } = attempt
    const material = await this.routes.authorize(attempt, async (tx) => {
      await verify(tx)
      return {
        route: await proxyMaterial(this.cipher, tx, organizationId, update.candidate.binding),
        predecessor_route: await proxyMaterial(this.cipher, tx, organizationId, update.predecessor.binding),
      }
    })
    return { epoch, applied_command: { operation: 'apply', attempt_id: update.attempt_id, ...material } }
  }

  @Cron(CronExpression.EVERY_10_SECONDS, { name: 'rotate-bound-proxies', waitForCompletion: true })
  async rotate(): Promise<void> {
    if (!this.cipher.keyIds.length) return
    const due = await this.routes.claimRotations()
    const results = await Promise.allSettled(
      due.map(async (rotation) => {
        const box = await this.db.manager.findOneByOrFail(Box, {
          id: rotation.box_id,
          organizationId: rotation.organization_id,
        })
        await this.replace(box, rotation.organization_id, { proxy: rotation.name }, rotation)
      }),
    )
    const failed = results.filter((result) => result.status === 'rejected').length
    if (failed) Logger.warn(`${failed} proxy rotations still pending`, ProxyRouteService.name)
  }

  async replace(box: Box, organizationId: string, change: RouteChange, rotation?: Rotation): Promise<Box> {
    if (!this.cipher.keyIds.length) throw new ServiceUnavailableException('Proxy registry unavailable')
    if (!box.runnerId || box.organizationId !== organizationId) throw conflict()
    const runner = await this.db.manager.findOneBy(Runner, { id: box.runnerId })
    if (!runner) throw conflict()
    const client = new ProxyRouteClient(runner, box.id, this.exchange)
    const verify = (tx: EntityManager) => client.verify(tx)
    await client.checkSupport('udp' in change && change.udp === 'proxy' ? ['proxy-udp-v1'] : [])
    // The read outside the lock is just a hint. Reservation verifies the
    // assignment, live status and pinned version again under the Box lock.
    const [pin] = await this.db.query(
      "SELECT runtime_epoch FROM outbound_proxy_reference WHERE organization_id = $1 AND box_id = $2 AND kind = 'committed'",
      [organizationId, box.id],
    )
    const inspect = { operation: 'inspect' }
    const observed = await client.send(inspect, pin?.runtime_epoch)
    const epoch = observed.epoch
    const owner = { organizationId, boxId: box.id, runnerId: runner.id, epoch }
    const attempt = await this.routes.reserve(
      owner,
      change,
      async (tx) => {
        await verify(tx)
        return { ...observed, proxy_udp_supported: client.supportsUdp && observed.proxy_udp_supported === true }
      },
      rotation,
    )
    const { update } = attempt
    const prepared = await client.send({ operation: 'prepare', update }, epoch)
    if (
      prepared.pending_attempt !== update.attempt_id ||
      prepared.ordinary_pending !== false ||
      prepared.unbind_settlement !== null ||
      !isDeepStrictEqual(prepared.durable, update.predecessor) ||
      !isDeepStrictEqual(prepared.installed, update.predecessor)
    )
      throw conflict()

    // The owner requests material under its local lease. No proxy secret
    // travels through the exchange or the ordinary job table.
    const receipt = await client
      .send({ operation: 'apply', attempt_id: update.attempt_id }, epoch)
      .catch(() => client.send(inspect, epoch))
    const result = await this.routes.confirm(attempt, receipt, verify)
    if (!update.candidate.binding) await this.release(attempt, client)
    if (forwardsUdp(update.candidate.snapshot.policy)) await this.releaseUdp(attempt, client)
    return result
  }

  @Cron(CronExpression.EVERY_10_SECONDS, { name: 'retry-proxy-unbind', waitForCompletion: true })
  async retryUnbind(): Promise<void> {
    if (!this.cipher.keyIds.length) return
    const due = await this.routes.claimReleases()
    const udp = await this.routes.claimUdp()
    const unresolved = await this.routes.claimUnresolved()
    const results = await Promise.allSettled(
      [...due, ...unresolved, ...udp].map(async (attempt) => {
        const runner = await this.db.manager.findOneBy(Runner, { id: attempt.runnerId })
        if (!runner) throw conflict()
        const client = new ProxyRouteClient(runner, attempt.boxId, this.exchange)
        await client.checkSupport()
        if (udp.includes(attempt)) return this.releaseUdp(attempt, client)
        if (unresolved.includes(attempt)) {
          const outcome = await this.routes.reconcile(
            attempt,
            (tx) => client.verify(tx),
            (command) => client.send(command, attempt.epoch),
          )
          if (outcome === 'udp') return this.releaseUdp(attempt, client)
          if (outcome !== 'release') return
        }
        await this.release(attempt, client)
      }),
    )
    const failed = results.filter((result) => result.status === 'rejected').length
    if (failed) Logger.warn(`${failed} proxy route updates still pending`, ProxyRouteService.name)
  }

  private async releaseUdp(attempt: RouteAttempt, client: ProxyRouteClient) {
    if (!client.supportsUdp) throw conflict()
    await this.routes.releaseUdp(
      attempt,
      (tx) => client.verify(tx),
      (command) => client.send(command, attempt.epoch),
    )
  }

  private async release(attempt: RouteAttempt, client: ProxyRouteClient) {
    const verify = (tx: EntityManager) => client.verify(tx)
    const release = await this.routes.pendingUnbind(attempt, verify)
    if (!release || !isDeepStrictEqual(release.update, attempt.update)) throw conflict()
    const settled = await client.send(
      {
        operation: 'settle_unbind',
        attempt_id: release.update.attempt_id,
        revision: release.update.candidate.snapshot.revision,
      },
      release.epoch,
    )
    await this.routes.settleUnbind(release, settled, verify)
  }
}

export async function proxyMaterial(
  cipher: ProxyCredentialCipher,
  tx: EntityManager,
  organizationId: string,
  binding: Pick<Binding, 'registration_id' | 'registration_revision'> | null,
) {
  if (!binding) return null
  const [version] = await tx.query(
    `SELECT registration_id AS id, organization_id AS "organizationId", revision, url, envelope
       FROM outbound_proxy_revision WHERE organization_id = $1 AND registration_id = $2 AND revision = $3 FOR SHARE`,
    [organizationId, binding.registration_id, binding.registration_revision],
  )
  if (!version || proxyPatch({ url: version.url }).url !== version.url) throw conflict()
  const url = new URL(version.url)
  const scheme = url.protocol.slice(0, -1)
  return {
    binding,
    scheme,
    host: url.hostname.replace(/^\[|\]$/g, ''),
    port: Number(url.port || (scheme === 'socks5' ? 1080 : scheme === 'https' ? 443 : 80)),
    credential: version.envelope ? cipher.open(version.envelope, version) : undefined,
  }
}
