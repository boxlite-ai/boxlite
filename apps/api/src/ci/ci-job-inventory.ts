/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { DEFAULT_RUNNER_LABELS, selectRunnerLabels } from '@boxlite-ai/ci-listener'
import { EntityManager } from 'typeorm'

interface CiJob {
  repository: string
  jobId: number
  runId: number
  status: 'queued' | 'in_progress' | 'completed'
  labels: string[]
  boxId: string | null
}

/** Check all claims for the requested jobs, including Boxes outside the page or already released. */
export async function assignedJobs(
  tx: EntityManager,
  namespace: string,
  organization: string,
  jobIds: string[],
  repository?: string,
): Promise<CiJob[]> {
  if (!jobIds.length) return []
  return tx.query(
    `WITH ledgers AS (
    SELECT namespace,record_key,payload, payload#>>'{githubJob,id}' AS first_job,
      payload#>'{githubJob,conflicts}' AS conflicts
    FROM ci_listener_state
    WHERE namespace=$1 AND record_key LIKE 'box-native/%' AND payload ? 'githubRun'
  ), candidates AS (
    SELECT ledger.payload#>>'{githubRun,repository}' AS repository, fact.payload#>'{hint,job,id}' AS "jobId",
      fact.payload#>'{hint,job,runId}' AS "runId", fact.payload->>'status' AS status, fact.payload->'labels' AS labels,
      ledger.payload->>'box' AS box_id, ledger.first_job, ledger.conflicts, fact.record_key AS job_key,
      (fact.payload->'runner'=ledger.payload#>'{githubJob,runnerId}'
        OR (fact.payload->>'status'='completed' AND fact.payload->'runner'='null'::jsonb)) AS runner_matches,
      count(*) OVER (PARTITION BY ledger.record_key) AS jobs_per_box
    FROM ledgers ledger
    JOIN ci_listener_state scope ON scope.namespace=ledger.namespace AND scope.record_key=ledger.payload->>'scope'
    JOIN ci_listener_state fact ON fact.namespace=ledger.namespace AND fact.record_key LIKE 'job-fact/%'
      AND fact.record_key='job-fact/'||(scope.payload#>>'{scope,installation,id}')||'/'||(fact.payload#>>'{hint,job,id}')
      AND fact.payload#>'{hint,accountId}'=scope.payload#>'{scope,installation,account,id}'
      AND fact.payload#>'{hint,installationId}'=scope.payload#>'{scope,installation,id}'
      AND (scope.payload#>'{scope,runners,repository,id}'=fact.payload#>'{hint,repositoryId}'
        OR scope.payload#>'{scope,runners,repositories}' @> jsonb_build_array(fact.payload#>'{hint,repositoryId}'))
      AND fact.payload#>'{hint,repositoryId}'=ledger.payload#>'{githubJob,repositoryId}'
      AND fact.payload#>'{hint,job,runId}'=ledger.payload#>'{githubRun,id}'
      AND (fact.payload->'runner'=ledger.payload#>'{githubJob,runnerId}'
        OR fact.payload#>>'{hint,job,id}'=ledger.first_job
        OR ledger.conflicts ? (fact.payload#>>'{hint,job,id}'))
      AND fact.payload->>'status' IN ('in_progress','completed')
    WHERE scope.payload#>>'{scope,organization}'=$2::uuid::text
      AND (ledger.first_job=ANY($3::text[]) OR ledger.conflicts ?| $3::text[])
  ), claims AS (
    -- Count every Box that claimed the job before checking the final runner or filtering by name.
    SELECT *, count(*) OVER (PARTITION BY job_key) AS boxes_per_job
    FROM candidates WHERE "jobId"::text=ANY($3::text[])
      AND ("jobId"::text=first_job OR conflicts ? "jobId"::text)
  )
  SELECT DISTINCT ON (job_key) repository,"jobId","runId",status,labels,
    CASE WHEN conflicts IS NULL AND jobs_per_box=1 AND boxes_per_job=1 AND runner_matches THEN box_id END AS "boxId"
  FROM claims WHERE $4::text IS NULL OR lower(repository)=lower($4)
  ORDER BY job_key,repository`,
    [namespace, organization, jobIds, repository ?? null],
  )
}

