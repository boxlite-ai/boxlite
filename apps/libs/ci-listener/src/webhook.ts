/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { createHash, createHmac, timingSafeEqual } from 'node:crypto'
import { IngressTransaction, ListenerState } from './state/store'
import { Json, StateConflict, StateCorrupt } from './state/database'
import { decodeRepository } from './jobs'
import { parseResourceLabels } from './resource-labels'
import { JobIdentityConflict, JobObservation, jobObservationChanges, JobRejection } from './job-observation'

export interface WakeHint {
  installationId: number
  accountId: number
  repositoryId: number
  job: { id: number; runId: number } | null
}
export class WebhookError extends Error {
  constructor(
    readonly status: 400 | 401 | 409,
    message: string,
  ) {
    super(message)
  }
}
const record = (value: unknown): value is Record<string, unknown> =>
  !!value && typeof value === 'object' && !Array.isArray(value)
const id = (value: unknown): value is number => Number.isSafeInteger(value) && (value as number) > 0

/** Event headers are unsigned. They must match a supported signed structure and never grant execution authority. */
export function ciWakeHint(event: string, value: unknown): WakeHint | null {
  if (!record(value)) throw new WebhookError(400, 'Invalid GitHub event body')
  const body = value
  if (event === 'workflow_job') {
    if (!['queued', 'in_progress', 'completed'].includes(body.action as string)) return null
    const job = body.workflow_job,
      repo = body.repository
    if (
      !record(job) ||
      !id(job.id) ||
      !id(job.run_id) ||
      job.status !== body.action ||
      !record(repo) ||
      !id(repo.id) ||
      !record(repo.owner) ||
      !id(repo.owner.id) ||
      !record(body.installation) ||
      !id(body.installation.id) ||
      !Array.isArray(job.labels) ||
      job.labels.length > 100 ||
      !job.labels.every((label: unknown) => typeof label === 'string' && label.length <= 128)
    )
      throw new WebhookError(400, 'Invalid workflow job notification')
    if (body.action === 'queued')
      try {
        if (!parseResourceLabels(job.labels)) return null
      } catch {
        throw new WebhookError(400, 'Invalid CI resource labels')
      }
    if (job.runner_id !== undefined && job.runner_id !== null && job.runner_id !== 0 && !id(job.runner_id))
      throw new WebhookError(400, 'Invalid workflow runner identity')
    return {
      installationId: body.installation.id,
      accountId: repo.owner.id,
      repositoryId: repo.id,
      job: { id: job.id, runId: job.run_id },
    }
  }
  const actions =
    event === 'installation'
      ? ['created', 'deleted', 'new_permissions_accepted', 'suspend', 'unsuspend']
      : event === 'installation_repositories'
        ? ['added', 'removed']
        : []
  if (!actions.some((action) => action === body.action)) return null
  if (
    !record(body.installation) ||
    !id(body.installation.id) ||
    !record(body.installation.account) ||
    !id(body.installation.account.id)
  )
    throw new WebhookError(400, 'Invalid installation notification')
  if (
    event === 'installation_repositories' &&
    ![body.repositories_added, body.repositories_removed].every(
      (repos) => Array.isArray(repos) && repos.every((repo) => record(repo) && id(repo.id)),
    )
  )
    throw new WebhookError(400, 'Invalid installation repository notification')
  return { installationId: body.installation.id, accountId: body.installation.account.id, repositoryId: 0, job: null }
}
export interface VerifiedWebhook {
  assignedRun?: { runnerName: string; runnerId: number; repository: string; runId: number }
  jobTiming?: { createdAt: string; occurredAt: string }
  observation?: JobObservation
  /** Trusted host provenance; verifyWebhook never reads this field from the body. */
  application?: string
  delivery: string
  digest: string
  event: string
  hint: WakeHint
}
const jitRunnerName = (value: unknown): value is string =>
  typeof value === 'string' && /^ci-jit-[a-f0-9]{32}$/.test(value)

function assignedRun(job: Record<string, unknown>, repository: unknown): VerifiedWebhook['assignedRun'] {
  if (job.status === 'queued' || !id(job.runner_id) || !id(job.run_id) || !jitRunnerName(job.runner_name))
    return undefined
  try {
    const { owner, name } = decodeRepository(repository)
    return {
      runnerName: job.runner_name,
      runnerId: job.runner_id,
      repository: `${owner.login}/${name}`,
      runId: job.run_id,
    }
  } catch {
    // Display metadata is optional on an otherwise valid scheduling notification.
    return undefined
  }
}

