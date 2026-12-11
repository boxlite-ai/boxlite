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

type Lookup = { boxes: string[] } | { repository: string; jobId: number }

/** A capacity trigger can land on a different Box. Only a signed run and its observed runner identify an assignment. */
export async function assignedJobs(
  tx: EntityManager,
  namespace: string,
  organization: string,
  lookup: Lookup,
): Promise<CiJob[]> {
  const byBox = 'boxes' in lookup
  if (byBox && !lookup.boxes.length) return []
  const filter = byBox
    ? "ledger.payload->>'box'=ANY($3::text[])"
    : `lower(ledger.payload#>>'{githubRun,repository}')=lower($3)
    AND ledger.payload#>'{githubRun,id}'=(SELECT target.payload#>'{hint,job,runId}' FROM ci_listener_state target
      WHERE target.namespace=scope.namespace AND target.record_key='job-fact/'||(scope.payload#>>'{scope,installation,id}')||'/'||$4::text)`
  return tx.query(
    `WITH candidates AS (
    SELECT ledger.payload#>>'{githubRun,repository}' AS repository, fact.payload#>'{hint,job,id}' AS "jobId",
      fact.payload#>'{hint,job,runId}' AS "runId", fact.payload->>'status' AS status, fact.payload->'labels' AS labels,
      ledger.payload->>'box' AS "boxId", count(*) OVER (PARTITION BY ledger.record_key) AS matches
    FROM ci_listener_state ledger
    JOIN ci_listener_state scope ON scope.namespace=ledger.namespace AND scope.record_key=ledger.payload->>'scope'
    JOIN ci_listener_state allocation ON allocation.namespace=ledger.namespace
      AND allocation.record_key='worker/'||substr(ledger.record_key,length('box-native/')+1)
      AND allocation.payload->>'scope'=scope.record_key AND allocation.payload#>>'{box,id}'=ledger.payload->>'box'
    JOIN ci_listener_state fact ON fact.namespace=ledger.namespace AND fact.record_key LIKE 'job-fact/%'
      AND fact.record_key='job-fact/'||(scope.payload#>>'{scope,installation,id}')||'/'||(fact.payload#>>'{hint,job,id}')
      AND fact.payload#>'{hint,accountId}'=scope.payload#>'{scope,installation,account,id}'
      AND fact.payload#>'{hint,installationId}'=scope.payload#>'{scope,installation,id}'
      AND (scope.payload#>'{scope,runners,repository,id}'=fact.payload#>'{hint,repositoryId}'
        OR scope.payload#>'{scope,runners,repositories}' @> jsonb_build_array(fact.payload#>'{hint,repositoryId}'))
      AND fact.payload#>'{hint,job,runId}'=ledger.payload#>'{githubRun,id}'
      AND fact.payload->>'runner'=allocation.payload#>>'{runner,id}'
      AND fact.payload->>'status' IN ('in_progress','completed')
    WHERE ledger.namespace=$1 AND ledger.record_key LIKE 'box-native/%' AND ledger.payload ? 'githubRun'
      AND scope.payload#>>'{scope,organization}'=$2 AND ${filter}
  ) SELECT repository,"jobId","runId",status,labels,"boxId" FROM candidates
    WHERE matches=1 ${byBox ? '' : 'AND "jobId"=to_jsonb($4::text::bigint)'}`,
    byBox
      ? [namespace, organization, lookup.boxes]
      : [namespace, organization, lookup.repository, String(lookup.jobId)],
  )
}

/** With no assignment, resolve the name only when the original scope or its signed run identifies one repository. */
export async function findJob(
  tx: EntityManager,
  namespace: string,
  organization: string,
  repository: string,
  jobId: number,
): Promise<CiJob | undefined> {
  const assignments = await assignedJobs(tx, namespace, organization, { repository, jobId })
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
        OR (scope.payload#>'{scope,runners,repositories}'=jsonb_build_array(fact.payload#>'{hint,repositoryId}')
          AND EXISTS (SELECT 1 FROM ci_listener_state ledger WHERE ledger.namespace=scope.namespace
            AND ledger.record_key LIKE 'box-native/%' AND ledger.payload->>'scope'=scope.record_key
            AND lower(ledger.payload#>>'{githubRun,repository}')=lower($3)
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
