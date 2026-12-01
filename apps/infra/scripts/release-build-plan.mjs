// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI
import assert from 'node:assert/strict'
import { execFileSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import { appendFileSync } from 'node:fs'
import { pathToFileURL } from 'node:url'

export function buildKey(tag, sha, run) {
  assert.match(tag, /^v\d+\.\d+\.\d+$/)
  assert.match(sha, /^[0-9a-f]{40}$/)
  assert.match(String(run), /^[1-9]\d*$/)
  return 'release-output-v1-' + createHash('sha256').update([tag, sha, run].join('@')).digest('base64url')
}

const hash = /^[0-9a-f]{64}$/
export function planBuilds({ key, attempt, jobs, registryDigest }) {
  // A subsequent failure or explicit rebuild supersedes the earlier output, even if its cache survives.
  const latest = new Map()
  for (const job of jobs) {
    if (job.run_attempt >= attempt || job.conclusion === 'skipped') continue
    const saved = job.steps?.find(step => step.name.startsWith('Build cache receipt ') && step.conclusion === 'success')
    const reused = job.steps?.some(step => step.name === 'Save release build cache' && step.conclusion === 'skipped')
    if (job.conclusion === 'success' && !saved && reused) continue
    if (!latest.has(job.name) || latest.get(job.name).job.run_attempt < job.run_attempt)
      latest.set(job.name, { job, saved })
  }
  const sources = {}
  for (const { job, saved } of latest.values()) {
    if (job.conclusion !== 'success' || !saved) continue
    // The receipt digest comes from the original job's GitHub timeline, outside the mutable cache service.
    const source = saved.name.slice('Build cache receipt '.length)
    const [prefix, unit, origin, check, receipt, manifest, ...extra] = source.split('.')
    if (prefix !== key || !hash.test(receipt) || extra.length || !/^[a-z][a-z0-9-]*$/.test(unit)) continue
    if (job.run_attempt !== Number(origin) || check !== job.check_run_url?.split('/').pop()) continue
    if (unit.startsWith('ghcr-') && (!hash.test(manifest) || registryDigest(unit.slice(5)) !== 'sha256:' + manifest)) continue
    sources[unit] = source
  }
  return { key, attempt, sources }
}

function pages(path, field) {
  const data = execFileSync('gh', ['api', '--paginate', '--slurp', 'repos/' + process.env.GITHUB_REPOSITORY + '/actions/' + path],
    { encoding: 'utf8', maxBuffer: 32 * 1024 * 1024 })
  return JSON.parse(data).flatMap(page => page[field])
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const { TAG, SHA, GITHUB_RUN_ID, GITHUB_REPOSITORY, GITHUB_RUN_ATTEMPT, GITHUB_OUTPUT, REGISTRY_CONFIG } = process.env
  const attempt = Number(GITHUB_RUN_ATTEMPT)
  assert.ok(Number.isSafeInteger(attempt) && attempt > 0)
  const key = buildKey(TAG, SHA, GITHUB_RUN_ID)
  const registryDigest = name => {
    const ref = 'ghcr.io/' + GITHUB_REPOSITORY.toLowerCase() + '/' + name + ':' + TAG + '-' + SHA
    try {
      return execFileSync('oras', ['resolve', '--registry-config', REGISTRY_CONFIG, ref], { encoding: 'utf8' }).trim()
    } catch {
      console.warn('Cannot verify ' + ref + '; rebuilding')
    }
  }
  let sources = {}
  if (attempt > 1) {
    try {
      const jobs = pages('runs/' + GITHUB_RUN_ID + '/jobs?filter=all&per_page=100', 'jobs')
      sources = planBuilds({ key, attempt, jobs, registryDigest }).sources
    } catch (error) {
      console.warn('Build cache lookup unavailable; rebuilding: ' + error.message)
    }
  }
  appendFileSync(GITHUB_OUTPUT, 'plan=' + JSON.stringify({ key, attempt, sources }) + '\n')
}
