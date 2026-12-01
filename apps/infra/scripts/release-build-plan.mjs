// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI
import assert from 'node:assert/strict'
import { execFileSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import { appendFileSync, readFileSync } from 'node:fs'
import { pathToFileURL } from 'node:url'

const digest = /^[0-9a-f]{64}$/
const artifactGroups = {
  runtime: ({ target }) => ['runtime-' + target, 'cli-' + target],
  wheels: ({ os }) => ['wheels-' + os],
  node: ({ target }) => ['artifacts-' + target, 'npm-' + target],
  c: ({ target }) => ['c-sdk-' + target],
}

export function buildKey(tag, sha) {
  assert.match(tag, /^v\d+\.\d+\.\d+$/)
  assert.match(sha, /^[0-9a-f]{40}$/)
  return 'build-proof-' + createHash('sha256').update(tag + '@' + sha).digest('base64url')
}

// Upload IDs change on overwrite. Bind every member, its digest and the job that
// uploaded it. The API only supplies the final job conclusion after its post steps.
export function planBuilds({ key, attempt, platforms, images, artifacts, jobs, registryDigest }) {
  const available = new Map(artifacts.filter(item => !item.expired).map(item => [item.name, item]))
  const completed = new Map(jobs.map(job => [job.check_run_url?.split('/').pop(), job]))
  const proofs = []
  for (const item of available.values()) {
    if (!item.name.startsWith(key + '.')) continue
    const [, sourceAttempt, check, ...fields] = item.name.split('.')
    const job = completed.get(check)
    if (!job || job.run_attempt !== Number(sourceAttempt) || job.run_attempt >= attempt || job.conclusion !== 'success') continue
    if (jobs.some(later => later.name === job.name && later.run_attempt > job.run_attempt &&
        ['failure', 'cancelled', 'timed_out'].includes(later.conclusion))) continue
    proofs.push(new Set(fields))
  }
  function proof(names) {
    const pairs = []
    for (const name of names) {
      const artifact = available.get(name)
      const hash = artifact?.digest?.replace(/^sha256:/, '')
      if (!artifact || !Number.isSafeInteger(artifact.id) || !digest.test(hash ?? '')) return
      pairs.push(artifact.id + '_' + hash)
    }
    return proofs.find(fields => pairs.every(pair => fields.has(pair)))
  }
  function field(fields, prefix) {
    return [...(fields || [])].find(value => value.startsWith(prefix))?.slice(prefix.length)
  }

  const plan = { attempt, key, images: [] }
  for (const [component, names] of Object.entries(artifactGroups)) {
    plan[component] = platforms.filter(platform => !proof(names(platform)))
  }
  const library = field(proof(['c-sdk-linux-x64-gnu']), 'lib_')
  const runner = proof(['runner-linux-amd64'])
  plan.reuseRunner = digest.test(library ?? '') && runner?.has('lib_' + library) === true
  for (const name of [...images, 'runner']) {
    const published = proof(['ghcr-' + name])
    const expected = field(published, 'oci_')
    if (!digest.test(expected ?? '')) continue
    if (name === 'runner' && (!plan.reuseRunner || !published.has('src_' + available.get('runner-linux-amd64').id))) continue
    if (registryDigest(name) === 'sha256:' + expected) plan.images.push(name)
  }
  return plan
}

function fromApi(path, key) {
  const args = ['api', '--paginate', '--slurp', 'repos/' + process.env.GITHUB_REPOSITORY + '/actions/runs/' +
    process.env.GITHUB_RUN_ID + '/' + path]
  return JSON.parse(execFileSync('gh', args, { encoding: 'utf8', maxBuffer: 32 * 1024 * 1024 })).flatMap(page => page[key])
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const { TAG, SHA, IMAGES, GITHUB_REPOSITORY, GITHUB_RUN_ATTEMPT, GITHUB_OUTPUT, REGISTRY_CONFIG } = process.env
  const attempt = Number(GITHUB_RUN_ATTEMPT)
  assert.ok(Number.isSafeInteger(attempt) && attempt > 0)
  const { platforms } = JSON.parse(readFileSync('.github/ci-config.json', 'utf8'))
  const images = JSON.parse(IMAGES)
  const registryDigest = (name) => {
    assert.match(name, /^[a-z][a-z0-9-]*$/)
    const ref = 'ghcr.io/' + GITHUB_REPOSITORY.toLowerCase() + '/' + name + ':' + TAG + '-' + SHA
    try {
      return execFileSync('oras', ['resolve', '--registry-config', REGISTRY_CONFIG, ref], { encoding: 'utf8' }).trim()
    } catch {
      console.warn('Cannot verify ' + ref + '; rebuilding this target')
    }
  }
  const plan = planBuilds({
    key: buildKey(TAG, SHA), attempt, platforms, images, registryDigest,
    artifacts: attempt > 1 ? fromApi('artifacts?per_page=100', 'artifacts') : [],
    jobs: attempt > 1 ? fromApi('jobs?filter=all&per_page=100', 'jobs') : [],
  })
  appendFileSync(GITHUB_OUTPUT, 'plan=' + JSON.stringify(plan) + '\n')
}