const utcTimestamp = (value: unknown): value is string =>
  typeof value === 'string' &&
  /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?Z$/.test(value) &&
  Number.isFinite(Date.parse(value))

/** Optional analytics evidence. The inbox accepts other signed job observations for scheduling. */
function jobTiming(job: Record<string, unknown>, observation: JobObservation): VerifiedWebhook['jobTiming'] {
  const createdAt = job.created_at
  if (!utcTimestamp(createdAt)) return undefined
  if (observation.status === 'queued') return { createdAt, occurredAt: createdAt }
  if (!observation.runner || !jitRunnerName(job.runner_name)) return undefined
  const occurredAt = observation.status === 'in_progress' ? job.started_at : job.completed_at
  if (!utcTimestamp(occurredAt) || Date.parse(occurredAt) < Date.parse(createdAt)) return undefined
  try {
    if (parseResourceLabels(observation.labels)) return { createdAt, occurredAt }
  } catch {
    // Conflicting resource labels cannot establish BoxLite usage.
  }
  return undefined
}
export function verifyWebhook(
  input: { raw: Buffer; signature: string; delivery: string; event: string },
  secret: Buffer,
): VerifiedWebhook | null {
  const { raw, signature, event } = input
  if (!Buffer.isBuffer(raw) || Buffer.byteLength(raw) > 1_048_576)
    throw new WebhookError(400, 'Raw webhook body required')
  if (secret.length < 32 || secret.length > 256) throw new Error('Invalid webhook secret configuration')
  if (
    !/^sha256=[a-f0-9]{64}$/.test(signature) ||
    !timingSafeEqual(createHmac('sha256', secret).update(raw).digest(), Buffer.from(signature.slice(7), 'hex'))
  )
    throw new WebhookError(401, 'Invalid webhook signature')
  if (!/^[a-fA-F0-9]{8}(?:-[a-fA-F0-9]{4}){3}-[a-fA-F0-9]{12}$/.test(input.delivery))
    throw new WebhookError(400, 'Invalid delivery identifier')
  let value: unknown
  try {
    value = JSON.parse(raw.toString('utf8'))
  } catch {
    throw new WebhookError(400, 'Invalid webhook JSON')
  }
  const hint = ciWakeHint(event, value)
  if (!hint) return null
  const verified = {
    delivery: input.delivery.toLowerCase(),
    digest: createHash('sha256').update(raw).digest('hex'),
    event,
    hint,
  }
  if (event !== 'workflow_job') return verified
  // ciWakeHint validated the signed workflow job before this projection.
  const { workflow_job: job, repository } = value as { workflow_job: Record<string, unknown>; repository: unknown }
  const observation: JobObservation = {
    status: job.status as JobObservation['status'],
    labels: job.labels as string[],
    runner: (job.runner_id as number | undefined) || null,
  }
  return { ...verified, observation, jobTiming: jobTiming(job, observation), assignedRun: assignedRun(job, repository) }
}

async function retryStateConflict<T>(operation: () => Promise<T>): Promise<T> {
  for (let retries = 0; ; retries++) {
    try {
      return await operation()
    } catch (error) {
      if (!(error instanceof StateConflict) || retries === 3) throw error
    }
  }
}

