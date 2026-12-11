/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { ExecutionScope, object, positive } from './execution/model'
import { StateCorrupt, StateRecord } from './state/database'
import { JobNotice } from './jobs'
import { selectRunnerLabels } from './resource-labels'
import { JobRejection, jobObservationChanges } from './job-observation'
import { ExecutionLease, ListenerState } from './state/store'

export interface PendingJob {
  record: StateRecord
  installation: number
  account: number
  notice: JobNotice
}
export function pendingJob(record: StateRecord): PendingJob {
  const value = record.payload
  if (
    !object(value) ||
    !Number.isSafeInteger(value.installationId) ||
    (value.installationId as number) < 0 ||
    !positive(value.accountId) ||
    !positive(value.repositoryId) ||
    !object(value.job) ||
    !positive(value.job.id) ||
    !positive(value.job.runId) ||
    record.key !== `notice/${value.installationId}/${value.job.id}`
  )
    throw new StateCorrupt()
  return {
    record,
    installation: value.installationId as number,
    account: value.accountId,
    notice: { repository: value.repositoryId, job: value.job.id, run: value.job.runId },
  }
}
export function noticeLabel(row: StateRecord, supported: readonly string[]): string | undefined {
  const labels = object(row.payload) ? row.payload.labels : undefined
  if (!Array.isArray(labels) || !labels.every((label): label is string => typeof label === 'string')) return undefined
  return selectRunnerLabels(labels, supported)?.label
}
export function repositories(scope: ExecutionScope): number[] {
  return scope.runners.kind === 'repository' ? [scope.runners.repository.id] : [...scope.runners.repositories]
}
/** Consume the notice and record its terminal admission result under the same repository lock as ingress and scans. */
export async function rejectQueuedJob(
  state: ListenerState,
  lease: ExecutionLease,
  row: StateRecord,
  rejection: JobRejection,
) {
  const { installation, account, notice } = pendingJob(row)
  if (
    !object(row.payload) ||
    !Array.isArray(row.payload.labels) ||
    !row.payload.labels.every((label): label is string => typeof label === 'string')
  )
    throw new StateCorrupt()
  const labels = row.payload.labels
  const hint = {
    installationId: installation,
    accountId: account,
    repositoryId: notice.repository,
    job: { id: notice.job, runId: notice.run },
  }
  await state.ingress(
    `${installation}/${notice.repository}`,
    async (tx) => {
      const rows = await tx.read([row.key, `job-fact/${installation}/${notice.job}`])
      if (!rows.some((current) => current.key === row.key && current.version === row.version)) return
      const fact = rows.find((current) => current.key !== row.key)
      await tx.write([
        ...jobObservationChanges(fact, hint, { status: 'queued', labels, runner: null }, rejection),
        { key: row.key, expected: row.version },
      ])
    },
    lease,
  )
}
export function matches(scope: ExecutionScope, job: PendingJob, members?: ReadonlySet<number>): boolean {
  return (
    scope.installation.id === job.installation &&
    scope.installation.account.id === job.account &&
    (members ? members.has(job.notice.repository) : repositories(scope).includes(job.notice.repository))
  )
}
