// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0-only

import { BadRequestException, ConflictException, NotFoundException } from '@nestjs/common'
import { createHash, randomUUID } from 'node:crypto'
import { isIPv4 } from 'node:net'
import { isDeepStrictEqual } from 'node:util'
import type { EntityManager } from 'typeorm'
import { z } from 'zod'
import { Runner } from '../entities/runner.entity'
import { RunnerState } from '../enums/runner-state.enum'
import type { RunnerContext } from '../../common/interfaces/runner-context.interface'
import { lockCompleteRunner } from './outbound-policy.store'

const digest = z.string().regex(/^[0-9a-f]{64}$/)
const proof = z.strictObject({
  version: z.string().min(1).max(128),
  runner_sha256: digest,
  runtime_sha256: digest,
  token_sha256: digest,
})

export function readRunnerReadiness(input: unknown) {
  const parsed = proof.nullable().safeParse(input)
  if (!parsed.success) throw new BadRequestException('Invalid managed Runner readiness')
  return parsed.data
}

const resourceId = z.string().regex(/^[0-9]{1,20}$/)
const gcpName = z.string().regex(/^[a-z0-9-]{1,63}$/)
const writer = z.strictObject({
  provider: z.literal('gcp'),
  project: gcpName,
  zone: gcpName,
  instanceId: resourceId,
  workDiskIds: z.array(resourceId).min(1).max(16),
})
const installation = proof.extend({ writer: writer.optional(), fence: z.uuid().nullable().default(null) })
const installationRequest = z.strictObject({
  fence: z.uuid(),
  host: z.string().refine((host) => isIPv4(host) && /^(10\.|172\.(1[6-9]|2\d|3[01])\.|192\.168\.)/.test(host)),
  version: z.string().min(1).max(128),
  writer: writer.optional(),
})
const pendingInstallation = z.strictObject({
  request: installationRequest,
  keyHash: digest,
})

function runnerKeyHash(runner: Runner) {
  return createHash('sha256').update(runner.apiKey).digest('hex')
}

export function pendingRunnerInstallation(runner: Runner) {
  const pending = pendingInstallation.safeParse(runner.completeOutboundInstallation)
  if (
    !pending.success ||
    pending.data.keyHash !== runnerKeyHash(runner) ||
    pending.data.request.fence !== runner.completeOutboundFence
  )
    return null
  return pending.data.request
}

export async function measureRunnerInstallation(runner: Runner, input: unknown) {
  const parsed = installationRequest.safeParse(input)
  if (!parsed.success) throw new BadRequestException('Invalid managed GCP Runner installation request')
  const expected = parsed.data
  const origin = `http://${expected.host}:3003`
  if (runner.apiUrl !== origin || runner.state !== RunnerState.READY) {
    throw new ConflictException('Runner has not reported health from the installed GCP host')
  }
  const signal = AbortSignal.timeout(8_000)
  try {
    const response = await fetch(`${origin}/v1/runner/complete-outbound/readiness`, {
      headers: { Authorization: `Bearer ${runner.apiKey}` },
      redirect: 'error',
      signal,
    })
    if (response.ok) {
      const reader = response.body?.getReader()
      const chunks: Uint8Array[] = []
      let bytes = 0
      try {
        if (reader)
          for (;;) {
            const { value, done } = await reader.read()
            if (done) break
            bytes += value.length
            if (bytes > 1024) throw new Error('Runner installation measurement exceeds its bound')
            chunks.push(value)
          }
        const measured = proof.parse(JSON.parse(Buffer.concat(chunks).toString('utf8')))
        if (measured.version === expected.version) {
          return { ...measured, fence: expected.fence, writer: runner.apiVersion === '2' ? expected.writer : undefined }
        }
      } finally {
        await reader?.cancel().catch(() => undefined)
        reader?.releaseLock()
      }
    } else await response.body?.cancel().catch(() => undefined)
  } catch {
    // The observed endpoint might still be starting its new Runner.
  }
  throw new ConflictException('Runner did not confirm the expected installation')
}

function fingerprint(value: z.infer<typeof proof>) {
  return `sha256:${value.runner_sha256}:${value.runtime_sha256}`
}

/** The Runner row is locked first, before updating the corresponding enrollment. */
async function lockedRunner(manager: EntityManager, runnerId: string) {
  return manager.findOne(Runner, { where: { id: runnerId }, lock: { mode: 'pessimistic_write' } })
}