/** Require current catalog membership. A signed sibling can identify the repository across policy changes. */
export async function findJob(
  tx: EntityManager,
  namespace: string,
  organization: string,
  repository: string,
  jobId: number,
): Promise<CiJob | undefined> {
  const assignments = await assignedJobs(tx, namespace, organization, [String(jobId)], repository)
  if (assignments.length) return assignments.length === 1 ? assignments[0] : undefined
  const rows: CiJob[] = await tx.query(
    `SELECT DISTINCT
    lower($3) AS repository,
    fact.payload#>'{hint,job,id}' AS "jobId", fact.payload#>'{hint,job,runId}' AS "runId",
    fact.payload->>'status' AS status, fact.payload->'labels' AS labels, NULL AS "boxId"
    FROM ci_installation_binding binding
    JOIN ci_listener_state scope ON scope.namespace=$1 AND scope.record_key LIKE 'scope/%'
      AND scope.payload#>>'{scope,binding}'=binding.id::text AND scope.payload->>'application'=binding.app_client_id
      AND scope.payload#>>'{scope,organization}'=binding.organization_id::text
      AND scope.payload#>>'{scope,generation}'=binding.generation::text
      AND scope.payload#>>'{scope,installation,id}'=binding.installation_id::text
    JOIN ci_listener_state fact ON fact.namespace=scope.namespace
      AND fact.record_key='job-fact/'||binding.installation_id::text||'/'||$4::text
      AND fact.payload#>>'{hint,installationId}'=binding.installation_id::text
      AND fact.payload#>>'{hint,accountId}'=binding.account_id::text
      AND fact.payload#>>'{hint,job,id}'=$4::text AND fact.updated_at>=binding.created_at
    WHERE binding.organization_id=$2 AND binding.github_host='github.com'
      AND ((fact.payload#>'{hint,repositoryId}'=scope.payload#>'{scope,runners,repository,id}'
        AND lower(concat(scope.payload#>>'{scope,runners,repository,owner,login}','/',scope.payload#>>'{scope,runners,repository,name}'))=lower($3))
        OR (scope.payload#>'{scope,runners,repositories}' @> jsonb_build_array(fact.payload#>'{hint,repositoryId}')
          AND EXISTS (SELECT 1 FROM ci_listener_state ledger
            JOIN ci_listener_state original ON original.namespace=ledger.namespace
              AND original.record_key=ledger.payload->>'scope' AND original.record_key LIKE 'scope/%'
            WHERE ledger.namespace=scope.namespace AND ledger.record_key LIKE 'box-native/%'
            AND original.payload->>'application'=binding.app_client_id
            AND original.payload#>>'{scope,binding}'=binding.id::text
            AND original.payload#>>'{scope,organization}'=binding.organization_id::text
            AND original.payload#>>'{scope,actor}'=binding.actor_id
            AND original.payload#>>'{scope,installation,id}'=binding.installation_id::text
            AND original.payload#>>'{scope,installation,account,id}'=binding.account_id::text
            AND (original.payload#>>'{scope,generation}')::bigint<=binding.generation
            AND lower(ledger.payload#>>'{githubRun,repository}')=lower($3)
            AND ledger.payload#>'{githubJob,repositoryId}'=fact.payload#>'{hint,repositoryId}'
            AND ledger.payload#>'{githubRun,id}'=fact.payload#>'{hint,job,runId}')) )
      AND NOT EXISTS (SELECT 1 FROM ci_listener_state prior WHERE prior.namespace=scope.namespace
        AND prior.record_key LIKE 'scope/%' AND prior.payload#>>'{scope,installation,id}'=binding.installation_id::text
        AND prior.payload#>>'{scope,organization}'<>binding.organization_id::text)
    LIMIT 2`,
    [namespace, organization, repository, String(jobId)],
  )
  const [row] = rows
  return rows.length === 1 && selectRunnerLabels(row.labels, DEFAULT_RUNNER_LABELS) ? row : undefined
}
