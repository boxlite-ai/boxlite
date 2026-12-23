// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI

import assert from 'node:assert/strict'
import { execFileSync, spawnSync } from 'node:child_process'
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join } from 'node:path'
import test from 'node:test'
import { data, Evaluator, Lexer, Parser } from '@actions/expressions'
import { load } from 'js-yaml'
import { inputsChanged, pending } from './auth0-branding.js'

function workflow(name: string): any {
  return load(readFileSync(new URL(`../../../.github/workflows/${name}.yml`, import.meta.url), 'utf8'))
}

for (const name of ['mbuild-release', 'mdeploy-all']) {
  test(`${name} can publish without an Auth0 branding operation or login receipt`, () => {
    const dependencies = JSON.stringify(workflow(name)).match(
      /AUTH0_BRANDING|auth0\/(?:release-branding|sync-branding|tests\/hosted-login)|dev_login|branding_verified/gi,
    )
    assert.deepEqual(dependencies ?? [], [])
  })
}

const branding = workflow('auth0-branding')
const { check, dev, prod } = branding.jobs

test('snapshot writers use separate environments and identities from deployment', () => {
  for (const [stage, job] of Object.entries({ dev, prod })) {
    assert.equal(job.environment, 'auth0-' + stage)
    assert.equal(job.env.STAGE, stage)
    const aws = job.steps.find((step: any) => step.uses?.startsWith('aws-actions/'))
    const gcp = job.steps.find((step: any) => step.uses?.startsWith('google-github-actions/auth@'))
    assert.equal(
      aws.with['role-to-assume'],
      'arn:aws:iam::${{ vars.AWS_ACCOUNT_ID }}:role/boxlite-${{ env.STAGE }}-auth0-archive',
    )
    assert.equal(gcp.with.service_account, '${{ vars.AUTH0_ARCHIVE_SERVICE_ACCOUNT }}')
    assert.doesNotMatch(JSON.stringify(job), /github-deploy|GCP_DEPLOYER/)
  }
})
const repository = 'boxlite-ai/boxlite'
const main = 'refs/heads/main'
const release = {
  head_repository: { full_name: repository },
  head_branch: 'main',
  path: '.github/workflows/mbuild-release.yml',
  event: 'workflow_dispatch',
  conclusion: 'success',
}

function allowed(expression: string, context: Record<string, unknown>) {
  const ast = new Parser(new Lexer(expression).lex().tokens, Object.keys(context), []).parse()
  return new Evaluator(ast, JSON.parse(JSON.stringify(context), data.reviver)).evaluate().coerceString() === 'true'
}

test('only trusted main runs and successful main release dispatches can start preflight', () => {
  assert.deepEqual(Object.keys(branding.on).sort(), ['push', 'workflow_dispatch', 'workflow_run'])
  assert.deepEqual(branding.on.push.branches, ['main'])
  assert.deepEqual(branding.on.workflow_run, {
    workflows: [workflow('mbuild-release').name],
    types: ['completed'],
    branches: ['main'],
  })
  const trigger = (event_name: string, upstream = {}, overrides = {}) =>
    allowed(check.if, {
      github: { event_name, repository, ref: main, event: { workflow_run: { ...release, ...upstream } }, ...overrides },
    })
  for (const event of ['push', 'workflow_dispatch', 'workflow_run']) {
    assert.equal(trigger(event), true)
    assert.equal(trigger(event, {}, { ref: 'refs/heads/other' }), false)
    assert.equal(trigger(event, {}, { repository: 'fork/boxlite' }), false)
  }
  for (const upstream of [
    { head_repository: { full_name: 'fork/boxlite' } },
    { head_branch: 'other' },
    { path: '.github/workflows/other.yml' },
    { event: 'pull_request' },
    { conclusion: 'failure' },
  ])
    assert.equal(trigger('workflow_run', upstream), false)
  assert.equal(trigger('pull_request'), false)
  assert.doesNotMatch(JSON.stringify(branding), /download-artifact|workflow_run\.head_sha/)
})