/** Both hosts use this inbox. Its database adapter must enforce the live binding in the ingress transaction. */
export class ListenerInbox {
  constructor(private readonly state: ListenerState) {}
  /** Request discovery only; this creates neither a delivery receipt nor an executable job notice. */
  async inventory(supplied: { installationId: number; accountId: number }): Promise<void> {
    const { installationId, accountId } = supplied
    if (!id(installationId) || !id(accountId)) throw new WebhookError(400, 'Invalid inventory identity')
    const key = `wake/${installationId}/0`
    await retryStateConflict(async () => {
      const [prior] = await this.state.read([key])
      if (
        prior &&
        (!record(prior.payload) ||
          prior.payload.installationId !== installationId ||
          prior.payload.accountId !== accountId ||
          prior.payload.repositoryId !== 0)
      )
        throw new StateCorrupt()
      await this.state.ingest([
        { key, expected: prior?.version ?? null, payload: { installationId, accountId, repositoryId: 0 } },
      ])
    })
  }
  async receive(
    notification: VerifiedWebhook,
    admission?: (labels: string[]) => JobRejection | undefined,
  ): Promise<'stored' | 'duplicate'> {
    const observation = notification.observation
      ? { ...notification.observation, labels: [...notification.observation.labels] }
      : undefined
    const { digest, event, delivery } = notification,
      supplied = notification.hint
    const hint: WakeHint = {
      installationId: supplied.installationId,
      accountId: supplied.accountId,
      repositoryId: supplied.repositoryId,
      job: supplied.job ? { id: supplied.job.id, runId: supplied.job.runId } : null,
    }
    if (
      !['workflow_job', 'installation', 'installation_repositories'].includes(event) ||
      (event === 'workflow_job') !== (hint.job !== null) ||
      (event === 'workflow_job' && !observation)
    )
      throw new WebhookError(400, 'Unsupported notification event')
    // Revalidate even internal callers: compensation and HTTP hosts share this boundary.
    if (
      !/^[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}$/.test(delivery) ||
      !/^[a-f0-9]{64}$/.test(digest) ||
      !id(hint.installationId) ||
      !id(hint.accountId) ||
      !Number.isSafeInteger(hint.repositoryId) ||
      hint.repositoryId < 0 ||
      !hint.job !== (hint.repositoryId === 0) ||
      (hint.job && (!id(hint.job.id) || !id(hint.job.runId)))
    )
      throw new WebhookError(400, 'Invalid verified notification')
    const receipt = `receipt/${delivery}`,
      wake = `wake/${hint.installationId}/${hint.repositoryId}`,
      notice = hint.job ? `notice/${hint.installationId}/${hint.job.id}` : undefined
    const persist = async (tx: IngressTransaction): Promise<'stored' | 'duplicate'> => {
      const fact = hint.job ? `job-fact/${hint.installationId}/${hint.job.id}` : undefined
      const rows = new Map(
        (await tx.read([receipt, wake, ...(notice && fact ? [notice, fact] : [])])).map((row) => [row.key, row]),
      )
      const previous = rows.get(receipt)
      if (previous) {
        if (
          !record(previous.payload) ||
          typeof previous.payload.digest !== 'string' ||
          typeof previous.payload.event !== 'string'
        )
          throw new StateCorrupt()
        if (previous.payload.digest !== digest || previous.payload.event !== event)
          throw new WebhookError(409, 'Delivery identifier conflicts with a previous body or event')
        return 'duplicate'
      }
      const priorWake = rows.get(wake),
        priorNotice = notice ? rows.get(notice) : undefined
      if (
        priorWake &&
        (!record(priorWake.payload) ||
          priorWake.payload.installationId !== hint.installationId ||
          priorWake.payload.accountId !== hint.accountId ||
          priorWake.payload.repositoryId !== hint.repositoryId)
      )
        throw new StateCorrupt()
      if (
        priorNotice &&
        (!record(priorNotice.payload) ||
          priorNotice.payload.installationId !== hint.installationId ||
          priorNotice.payload.accountId !== hint.accountId ||
          priorNotice.payload.repositoryId !== hint.repositoryId ||
          !record(priorNotice.payload.job) ||
          priorNotice.payload.job.id !== hint.job!.id ||
          priorNotice.payload.job.runId !== hint.job!.runId)
      )
        throw new WebhookError(409, 'Job identity conflicts with a previous notification')
      let changes
      const rejection = observation?.status === 'queued' ? admission?.(observation.labels) : undefined
      try {
        changes = observation && fact ? jobObservationChanges(rows.get(fact), hint, observation, rejection) : []
      } catch (error) {
        if (error instanceof JobIdentityConflict) throw new WebhookError(409, error.message)
        throw error
      }
      await tx.write([
        { key: receipt, expected: null, payload: { digest, event } },
        {
          key: wake,
          expected: priorWake?.version ?? null,
          payload: {
            installationId: hint.installationId,
            accountId: hint.accountId,
            repositoryId: hint.repositoryId,
          },
        },
        ...changes,
        ...(notice && observation?.status === 'queued' && changes.length && !rejection
          ? [
              {
                key: notice,
                expected: priorNotice?.version ?? null,
                payload: { ...hint, labels: [...observation.labels] } as unknown as Json,
              },
            ]
          : notice && priorNotice && (observation?.status !== 'queued' || rejection)
            ? [{ key: notice, expected: priorNotice.version }]
            : []),
      ])
      return 'stored'
    }
    return retryStateConflict(() => this.state.ingress(`${hint.installationId}/${hint.repositoryId}`, persist))
  }
}