export async function fenceRunnerInstallation(manager: EntityManager, runnerId: string, fence: string) {
  const runner = await lockedRunner(manager, runnerId)
  if (!runner) throw new NotFoundException('Runner does not exist')
  if (runner.state === RunnerState.DECOMMISSIONED) throw new ConflictException('Runner is decommissioned')
  if (runner.completeOutboundFence === fence || runner.completeOutboundFence === null) {
    const settled = pendingInstallation.safeParse(runner.completeOutboundInstallation)
    if (settled.success && settled.data.request.fence === fence && settled.data.keyHash === runnerKeyHash(runner)) {
      return 'settled'
    }
  }
  if (runner.completeOutboundFence === fence && !runner.completeOutboundInstallation) return 'writing'
  if (runner.completeOutboundFence && !runner.completeOutboundInstallation) {
    throw new ConflictException('Another rollout still owns the Runner installation fence')
  }
  if (runner.completeOutboundFence === fence) throw new ConflictException('Runner credential changed during rollout')
  await manager.update(Runner, runnerId, { completeOutboundFence: fence, completeOutboundInstallation: null })
  return 'writing'
}

export async function recordSettledRunnerAssignment(manager: EntityManager, runnerId: string, input: unknown) {
  const parsed = installationRequest.safeParse(input)
  if (!parsed.success) throw new BadRequestException('Invalid managed GCP Runner installation request')
  const runner = await lockedRunner(manager, runnerId)
  if (!runner) throw new NotFoundException('Runner does not exist')
  if (runner.state === RunnerState.DECOMMISSIONED) throw new ConflictException('Runner is decommissioned')
  const settled = { request: parsed.data, keyHash: runnerKeyHash(runner) }
  if (
    (runner.completeOutboundFence === null || runner.completeOutboundFence === parsed.data.fence) &&
    isDeepStrictEqual(runner.completeOutboundInstallation, settled)
  )
    return
  if (runner.completeOutboundFence !== parsed.data.fence || runner.completeOutboundInstallation) {
    throw new ConflictException('Runner installation fence changed')
  }
  await manager.update(Runner, runnerId, { completeOutboundInstallation: settled })
}

export async function runnerInstallationStatus(manager: EntityManager, runnerId: string) {
  await lockCompleteRunner(manager, runnerId)
  const [status] = await manager.query(
    `SELECT r."completeOutboundFence" AS fence,
      (r.state = 'ready' AND NOT r.unschedulable AND NOT r.draining
       AND r."completeOutboundFence" IS NULL AND r."apiVersion" IN ('0', '2') AND EXISTS (
         SELECT 1 FROM complete_outbound_runner_enrollment e WHERE e.runner_id = r.id
           AND e.expires_at > clock_timestamp()
           AND e.runner_key_sha256 = encode(sha256(convert_to(r."apiKey", 'UTF8')), 'hex')
           AND e.protected_checkpoint_retirement IS NULL
       )) AS ready,
      EXISTS (SELECT 1 FROM "job" j WHERE j."runnerId" = r.id::text AND
        ((j.type = 'CREATE_COMPLETE_OUTBOUND_BOX' AND j.status = 'IN_PROGRESS' AND j."completedAt" IS NULL)
          OR (j.type IN ('EXPORT_PROTECTED_CHECKPOINT','UPLOAD_PROTECTED_CHECKPOINT','IMPORT_PROTECTED_CHECKPOINT')
            AND (j."completedAt" IS NULL OR j."checkpointCleanupRequired"))))
      OR EXISTS (SELECT 1 FROM "box" b WHERE b."runnerId" = r.id AND
        (b."completeOutboundControl" ->> 'pending' IS NOT NULL
          OR b."completeOutboundControl" ->> 'finalization' IS NOT NULL)) AS busy
     FROM "runner" r WHERE r.id = $1`,
    [runnerId],
  )
  if (!status) throw new NotFoundException('Runner does not exist')
  return status as { fence: string | null; ready: boolean; busy: boolean }
}

