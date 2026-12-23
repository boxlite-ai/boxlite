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
const { check, plan, dev, prod } = branding.jobs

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

test('only trusted main runs and main release dispatches can start preflight', () => {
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
  ])
    assert.equal(trigger('workflow_run', upstream), false)
  assert.equal(trigger('workflow_run', { conclusion: 'failure' }), true)
  assert.equal(trigger('pull_request'), false)
  assert.doesNotMatch(JSON.stringify(branding), /download-artifact|workflow_run\.head_sha/)
})

const builder = { GITHUB_EVENT_NAME: 'workflow_run', BUILDER_ID: '17', BUILDER_RUN: '24', BUILDER_ATTEMPT: '3' }

test('only release events require a trusted builder and a positive run and attempt', async () => {
  const unexpected = () => assert.fail('unexpected API read')
  for (const GITHUB_EVENT_NAME of ['push', 'workflow_dispatch'])
    assert.equal(await pending({ GITHUB_EVENT_NAME }, unexpected), true)
  for (const invalid of [
    { GITHUB_EVENT_NAME: 'pull_request' },
    { BUILDER_ID: '' },
    { BUILDER_RUN: '../42' },
    { BUILDER_ATTEMPT: '0' },
    { BUILDER_ATTEMPT: undefined },
  ])
    await assert.rejects(pending({ ...builder, ...invalid }, unexpected), /Unexpected branding trigger/)
  await assert.rejects(
    pending(builder, () => 18),
    /Unexpected branding trigger/,
  )
  await assert.rejects(
    pending(builder, () => {
      throw new Error('denied')
    }),
    /denied/,
  )
})

test('each published release checks live branding even with unchanged inputs and a failed sibling', (t) => {
  const cwd = mkdtempSync(join(tmpdir(), 'auth0-release-'))
  t.after(() => rmSync(cwd, { recursive: true, force: true }))
  writeFileSync(
    join(cwd, 'gh'),
    `#!/bin/sh
case "$*" in
  'api repos/boxlite-ai/boxlite/actions/workflows/mbuild-release.yml') echo '{"id":17}' ;;
  'api --paginate --slurp repos/boxlite-ai/boxlite/actions/runs/24/attempts/3/jobs?per_page=20') echo "$JOBS" ;;
  *) exit 1 ;;
esac
`,
    { mode: 0o755 },
  )
  const published = { name: workflow('mbuild-release').jobs.finalize.name, status: 'completed', conclusion: 'success' }
  const failed = { ...published, name: 'Production deployment', conclusion: 'failure' }
  const checkRelease = (...pages: (typeof published)[][]) => {
    const result = spawnSync(process.execPath, ['--import', 'tsx', 'deployment/auth0-branding.ts', '--pending'], {
      cwd: dirname(import.meta.dirname),
      encoding: 'utf8',
      env: {
        ...builder,
        PATH: cwd + ':' + process.env.PATH,
        JOBS: JSON.stringify(pages.map((jobs) => ({ jobs }))),
        NODE_V8_COVERAGE: process.env.NODE_V8_COVERAGE,
      },
    })
    assert.equal(result.status, 0, result.stderr)
    return result.stdout.trim()
  }
  assert.equal(checkRelease([failed], [published]), 'pending=true')
  assert.equal(checkRelease([published], [failed]), 'pending=true')
  for (const conclusion of ['skipped', 'failure', 'cancelled'])
    assert.equal(checkRelease([{ ...published, conclusion }]), 'pending=false', conclusion)
  assert.equal(checkRelease([{ ...published, status: 'in_progress' }]), 'pending=false')
  assert.equal(checkRelease([failed]), 'pending=false')
  assert.equal(checkRelease([published], [published]), 'pending=false')
})

