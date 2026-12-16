// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI

import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import { appendFileSync, readFileSync } from 'node:fs'
import { setTimeout as delay } from 'node:timers/promises'
import { pathToFileURL } from 'node:url'

async function readJobs(repo, run, attempt) {
  const path = `repos/${repo}/actions/runs/${run}/attempts/${attempt}/jobs?per_page=20`
  const operation = `GitHub Actions job lookup for run ${run}, attempt ${attempt}`
  for (let read = 1; ; read++) {
    // A failed paginated command can leave partial JSON on stdout. Only use a complete read.
    const result = spawnSync('gh', ['api', '--paginate', '--slurp', path], {
      encoding: 'utf8', maxBuffer: 32 * 1024 * 1024, timeout: 90_000,
    })
    if (result.status === 0) return JSON.parse(result.stdout).flatMap(page => page.jobs)

    const status = result.stderr?.match(/\bHTTP (\d{3})\)?\s*$/)?.[1]
    const reason = status ? 'HTTP ' + status : result.error?.code || 'gh exited with status ' + result.status
    const message = `${operation} failed on read ${read}: ${reason}.`
    const transient = ['502', '503', '504'].includes(status)
    if (!transient || read === 3) {
      const recovery = transient ? 'Re-run Attach verified release files when GitHub recovers.' :
        'Check the GitHub CLI and Actions read access.'
      console.error(`::error::${message} ${recovery}`)
      process.exit(1)
    }
    console.error(`::warning::${message} Retrying in ${read}s.`)
    await delay(read * 1000)
  }
}

function successfulJob(jobs, name, recovery = '') {
  const matches = jobs.filter(job => job.name === name)
  assert.equal(matches.length, 1, 'Expected one effective release job: ' + name + recovery)
  const [job] = matches
  assert.ok(job.status === 'completed' && job.conclusion === 'success', 'Release job did not succeed: ' + name + recovery)
  return job
}

function recordedStep(job, prefix, pattern) {
  const matches = (job.steps || []).filter(step => step.name.startsWith(prefix))
  assert.ok(matches.length === 1 && matches[0].conclusion === 'success', 'Missing or ambiguous ' + prefix + 'in ' + job.name)
  const record = pattern.exec(matches[0].name)
  assert.ok(record, 'Invalid ' + prefix + 'in ' + job.name)
  return record.groups
}

function publicationEvidence(jobs, platforms, tag, runAttempt) {
  assert.ok(platforms.length, 'No configured Go test platforms')
  for (const { target } of platforms) {
    const group = target === 'linux-x64-gnu' ? 'build-go' : 'build-go-other'
    const job = successfulJob(jobs, group + ' / Test (' + target + ')')
    assert.ok(job.steps?.some(step => step.name === 'Test Go SDK' && step.conclusion === 'success'), 'Go tests did not run on ' + target)
  }

  // GitHub copies prior executions into the requested attempt. The E2E step records
  // the producing attempt and immutable artifact IDs before that copy can occur.
  const job = successfulJob(jobs, 'Dev deployment and acceptance / Dev release E2E / E2E suite (dev)')
  const evidence = recordedStep(job, 'Release E2E receipt ',
    /^Release E2E receipt (?<verdict>success|failure) (?<attempt>[1-9]\d*) (?<candidate>[1-9]\d*) (?<digest>sha256:[a-f0-9]{64}) (?<receipt>[1-9]\d*)$/)
  assert.ok(Number(evidence.attempt) <= Number(runAttempt), 'E2E receipt belongs to a future attempt')
  if (evidence.verdict === 'success') return { ...evidence, status: 'passed' }

  const review = successfulJob(jobs, 'Review failed dev E2E · ' + tag + ' · attempt ' + evidence.attempt,
    '. No valid waiver. Confirm dev still serves this candidate. Re-run E2E suite (dev) and enter a reason for any new waiver.')
  const waiver = recordedStep(review, 'Approved release E2E receipt ',
    /^Approved release E2E receipt (?<failure>[1-9]\d*) (?<receipt>[1-9]\d*)$/)
  assert.equal(waiver.failure, evidence.receipt, 'Waiver belongs to a different E2E failure')
  return { ...evidence, ...waiver, status: 'waived' }
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const { GITHUB_REPOSITORY, GITHUB_RUN_ID, GITHUB_RUN_ATTEMPT, TAG, PREREQUISITE_RESULTS, GITHUB_OUTPUT } = process.env
  assert.doesNotMatch(PREREQUISITE_RESULTS, /\b(failure|cancelled)\b/, 'A release prerequisite failed or was cancelled')
  const jobs = await readJobs(GITHUB_REPOSITORY, GITHUB_RUN_ID, GITHUB_RUN_ATTEMPT)
  const { platforms } = JSON.parse(readFileSync('.github/ci-config.json', 'utf8'))
  const evidence = publicationEvidence(jobs, platforms, TAG, GITHUB_RUN_ATTEMPT)
  appendFileSync(GITHUB_OUTPUT, 'evidence=' + JSON.stringify(evidence) + '\nartifact_ids=' + evidence.candidate + ',' + evidence.receipt + '\n')
}