test('retry skips only verified production inputs and always checks manual dispatches', () => {
  const event = { GITHUB_EVENT_NAME: 'workflow_run', BUILDER_ID: '17' }
  const revision = 'a'.repeat(40)
  const run = { ...release, id: 2, run_attempt: 3, head_sha: revision }
  const history =
    (conclusion: string, runs = [{ ...run, id: 3 }, run]) =>
    (path: string) => {
      if (path === 'workflows/mbuild-release.yml') return { id: 17 }
      if (path === 'workflows/auth0-branding.yml/runs?branch=main&status=completed&per_page=20&page=1')
        return { workflow_runs: runs }
      if (path === 'runs/3/attempts/3/jobs') return { jobs: [{ name: 'prod', conclusion: 'skipped' }] }
      assert.equal(path, 'runs/2/attempts/3/jobs')
      return { jobs: [{ name: 'prod', conclusion }] }
    }
  const unexpected = () => assert.fail('unexpected API or Git read')
  assert.equal(
    pending(event, history('success'), (ref) => {
      assert.equal(ref, revision)
      return false
    }),
    false,
  )
  assert.equal(
    pending(event, history('success'), () => true),
    true,
  )
  for (const result of ['failure', 'cancelled', 'skipped'])
    assert.equal(pending(event, history(result), unexpected), true)
  assert.equal(pending(event, history('success', []), unexpected), true)
  assert.equal(pending(event, history('success', [{ ...run, head_branch: 'other' }]), unexpected), true)
  assert.throws(() => pending({ ...event, BUILDER_ID: '18' }, history('success')), /Unexpected branding trigger/)
  assert.throws(
    () =>
      pending(event, () => {
        throw new Error('denied')
      }),
    /denied/,
  )
  for (const GITHUB_EVENT_NAME of ['push', 'workflow_dispatch'])
    assert.equal(pending({ GITHUB_EVENT_NAME }, unexpected), true)
})

test('post-approval freshness and retries compare only the watched main inputs', (t) => {
  const cwd = mkdtempSync(join(tmpdir(), 'auth0-workflow-'))
  t.after(() => rmSync(cwd, { recursive: true, force: true }))
  const git = (...args: string[]) =>
    execFileSync(
      'git',
      ['-c', 'core.hooksPath=/dev/null', '-c', 'user.name=test', '-c', 'user.email=test@example.org', ...args],
      { cwd, encoding: 'utf8' },
    ).trim()
  git('init', '--quiet', '-b', 'main')
  git('config', 'uploadpack.allowFilter', 'true')
  git('remote', 'add', 'origin', cwd)
  const tree = (path: string) => {
    mkdirSync(dirname(join(cwd, path)), { recursive: true })
    writeFileSync(join(cwd, path), path)
    git('add', '--', path)
    return git('commit-tree', git('write-tree'), '-m', 'fixture')
  }
  git('update-ref', 'HEAD', tree('README.md'))
  git('checkout', '--quiet', '--detach')
  const docs = tree('apps/infra/auth0/branding/README.md')
  git('update-ref', main, docs)
  writeFileSync(
    join(cwd, 'gh'),
    `#!/bin/sh
case "$1 $2" in
  'api repos/boxlite-ai/boxlite/actions/workflows/mbuild-release.yml') echo '{"id":17}' ;;
  'api repos/boxlite-ai/boxlite/actions/workflows/auth0-branding.yml/runs?'*) echo '{"workflow_runs":[]}' ;;
  *) exit 1 ;;
esac
`,
    { mode: 0o755 },
  )
  const cli = (mode: string, builder = '17') =>
    spawnSync(process.execPath, ['--import', 'tsx', 'deployment/auth0-branding.ts', mode], {
      cwd: dirname(import.meta.dirname),
      encoding: 'utf8',
      env: {
        PATH: cwd + ':' + process.env.PATH,
        GIT_DIR: join(cwd, '.git'),
        GIT_WORK_TREE: cwd,
        GIT_ALLOW_PROTOCOL: 'file',
        GITHUB_EVENT_NAME: 'workflow_run',
        BUILDER_ID: builder,
        NODE_V8_COVERAGE: process.env.NODE_V8_COVERAGE,
      },
    })
  const retry = cli('--pending')
  assert.equal(retry.status, 0, retry.stderr)
  assert.equal(retry.stdout, 'pending=true\n')
  const denied = cli('--pending', '18')
  assert.equal(denied.status, 1)
  assert.match(denied.stderr, /Unexpected branding trigger/)
  assert.match(cli('--invalid').stderr, /Expected --pending or --current/)
  const current = cli('--current')
  assert.equal(current.status, 0, current.stderr)
  assert.equal(inputsChanged(main, cwd), false)
  assert.equal(inputsChanged(docs, cwd), false)
  for (const path of [
    'apps/infra/auth0/branding/prompts/en/login.json',
    'apps/dashboard/public/auth0/logo.png',
    'apps/dashboard/src/index.css',
    'apps/infra/auth0/branding/page.html',
  ]) {
    git('reset', '--quiet', 'HEAD')
    git('update-ref', main, tree(path))
    assert.equal(inputsChanged(main, cwd), true, path)
  }
  const stale = cli('--current')
  assert.equal(stale.status, 1)
  assert.match(stale.stderr, /Branding inputs changed since this run started/)
  assert.throws(() => inputsChanged('--upload-pack=other', cwd), /Invalid branding comparison/)
})

