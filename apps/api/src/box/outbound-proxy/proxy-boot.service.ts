/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */
import { Injectable, Logger, ServiceUnavailableException } from '@nestjs/common'
import { Cron, CronExpression } from '@nestjs/schedule'
import { createHmac, randomBytes } from 'node:crypto'
import { isDeepStrictEqual } from 'node:util'
import { Box } from '../entities/box.entity'
import { Runner } from '../entities/runner.entity'
import type { BoxStateCause } from '../events/box-state-updated.event'
import { ProxyRouteClient } from '../runner-adapter/proxy-route'
import { toRunnerVolumes } from '../utils/runner-volume-mount-options'
import { BootIntent, ProxyBootStore, validBootToken } from './proxy-boot.store'

// The Runner hashes the exact request bytes before it asks for authorization.
// Only the request digest is stored. The payload may contain inline secrets.
function command(body: object) {
  const key = randomBytes(32)
  return {
    body,
    key: key.toString('base64url'),
    digest: createHmac('sha256', key).update(JSON.stringify(body)).digest('hex'),
  }
}

const unavailable = () => new ServiceUnavailableException('Proxy startup is unconfirmed')

@Injectable()
export class ProxyBootService {
  constructor(private readonly store: ProxyBootStore) {}

  async hasReference(boxId: string) {
    return this.store.hasReference(boxId)
  }

  async stopIfBound(box: Box, runner: Runner, cause?: BoxStateCause) {
    if (!(await this.store.hasReference(box.id))) return false
    const client = new ProxyRouteClient(runner, box.id, this.store.exchange, true)
    const key = await this.store.stopTarget(box.id, runner.id, client)
    const proof = await client.boot('retire', key)
    Object.assign(box, await this.store.stopped(box.id, key, client, proof, cause))
    return true
  }

  async restartIfBound(box: Box, runner: Runner, cause?: BoxStateCause) {
    if (!(await this.store.hasReference(box.id))) return false
    const client = new ProxyRouteClient(runner, box.id, this.store.exchange)
    await client.checkSupport(['restart-volumes', 'start', 'receipt', 'release-gate', 'retire'])
    const intent = await this.store.restart(box, runner, client)
    try {
      await this.start(box, runner, intent, {}, cause)
    } catch {
      Logger.warn('Proxy restart awaiting exact confirmation or retirement', ProxyBootService.name)
    }
    return true
  }

  async dispatchIfReserved(
    box: Box,
    runner: Runner,
    configure: () => Promise<object> | undefined,
    cause?: BoxStateCause,
  ) {
    const intent = await this.store.pending(box.id)
    if (!intent) return false
    if (intent.phase !== 'reserved') return true
    try {
      const configuration = intent.restore ? {} : await configure()
      if (!configuration) throw unavailable()
      await this.start(box, runner, intent, configuration, cause)
    } catch {
      // The durable owner handles uncertain launches, including a lost COMMIT
      // reply. Never feed a generic create failure to ordinary reconciliation.
      Logger.warn('Proxy startup awaiting exact confirmation or retirement', ProxyBootService.name)
    }
    return true
  }

  async start(box: Box, runner: Runner, intent: BootIntent, configuration: object, cause?: BoxStateCause) {
    if (intent.phase !== 'reserved') return
    const { key, generation } = intent
    const client = new ProxyRouteClient(runner, box.id, this.store.exchange)
    const start = command({
      key,
      recovery_generation: generation,
      ...(intent.restart ? { restart: true, restart_volumes: toRunnerVolumes(box.volumes) } : {}),
    })
    let nativeId = intent.nativeId
    if (intent.restart) {
      if (!validBootToken(nativeId)) throw unavailable()
      await this.store.transition(box.id, key, client, 'reserved', { phase: 'prepared', start: start.digest })
    } else {
      const prepare = command(intent.restore ? { key, restore: intent.restore } : { key, configuration })
      await this.store.transition(box.id, key, client, 'reserved', {
        phase: 'armed',
        prepare: prepare.digest,
        start: start.digest,
      })
      const allocate = () => client.boot('prepare', prepare.body, prepare.key)
      const prepared = await allocate().catch((error) => {
        if (!intent.restore || Date.now() >= Date.parse(intent.deadline)) throw error
        return allocate()
      })
      if (prepared?.box_id !== box.id || !validBootToken(prepared.native_id)) throw unavailable()
      nativeId = prepared.native_id
      await this.store.transition(box.id, key, client, 'armed', { phase: 'prepared', nativeId })
    }
    // A lost response is resolved by reading the same attempt, never by
    // starting another guest or falling back to the ordinary create path.
    const result = await client.boot('start', start.body, start.key).catch(() => client.boot('receipt', key))
    const receipt = result?.receipt
    if (
      result?.box_id !== box.id ||
      receipt?.outcome !== 'confirmed' ||
      receipt.nativeId !== nativeId ||
      !isDeepStrictEqual(receipt.key, key) ||
      receipt.generation !== generation ||
      !validBootToken(receipt.epoch)
    )
      throw unavailable()
    const epoch = receipt.epoch
    await this.store.transition(box.id, key, client, 'claimed', { phase: 'opening', epoch })
    const binding = { registration_id: key.registration_id, registration_revision: key.registration_revision, epoch }
    const proof = await client.boot('release-gate', {
      key,
      epoch,
      generation,
      ...(key.policy.policy.udp === 'proxy' ? { outbound: { snapshot: key.policy, binding } } : {}),
    })
    const updated = await this.store.finish(box.id, key, client, proof, cause)
    Object.assign(box, updated)
  }

  @Cron(CronExpression.EVERY_10_SECONDS, { name: 'retire-expired-proxy-boots', waitForCompletion: true })
  async retireExpired() {
    const due = await this.store.expired()
    const results = await Promise.allSettled(
      due.map(async ({ boxId, intent }) => {
        const client = await this.store.retirementClient(boxId, intent.key)
        const proof = await client.boot('retire', intent.key)
        await this.store.retired(boxId, intent.key, client, proof)
      }),
    )
    const failed = results.filter((result) => result.status === 'rejected').length
    if (failed) Logger.warn(`${failed} proxy boots still require cleanup evidence`, ProxyBootService.name)
  }
}
