/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */
import { ConflictException } from '@nestjs/common'
import { isDeepStrictEqual } from 'node:util'
import type { OutboundPolicy } from '../runner-adapter/network-policy'

export type ProxyPolicy = OutboundPolicy & { udp?: 'blocked' | 'proxy' }
export type GateId = { epoch: string; generation: string }
export type ProxyOwner = {
  organization: string
  runner: string
  gate: GateId
  attempt: string
  binding: { epoch: string; registration_id: string } | null
  udp: ProxyPolicy['udp'] | null
}
export type RestoredDisk = { nativeId: string; restoreKey: string }
export type Allocation = {
  disk?: RestoredDisk
  phase: 'running' | 'stopped'
  key: ProxyOwner
  relay?: GateId
}
export type ProxyCaller = { userId: string; keyHash: string | null }
export type ProxyAttempt = {
  caller?: ProxyCaller
  keepRoute?: true
  disk?: RestoredDisk
  phase: 'reserved' | 'granted' | 'release' | 'release_udp' | 'settle_unbind' | 'retire' | 'abort'
  key: ProxyOwner
  previous: string | null
  expected: ProxyPolicy
  policy: ProxyPolicy
  deadline: number
  relay?: GateId
}
export const changed = () => new ConflictException('Proxy operation or Box ownership changed')

function nonempty(value: unknown): value is string {
  return typeof value === 'string' && value.length > 0 && value.length <= 128
}

function record(value: unknown): Record<string, unknown> {
  if (!value || typeof value !== 'object' || Array.isArray(value)) throw changed()
  return value as Record<string, unknown>
}

// Compare positive evidence. Missing nulls, flags or rules are not defaults.
export function checkRoute(value: unknown, expected: ProxyPolicy, allocation?: Allocation) {
  const proof = record(value)
  const gate = record(proof.recovery_gate)
  const { epoch, generation } = gate
  if (!nonempty(epoch) || !nonempty(generation) || !nonempty(proof.attempt)) throw changed()
  const id = { epoch, generation }
  const owner = allocation?.key
  if (
    allocation &&
    (allocation.phase !== 'running' ||
      !owner?.binding ||
      !isDeepStrictEqual(id, owner.gate) ||
      proof.attempt !== owner.attempt)
  )
    throw changed()
  const relay = allocation?.relay
  if (
    !isDeepStrictEqual(gate, { ...id, closed: false, sealed: false, unbind_pending: false }) ||
    !isDeepStrictEqual(proof.policy, expected) ||
    !isDeepStrictEqual(proof.binding, owner?.binding ?? null) ||
    !isDeepStrictEqual(proof.proxy_udp, relay ? { ...relay, phase: 'open' } : null) ||
    (expected.mode === 'enabled' && expected.udp === 'proxy') !== !!relay
  )
    throw changed()
  return { gate: id, attempt: proof.attempt }
}

// A boot starts sealed to traffic. A live switch holds only direct traffic
// after unbind and any newly installed relay until the primary commits.
export function checkInstallation(value: unknown, intent: ProxyAttempt, boot: boolean) {
  const proof = record(value)
  const { key, policy, phase } = intent
  const installing = phase === 'granted'
  const closed = installing && boot
  const unbind_pending = installing && key.binding === null
  if (
    !['granted', 'release', 'release_udp', 'settle_unbind'].includes(phase) ||
    proof.attempt !== key.attempt ||
    !isDeepStrictEqual(proof.binding, key.binding) ||
    !isDeepStrictEqual(proof.policy, policy) ||
    !isDeepStrictEqual(proof.recovery_gate, { ...key.gate, closed, sealed: false, unbind_pending })
  )
    throw changed()
  if (policy.mode !== 'enabled' || policy.udp !== 'proxy') {
    if (proof.proxy_udp !== null) throw changed()
    return undefined
  }
  const udp = record(proof.proxy_udp)
  if (!nonempty(udp.generation)) throw changed()
  const relay = { epoch: key.gate.epoch, generation: udp.generation }
  if (
    (!installing && !isDeepStrictEqual(intent.relay, relay)) ||
    !isDeepStrictEqual(udp, { ...relay, phase: phase === 'release_udp' ? 'open' : 'installed_closed' })
  )
    throw changed()
  return relay
}
