/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */
import { ConflictException, ServiceUnavailableException } from '@nestjs/common'
import { EntityManager } from 'typeorm'
import { isDeepStrictEqual } from 'node:util'
import type { Allocation } from '../outbound-proxy/proxy-boot.store'
import { Runner } from '../entities/runner.entity'
import { readyForProxy, supportsProxy } from '../utils/proxy-runner'
import type { ProxyExchange, ProxyOperation } from '../outbound-proxy/proxy-exchange'
import type { AppliedRoute } from '../outbound-proxy/proxy-route.store'

const unavailable = () => new ServiceUnavailableException('Proxy route was not acknowledged')

function validToken(value: unknown): value is string {
  return typeof value === 'string' && /^[a-zA-Z0-9_-]{1,128}(?![\s\S])/.test(value)
}

// The immutable boot key can describe an initially direct Box even after a
// live switch. Persist only fields from the retirement protocol.
function routeOwner(
  nativeId: string,
  receipt: AppliedRoute & {
    boot?: {
      key: Allocation['key']
      outcome: string
      generation: string
      epoch: string
    }
  },
): Allocation {
  const boot = receipt.boot
  const key = boot?.key
  const rules = key?.policy?.policy
  if (
    !validToken(nativeId) ||
    !validToken(receipt.epoch) ||
    boot?.outcome !== 'confirmed' ||
    boot.epoch !== receipt.epoch ||
    !validToken(boot.generation) ||
    key?.runner_id !== receipt.runner_id ||
    !validToken(key.attempt_id) ||
    !validToken(key.policy?.revision) ||
    !rules ||
    (rules.mode !== 'enabled' && rules.mode !== 'disabled') ||
    !Array.isArray(rules.allow_net) ||
    rules.allow_net.some((entry) => typeof entry !== 'string') ||
    !(
      (key.registration_id === null && key.registration_revision === null) ||
      (validToken(key.registration_id) && validToken(key.registration_revision))
    )
  )
    throw unavailable()
  const identity = {
    runner_id: key.runner_id,
    attempt_id: key.attempt_id,
    registration_id: key.registration_id,
    registration_revision: key.registration_revision,
    policy: {
      revision: key.policy.revision,
      policy: { mode: rules.mode, allow_net: rules.allow_net, ...(rules.udp === 'proxy' ? { udp: rules.udp } : {}) },
    },
  }
  if (!isDeepStrictEqual(key, identity)) throw unavailable()
  return { key, nativeId, generation: boot.generation, epoch: boot.epoch, phase: 'running' }
}

function checkRunner(runner: Runner, cleanup: boolean) {
  if (!runner.apiKey || !(cleanup ? supportsProxy(runner) : readyForProxy(runner))) {
    throw new ConflictException('A capable V2 Runner is required')
  }
}

export class ProxyRouteClient {
  private owner?: Allocation
  supportsUdp = false
  constructor(
    private readonly runner: Runner,
    private readonly boxId: string,
    private readonly exchange: ProxyExchange,
    private readonly cleanup = false,
  ) {}

  async verify(tx: EntityManager): Promise<void> {
    const current = await tx.findOne(Runner, {
      where: { id: this.runner.id },
      lock: { mode: 'pessimistic_read' },
      cache: false,
    })
    if (!current || current.apiKey !== this.runner.apiKey) throw new ConflictException('Runner assignment changed')
    checkRunner(current, this.cleanup)
  }

  async checkSupport(required: string[] = []): Promise<void> {
    const identity = await this.request('probe', {})
    this.supportsUdp = Array.isArray(identity?.operations) && identity.operations.includes('proxy-udp-v1')
    if (
      identity?.runner_id !== this.runner.id ||
      identity.version !== 1 ||
      !Array.isArray(identity.operations) ||
      !identity.operations.includes('live-binding-v1') ||
      !identity.operations.includes('managed-route') ||
      required.some((operation) => !identity.operations.includes(operation))
    ) {
      throw new ConflictException('Upgrade the Runner before live proxy binding')
    }
  }

  async send(command: Record<string, unknown>, epoch?: string): Promise<AppliedRoute> {
    const result = await this.request('managed-route', { runner_id: this.runner.id, epoch, command })
    const receipt = result?.receipt
    if (
      result?.box_id !== this.boxId ||
      !result.native_id ||
      typeof result.native_id !== 'string' ||
      receipt?.runner_id !== this.runner.id ||
      typeof receipt.epoch !== 'string' ||
      !receipt.epoch ||
      (epoch !== undefined && receipt.epoch !== epoch)
    ) {
      throw unavailable()
    }
    const owner = routeOwner(result.native_id, receipt)
    if (this.owner && !isDeepStrictEqual(this.owner, owner)) throw unavailable()
    this.owner = owner
    return { ...receipt, owner }
  }

  async boot(
    operation: 'prepare' | 'start' | 'receipt' | 'release-gate' | 'retire',
    body: object,
    bootstrapKey?: string,
  ) {
    return this.request(operation, body, bootstrapKey)
  }

  private async request(operation: ProxyOperation, body: object, nonce?: string) {
    checkRunner(this.runner, this.cleanup)
    try {
      return await this.exchange.request(this.runner, this.boxId, operation, body, nonce)
    } catch {
      throw unavailable()
    }
  }
}
