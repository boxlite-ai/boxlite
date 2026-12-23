// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI

import { execFileSync } from 'node:child_process'
import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import { load } from 'js-yaml'

const root = resolve(import.meta.dirname, '../../..')
const workflow = load(readFileSync(resolve(root, '.github/workflows/auth0-branding.yml'), 'utf8')) as {
  on: { push: { paths: string[] } }
}

export function inputsChanged(ref: string, cwd = root) {
  if (ref !== 'refs/heads/main' && !/^[a-f0-9]{40}$/.test(ref)) throw new Error('Invalid branding comparison revision')
  const git = (...args: string[]) => execFileSync('git', args, { cwd, encoding: 'utf8' })
  git('fetch', '--quiet', '--no-tags', '--depth=1', '--filter=blob:none', 'origin', ref)
  const paths = workflow.on.push.paths.map((pattern) => ':(glob)' + pattern)
  return git('diff', '--name-only', '--no-renames', 'HEAD', 'FETCH_HEAD', '--', ...paths) !== ''
}

function actions(path: string) {
  const result = execFileSync('gh', ['api', 'repos/boxlite-ai/boxlite/actions/' + path], { encoding: 'utf8' })
  return JSON.parse(result)
}

export function pending(env: NodeJS.ProcessEnv, get = actions, changed = inputsChanged) {
  if (env.GITHUB_EVENT_NAME === 'push' || env.GITHUB_EVENT_NAME === 'workflow_dispatch') return true
  if (env.GITHUB_EVENT_NAME !== 'workflow_run' || String(get('workflows/mbuild-release.yml').id) !== env.BUILDER_ID) {
    throw new Error('Unexpected branding trigger')
  }

  // A successful workflow may have skipped both approvals on an earlier release retry.
  const history = 'workflows/auth0-branding.yml/runs?branch=main&status=completed&per_page=20'
  for (let page = 1; ; page++) {
    const { workflow_runs: runs } = get(history + '&page=' + page)
    for (const run of runs) {
      if (
        run.head_repository?.full_name !== 'boxlite-ai/boxlite' ||
        run.head_branch !== 'main' ||
        !['push', 'workflow_dispatch', 'workflow_run'].includes(run.event)
      )
        continue
      if (!Number.isSafeInteger(run.id) || !Number.isSafeInteger(run.run_attempt))
        throw new Error('Invalid run identity')
      const { jobs } = get('runs/' + run.id + '/attempts/' + run.run_attempt + '/jobs')
      const prod = jobs.find((job: { name: string }) => job.name === 'prod')
      if (run.conclusion === 'success' && prod?.conclusion === 'success') return changed(run.head_sha)
      if (
        jobs.some(
          (job: { name: string; conclusion: string }) =>
            (job.name === 'dev' || job.name === 'prod') && job.conclusion !== 'skipped',
        )
      )
        return true
    }
    if (runs.length < 20) return true
  }
}

if (fileURLToPath(import.meta.url) === resolve(process.argv[1] ?? '')) {
  if (process.argv[2] === '--pending') {
    console.log('pending=' + pending(process.env))
  } else if (process.argv[2] === '--current') {
    if (inputsChanged('refs/heads/main')) throw new Error('Branding inputs changed since this run started')
  } else {
    throw new Error('Expected --pending or --current')
  }
}