test('public assets and offline fixture gate both protected writes at one revision', () => {
  assert.deepEqual(branding.concurrency, { group: 'auth0-branding', 'cancel-in-progress': false, queue: 'max' })
  assert.deepEqual(Object.keys(branding.jobs), ['check', 'dev', 'prod'])
  assert.deepEqual(check.permissions, { contents: 'read', actions: 'read' })
  assert.doesNotMatch(JSON.stringify(check), /secrets\.|--apply/)
  assert.equal(check.outputs.pending, '${{ steps.retry.outputs.pending }}')
  const [retry, assets, fixture] = check.steps.slice(-3)
  assert.equal(retry.env.BUILDER_ID, '${{ github.event.workflow_run.workflow_id }}')
  assert.equal(retry.run, 'node --import tsx deployment/auth0-branding.ts --pending >> "$GITHUB_OUTPUT"')
  assert.match(assets.run, /sync-branding.ts --assets$/)
  assert.match(fixture.run, /--test auth0\/tests\/hosted-login.spec.ts$/)
  for (const step of [assets, fixture]) {
    assert.equal(step.if, "steps.retry.outputs.pending == 'true'")
    assert.equal(step['continue-on-error'], undefined)
  }
  const github = { ref: main, sha: 'a'.repeat(40) }
  const ready = (pending: string) => allowed(dev.if, { github, needs: { check: { outputs: { pending } } } })
  const promote = (verified: string) => allowed(prod.if, { github, needs: { dev: { outputs: { verified } } } })
  assert.ok(ready('true') && !ready('false'))
  assert.ok(promote(github.sha) && !promote('b'.repeat(40)) && !promote(''))
  for (const job of [check, dev, prod])
    assert.deepEqual(job.steps[0].with, { ref: '${{ github.sha }}', 'persist-credentials': false })
  for (const job of [dev, prod]) {
    assert.deepEqual(job.permissions, { contents: 'read', 'id-token': 'write' })
    assert.equal(job.steps.at(-2).run, 'node --import tsx deployment/auth0-branding.ts --current')
    assert.match(job.steps.at(-1).run, /^node --conditions=development --import tsx auth0\/sync-branding.ts --apply/)
    assert.equal(job.steps.at(-1).env.AUTH0_BRANDING_CLIENT_SECRET, '${{ secrets.AUTH0_BRANDING_CLIENT_SECRET }}')
  }
  assert.equal(dev.outputs.verified, '${{ steps.apply.outputs.verified }}')
  assert.match(dev.steps.at(-1).run, /--apply\necho "verified=\$GITHUB_SHA" >> "\$GITHUB_OUTPUT"/)
  assert.equal(prod.steps.at(-1).env.VERIFIED_DEV_SHA, '${{ needs.dev.outputs.verified }}')
  assert.doesNotMatch(JSON.stringify(prod), /AUTH0_BRANDING_TEST_/)
})