test('post-approval freshness compares only the watched main inputs', (t) => {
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
  const cli = (mode: string) =>
    spawnSync(process.execPath, ['--import', 'tsx', 'deployment/auth0-branding.ts', mode], {
      cwd: dirname(import.meta.dirname),
      encoding: 'utf8',
      env: {
        PATH: cwd + ':' + process.env.PATH,
        GIT_DIR: join(cwd, '.git'),
        GIT_WORK_TREE: cwd,
        GIT_ALLOW_PROTOCOL: 'file',
        NODE_V8_COVERAGE: process.env.NODE_V8_COVERAGE,
      },
    })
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

test('only nonempty plans reach the live dev preview and protected production writer', () => {
  assert.deepEqual(branding.concurrency, { group: 'auth0-branding', 'cancel-in-progress': false, queue: 'max' })
  assert.deepEqual(Object.keys(branding.jobs), ['check', 'plan', 'dev', 'prod'])
  assert.deepEqual(branding.permissions, { contents: 'read' })
  assert.deepEqual(check.permissions, { contents: 'read', actions: 'read' })
  for (const job of [check, plan, dev, prod])
    assert.deepEqual(job.steps[0].with, { ref: '${{ github.sha }}', 'persist-credentials': false })
  assert.doesNotMatch(JSON.stringify([check, dev]), /secrets\.|--apply/)
  assert.equal(check.outputs.pending, '${{ steps.retry.outputs.pending }}')
  const retry = check.steps.at(-1)
  assert.equal(retry.env.BUILDER_ID, '${{ github.event.workflow_run.workflow_id }}')
  assert.equal(retry.env.BUILDER_RUN, '${{ github.event.workflow_run.id }}')
  assert.equal(retry.env.BUILDER_ATTEMPT, '${{ github.event.workflow_run.run_attempt }}')
  assert.equal(retry.run, 'node --import tsx deployment/auth0-branding.ts --pending >> "$GITHUB_OUTPUT"')
  assert.equal(plan.environment, 'auth0-plan')
  assert.equal(prod.environment, 'auth0-prod')
  assert.equal(plan.outputs.changed, '${{ steps.preview.outputs.changed }}')
  assert.equal(plan.outputs.digest, '${{ steps.preview.outputs.digest }}')
  assert.match(plan.steps.at(-1).run, /--preview$/)
  assert.doesNotMatch(JSON.stringify(plan), /--apply|--restore/)
  const github = { ref: main, sha: 'a'.repeat(40) }
  const ready = (pending: string) => allowed(plan.if, { github, needs: { check: { outputs: { pending } } } })
  const preview = (changed: string) => allowed(dev.if, { github, needs: { plan: { outputs: { changed } } } })
  const promote = (verified: string) => allowed(prod.if, { github, needs: { dev: { outputs: { verified } } } })
  assert.ok(ready('true') && !ready('false'))
  assert.ok(preview('true') && !preview('false') && !preview(''))
  assert.ok(promote(github.sha) && !promote('b'.repeat(40)) && !promote(''))
  assert.equal(dev.needs, 'plan')
  const [assets, fixture, layout] = dev.steps.slice(-3)
  assert.match(assets.run, /sync-branding\.ts --assets$/)
  assert.match(fixture.run, /--test auth0\/tests\/hosted-login.spec.ts$/)
  assert.match(layout.run, /--dev-preview\necho "verified=\$GITHUB_SHA" >> "\$GITHUB_OUTPUT"/)
  for (const step of [assets, fixture, layout]) assert.equal(step['continue-on-error'], undefined)
  assert.equal(dev.outputs.verified, '${{ steps.layout.outputs.verified }}')
  assert.equal(dev.outputs.digest, '${{ needs.plan.outputs.digest }}')
  assert.equal(prod.env.AUTH0_PLAN_DIGEST, '${{ needs.dev.outputs.digest }}')
  assert.equal(prod.env.VERIFIED_DEV_SHA, '${{ needs.dev.outputs.verified }}')
  assert.equal(prod.steps.at(-3).run, 'node --import tsx deployment/auth0-branding.ts --current')
  for (const step of [plan.steps.at(-1), prod.steps.at(-2), prod.steps.at(-1)]) {
    assert.equal(step.env.STAGE, 'prod')
    assert.equal(step.env.AUTH0_BRANDING_CLIENT_SECRET, '${{ secrets.AUTH0_BRANDING_CLIENT_SECRET }}')
  }
  assert.doesNotMatch(JSON.stringify(branding), /AUTH0_BRANDING_TEST_/)
})

test('the branding workflow cannot mint cloud publisher tokens', () => {
  assert.doesNotMatch(JSON.stringify(branding), /id-token|google-github-actions|aws-actions|upload-artifact/)
})

test('a cancelled or timed-out apply has a separate recovery step in the same job', () => {
  const apply = prod.steps.findIndex((step: any) => step.run?.includes('--apply'))
  assert.ok(apply >= 0)
  const recovery = prod.steps[apply + 1]
  assert.ok(recovery, 'apply has no independent recovery step')
  assert.equal(recovery.if, 'failure() || cancelled()')
  assert.match(recovery.run, /sync-branding\.ts --restore$/)
  assert.match(prod.steps[apply].run, /^exec node .* --apply$/)
  assert.ok(prod['timeout-minutes'] > prod.steps[apply]['timeout-minutes'] + recovery['timeout-minutes'])
  assert.equal(recovery.env.AUTH0_BRANDING_CLIENT_SECRET, '${{ secrets.AUTH0_BRANDING_CLIENT_SECRET }}')
})