export async function recordRunnerInstallation(
  manager: EntityManager,
  runnerId: string,
  input: unknown,
  measuredRunner?: Runner,
) {
  const parsed = installation.safeParse(input)
  if (!parsed.success) throw new BadRequestException('Invalid managed Runner installation')
  const evidence = parsed.data
  const runner = await lockedRunner(manager, runnerId)
  if (!runner) throw new NotFoundException('Runner does not exist')
  if (
    measuredRunner &&
    (runner.apiUrl !== measuredRunner.apiUrl ||
      runner.apiKey !== measuredRunner.apiKey ||
      runner.apiVersion !== measuredRunner.apiVersion ||
      runner.state !== RunnerState.READY)
  ) {
    throw new ConflictException('Runner registration changed during installation verification')
  }
  if (!['0', '2'].includes(runner.apiVersion) || (evidence.writer && runner.apiVersion !== '2')) {
    throw new ConflictException('Runner cannot host this outbound installation')
  }
  if (runner.state === RunnerState.DECOMMISSIONED) throw new ConflictException('Runner is decommissioned')
  const key = runnerKeyHash(runner)
  const identity = fingerprint(evidence)
  const [current] = await manager.query(
    `SELECT protected_checkpoint_retirement IS NOT NULL AS retired,
       protected_checkpoint_identity IS NOT DISTINCT FROM $5::jsonb AS same_writer,
       (runner_key_sha256 = $2 AND verified_floor = $3 AND token_sha256 = $4
        AND protected_checkpoint_identity IS NOT DISTINCT FROM $5::jsonb) AS identical
      FROM complete_outbound_runner_enrollment WHERE runner_id = $1`,
    [runnerId, key, identity, evidence.token_sha256, evidence.writer ?? null],
  )
  if (current?.retired && current.same_writer) {
    throw new ConflictException('Runner has retirement evidence for its current installation')
  }
  if (runner.completeOutboundFence !== evidence.fence && (runner.completeOutboundFence || !current?.identical)) {
    throw new ConflictException('Runner installation fence changed')
  }
  await manager.query(
    `INSERT INTO complete_outbound_runner_enrollment
       (runner_id, lease_id, token_sha256, runner_key_sha256, verified_floor, expires_at, protected_checkpoint_identity)
     VALUES ($1, $2, $3, $4, $5, clock_timestamp(), $6)
     ON CONFLICT (runner_id) DO UPDATE SET
       lease_id = EXCLUDED.lease_id,
       token_sha256 = EXCLUDED.token_sha256,
       runner_key_sha256 = EXCLUDED.runner_key_sha256,
       verified_floor = EXCLUDED.verified_floor,
       expires_at = EXCLUDED.expires_at,
       protected_checkpoint_identity = EXCLUDED.protected_checkpoint_identity,
       protected_checkpoint_retirement = NULL
     WHERE (complete_outbound_runner_enrollment.token_sha256,
            complete_outbound_runner_enrollment.runner_key_sha256,
            complete_outbound_runner_enrollment.verified_floor,
            complete_outbound_runner_enrollment.protected_checkpoint_identity)
       IS DISTINCT FROM (EXCLUDED.token_sha256, EXCLUDED.runner_key_sha256, EXCLUDED.verified_floor,
                         EXCLUDED.protected_checkpoint_identity)
       `,
    [runnerId, randomUUID(), evidence.token_sha256, key, identity, evidence.writer ?? null],
  )
  if (evidence.fence) {
    await manager.update(Runner, runnerId, { completeOutboundFence: null })
  }
  if (measuredRunner) {
    const { fence: _fence, writer: _writer, ...observation } = evidence
    await observeRunnerReadiness(manager, { role: 'runner', runnerId, runner }, observation)
  }
}

export async function observeRunnerReadiness(manager: EntityManager, auth: RunnerContext, input: unknown) {
  const evidence = readRunnerReadiness(input)
  const runner = await lockedRunner(manager, auth.runnerId)
  if (!runner || runner.apiKey !== auth.runner.apiKey || !['0', '2'].includes(runner.apiVersion)) return
  await manager.query(
    `UPDATE complete_outbound_runner_enrollment
     SET expires_at = CASE WHEN $2 AND verified_floor = $3 AND token_sha256 = $4
                        AND protected_checkpoint_retirement IS NULL
                      THEN clock_timestamp() + interval '90 seconds'
                      ELSE LEAST(expires_at, clock_timestamp()) END
     WHERE runner_id = $1 AND runner_key_sha256 = encode(sha256(convert_to($5, 'UTF8')), 'hex')`,
    [
      runner.id,
      evidence !== null && runner.state === RunnerState.READY,
      evidence && fingerprint(evidence),
      evidence?.token_sha256 ?? null,
      runner.apiKey,
    ],
  )
}
