/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import type { Box } from '../entities/box.entity'
import type { BoxVolume } from '../dto/box.dto'
import type { ManagedSnapshot, SealedEvidence } from './protected-outbound'
import { validOutboundRevision, validOutboundSnapshot } from './outbound-control'

export type ProtectedBootKey = {
  runner_id: string
  attempt_id: string
  registration_id: string | null
  registration_revision: string | null
  policy: { policy: { mode: 'enabled' | 'disabled'; allow_net: string[] }; revision: string }
}

export type ProtectedBootRoute = {
  scheme: 'http' | 'https' | 'socks5'
  host: string
  port: number
  credential?: { username: string; password: string }
}

export type ProtectedBootReceipt = {
  key: ProtectedBootKey
  epoch: string | null
  generation?: string
  outcome: 'confirmed' | 'retired'
  nativeId?: string
  allocationClosed?: boolean
  noSpawn?: boolean
}

export type ProtectedBootPlacement = {
  box: Box
  image: string
  metadata: Record<string, string>
  nested: boolean
}

export type ProtectedBootCapability = 'supported' | 'unsupported' | 'unverified'
export const PROTECTED_PREPARATION_TIMEOUT_MS = 120_000

export interface ProtectedBootControl {
  supportsProtectedBootstrap(recovery?: boolean, volumeRestart?: boolean): Promise<boolean>
  startProtectedBox(
    boxId: string,
    key: ProtectedBootKey,
    generation: string,
    restart?: boolean,
    restartVolumes?: BoxVolume[],
    placement?: ProtectedBootPlacement,
  ): Promise<ProtectedBootReceipt>
  readProtectedBoot(boxId: string, key: ProtectedBootKey, expectedEpoch?: string): Promise<ProtectedBootReceipt>
  retireProtectedBoot(
    boxId: string,
    key: ProtectedBootKey,
    expectedEpoch?: string,
    onlyUnsettled?: boolean,
  ): Promise<ProtectedBootReceipt>
  removeRetiredEpoch(boxId: string, key: ProtectedBootKey, epoch: string | null): Promise<ProtectedBootReceipt>
  sealProtectedEpoch(boxId: string, key: ProtectedBootKey, epoch: string, generation: string): Promise<SealedEvidence>
  changeProtectedBootGate(
    boxId: string,
    key: ProtectedBootKey,
    epoch: string,
    generation: string,
    action: 'release' | 'seal',
    outbound?: ManagedSnapshot,
  ): Promise<string>
}

export function validBootstrapIntent(value: unknown): boolean {
  if (!value || typeof value !== 'object') return false
  const input = value as Record<string, unknown>
  const key = input.key as ProtectedBootKey | undefined
  if (
    !key ||
    !validOutboundRevision(key.runner_id) ||
    !validOutboundRevision(key.attempt_id) ||
    (input.generation !== undefined && !validOutboundRevision(input.generation)) ||
    !validOutboundSnapshot(key.policy) ||
    (input.claim !== undefined && !validOutboundRevision(input.claim)) ||
    (input.launchDeadlineMs !== undefined &&
      (typeof input.launchDeadlineMs !== 'number' ||
        !Number.isSafeInteger(input.launchDeadlineMs) ||
        input.launchDeadlineMs <= 0)) ||
    (input.epoch !== undefined && !validOutboundRevision(input.epoch)) ||
    (input.restart !== undefined && typeof input.restart !== 'boolean') ||
    (input.retainedProxyRevision !== undefined &&
      (input.retainedProxyRevision !== true || !input.generation || key.registration_id === null))
  )
    return false
  if (input.phase !== undefined || input.generation === undefined) {
    if (
      !['reserved', 'claimed', 'confirmed', 'retiring'].some((phase) => phase === input.phase) ||
      typeof input.startClaimed !== 'boolean' ||
      (input.prepareFingerprint !== undefined &&
        (typeof input.prepareFingerprint !== 'string' || !/^[0-9a-f]{64}$/.test(input.prepareFingerprint))) ||
      (!(input.phase === 'retiring' && !input.startClaimed && input.startFingerprint === undefined) &&
        (typeof input.startFingerprint !== 'string' || !/^[0-9a-f]{64}$/.test(input.startFingerprint))) ||
      (input.nativeId !== undefined && !validOutboundRevision(input.nativeId))
    )
      return false
  }
  if (input.proxyName === null) return key.registration_id === null && key.registration_revision === null
  return (
    (input.generation === undefined ||
      (typeof input.proxyName === 'string' && /^[a-z0-9][a-z0-9-]{0,62}$/.test(input.proxyName))) &&
    validOutboundRevision(key.registration_id) &&
    typeof key.registration_revision === 'string' &&
    /^[1-9][0-9]{0,9}$/.test(key.registration_revision) &&
    Number(key.registration_revision) <= 2147483647
  )
}

export function checkedBootReceipt(
  value: unknown,
  boxId: string,
  expected: ProtectedBootKey,
  expectedEpoch?: string | null,
): ProtectedBootReceipt {
  const response = value as { box_id?: string; receipt?: ProtectedBootReceipt } | null
  const receipt = response?.receipt
  const key = receipt?.key
  const allowNet = key?.policy?.policy?.allow_net
  const expectedAllowNet = expected.policy.policy.allow_net
  if (
    response?.box_id !== boxId ||
    !receipt ||
    !key ||
    key.runner_id !== expected.runner_id ||
    key.attempt_id !== expected.attempt_id ||
    key.registration_id !== expected.registration_id ||
    key.registration_revision !== expected.registration_revision ||
    key.policy?.revision !== expected.policy.revision ||
    key.policy?.policy?.mode !== expected.policy.policy.mode ||
    !Array.isArray(allowNet) ||
    allowNet.length !== expectedAllowNet.length ||
    allowNet.some((rule, index) => rule !== expectedAllowNet[index]) ||
    (receipt.outcome !== 'confirmed' && receipt.outcome !== 'retired') ||
    (expectedEpoch !== undefined && receipt.epoch !== expectedEpoch) ||
    (receipt.generation !== undefined && !validOutboundRevision(receipt.generation)) ||
    (receipt.epoch === null
      ? receipt.outcome !== 'retired'
      : typeof receipt.epoch !== 'string' || !/^[A-Za-z0-9_-]{1,128}$/.test(receipt.epoch))
  ) {
    throw new Error('Runner did not return exact protected bootstrap evidence')
  }
  return {
    key: expected,
    epoch: receipt.epoch,
    outcome: receipt.outcome,
    ...(receipt.generation === undefined ? {} : { generation: receipt.generation }),
    ...(typeof receipt.nativeId === 'string' && receipt.nativeId ? { nativeId: receipt.nativeId } : {}),
    ...(receipt.allocationClosed === true ? { allocationClosed: true } : {}),
    ...(receipt.noSpawn === true ? { noSpawn: true } : {}),
  }
}
