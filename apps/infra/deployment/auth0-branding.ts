// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI

import { execFileSync } from 'node:child_process'
import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import { load } from 'js-yaml'
import { readJobs } from '../scripts/release-publication-evidence.mjs'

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

const repository = 'boxlite-ai/boxlite'

function builderId(): number {
  const path = 'repos/' + repository + '/actions/workflows/mbuild-release.yml'
  return JSON.parse(execFileSync('gh', ['api', path], { encoding: 'utf8' })).id
}

function positiveId(value: string | undefined): value is string {
  return /^[1-9]\d*$/.test(value ?? '')
}

export async function pending(env: NodeJS.ProcessEnv, getBuilderId = builderId) {
  if (env.GITHUB_EVENT_NAME === 'push' || env.GITHUB_EVENT_NAME === 'workflow_dispatch') return true
  const { BUILDER_ID: id, BUILDER_RUN: run, BUILDER_ATTEMPT: attempt } = env
  if (
    env.GITHUB_EVENT_NAME !== 'workflow_run' ||
    !positiveId(id) ||
    !positiveId(run) ||
    !positiveId(attempt) ||
    String(getBuilderId()) !== id
  ) {
    throw new Error('Unexpected branding trigger')
  }

  // Other jobs can fail after publication. Auth0 can drift even with unchanged Git inputs.
  const jobs = await readJobs(repository, run, attempt)
  const published = jobs.filter((job) => job.name === 'Publish the verified GitHub Release')
  return published.length === 1 && published[0].status === 'completed' && published[0].conclusion === 'success'
}

if (fileURLToPath(import.meta.url) === resolve(process.argv[1] ?? '')) {
  if (process.argv[2] === '--pending') {
    console.log('pending=' + (await pending(process.env)))
  } else if (process.argv[2] === '--current') {
    if (inputsChanged('refs/heads/main')) throw new Error('Branding inputs changed since this run started')
  } else {
    throw new Error('Expected --pending or --current')
  }
}
