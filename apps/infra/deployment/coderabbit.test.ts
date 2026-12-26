// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI

import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import test from 'node:test'
import { runInNewContext } from 'node:vm'
import { data, Evaluator, Lexer, Parser } from '@actions/expressions'
import { load } from 'js-yaml'

const source = new URL('../../../.github/workflows/coderabbit.yml', import.meta.url)
const workflow: any = load(readFileSync(source, 'utf8'))
const job = workflow.jobs.review

function evaluate(expression: string, github: object) {
  const ast = new Parser(new Lexer(expression).lex().tokens, ['github'], []).parse()
  const ctx = JSON.parse(JSON.stringify({ github }), data.reviver)
  return new Evaluator(ast, ctx).evaluate().coerceString()
}

test('CodeRabbit uses the trusted target workflow and skips drafts and merge groups', () => {
  assert.deepEqual(Object.keys(workflow.on).sort(), ['merge_group', 'pull_request_target'])
  assert.deepEqual(workflow.on.merge_group, { branches: ['main'], types: ['checks_requested'] })
  const pr = workflow.on.pull_request_target
  assert.deepEqual(pr.branches, ['main'])
  assert.equal(pr.paths, undefined)
  assert.equal(pr['paths-ignore'], undefined)
  assert.equal(job.name, 'CodeRabbit (PR)')
  assert.deepEqual(workflow.permissions, { checks: 'read' })
  assert.equal(job.permissions, undefined)
  assert.equal(job['timeout-minutes'], 22)
  assert.equal(job['continue-on-error'], undefined)
  assert.equal(job.steps.length, 1)
  assert.match(job.steps[0].uses, /^actions\/github-script@[0-9a-f]{40}$/)
  assert.deepEqual(Object.keys(job.steps[0].with), ['script'])
  assert.doesNotMatch(job.steps[0].with.script, /\$\{\{/)
  assert.equal(job.steps[0]['continue-on-error'], undefined)
  assert.equal(job.steps[0].if, undefined)

  const selected = (event_name: string, event: object) => evaluate(job.if, { event_name, event })
  assert.equal(selected('merge_group', { action: 'checks_requested', merge_group: {} }), 'false')
  assert.equal(selected('pull_request', { action: 'opened', pull_request: { draft: false } }), 'false')
  for (const action of ['opened', 'converted_to_draft']) {
    assert.ok(pr.types.includes(action), action)
    assert.equal(selected('pull_request_target', { action, pull_request: { draft: true } }), 'false', action)
  }
  for (const action of ['opened', 'synchronize', 'reopened', 'ready_for_review', 'stacked']) {
    assert.ok(pr.types.includes(action), action)
    assert.equal(selected('pull_request_target', { action, pull_request: { draft: false } }), 'true', action)
  }
})

test('only new PR events can cancel an active wait for that PR', () => {
  const { concurrency } = workflow
  assert.ok(concurrency, 'a superseded CodeRabbit wait must be cancelled at workflow level')
  const policy = (event_name: string, event: object, run_attempt = '1') => {
    const github = { event_name, event, run_attempt, ref: 'refs/heads/main' }
    const render = (value: string) => value.replace(/\$\{\{\s*(.*?)\s*\}\}/g, (_, expr) => evaluate(expr, github))
    return { group: render(concurrency.group), cancel: render(concurrency['cancel-in-progress']) }
  }
  const pr = (number: number, action: string, sha: string, attempt?: string) =>
    policy(
      'pull_request_target',
      { action, pull_request: { number, draft: action === 'converted_to_draft', head: { sha } } },
      attempt,
    )
  const queue = (head_sha: string) => policy('merge_group', { action: 'checks_requested', merge_group: { head_sha } })
  const first = pr(42, 'opened', 'a')
  assert.equal(first.cancel, 'true')
  assert.deepEqual(pr(42, 'synchronize', 'b'), first)
  assert.deepEqual(pr(42, 'opened', 'a', '2'), { group: first.group, cancel: 'false' })
  assert.deepEqual(pr(42, 'converted_to_draft', 'b'), first)
  assert.notEqual(pr(43, 'opened', 'a').group, first.group)
  assert.equal(queue('a').cancel, 'false')
  assert.notEqual(queue('a').group, first.group)
  assert.notEqual(queue('b').group, queue('a').group)
})

function review(sha: string, listForRef: (request: any) => unknown, delays: number[] = []): Promise<void> {
  return runInNewContext(
    `(async () => { ${job.steps[0].with.script} })()`,
    {
      context: {
        repo: { owner: 'example', repo: 'boxlite' },
        sha: 'b'.repeat(40),
        payload: { pull_request: { head: { sha } } },
      },
      github: { rest: { checks: { listForRef } } },
      setTimeout(resolve: () => void, ms: number) {
        assert.ok(delays.length < 40, 'polling must be bounded')
        delays.push(ms)
        resolve()
      },
    },
    { timeout: 1000 },
  )
}

test('waits for the exact App and head, including fork checks without a PR association', async () => {
  const sha = 'a'.repeat(40)
  const run = { app: { id: 347564 }, name: 'CodeRabbit', head_sha: sha, pull_requests: [] }
  for (const conclusion of ['success', 'neutral', 'skipped']) {
    const delays: number[] = []
    const responses = [[], [{ ...run, status: 'in_progress' }], [{ ...run, status: 'completed', conclusion }]]
    await review(
      sha,
      (request) => {
        assert.deepEqual(
          { ...request },
          {
            owner: 'example',
            repo: 'boxlite',
            ref: sha,
            app_id: 347564,
            check_name: 'CodeRabbit',
            filter: 'latest',
          },
        )
        const check_runs = responses.shift()
        assert.ok(check_runs, 'unexpected lookup after the final result')
        return { data: { total_count: check_runs.length, check_runs } }
      },
      delays,
    )
    assert.equal(responses.length, 0)
    assert.deepEqual(delays, [30_000, 30_000])
  }
})

test('a same-SHA rerun waits for the latest review and blocks its failure despite earlier success', async () => {
  const sha = 'd'.repeat(40)
  const run = { app: { id: 347564 }, name: 'CodeRabbit', head_sha: sha }
  const results = [
    { ...run, id: 1, status: 'completed', conclusion: 'success' },
    { ...run, id: 2, status: 'in_progress', conclusion: null },
    { ...run, id: 2, status: 'completed', conclusion: 'failure' },
  ]
  const listForRef = (request: { ref: string; filter: string }) => {
    assert.equal(request.ref, sha)
    assert.equal(request.filter, 'latest')
    assert.ok(!('status' in request), 'filtering to completed checks can hide a pending rerun')
    const latest = results.shift()
    assert.ok(latest, 'unexpected lookup after the failed review')
    return { data: { total_count: 1, check_runs: [latest] } }
  }
  await review(sha, listForRef)
  const delays: number[] = []
  await assert.rejects(review(sha, listForRef, delays), /CodeRabbit concluded failure/)
  assert.deepEqual(delays, [30_000])
})

test('rejects wrong sources, ambiguous results and non-passing conclusions', async () => {
  const sha = 'c'.repeat(40)
  const run = { app: { id: 347564 }, name: 'CodeRabbit', head_sha: sha, status: 'completed', conclusion: 'success' }
  for (const mismatch of [{ app: { id: 15368 } }, { name: 'Another check' }, { head_sha: 'b'.repeat(40) }]) {
    await assert.rejects(
      review(sha, () => ({ data: { total_count: 1, check_runs: [{ ...run, ...mismatch }] } })),
      /identity/,
    )
  }
  await assert.rejects(
    review(sha, () => ({ data: { total_count: 2, check_runs: [run, run] } })),
    /Ambiguous/,
  )
  for (const conclusion of ['failure', 'cancelled', 'timed_out', 'action_required', null]) {
    const check_runs = [{ ...run, conclusion }]
    await assert.rejects(
      review(sha, () => ({ data: { total_count: 1, check_runs } })),
      /CodeRabbit concluded/,
    )
  }
})

test('blocks missing or stuck checks at the limit, and propagates lookup errors', async () => {
  const sha = 'd'.repeat(40)
  for (const check_runs of [[], [{ app: { id: 347564 }, name: 'CodeRabbit', head_sha: sha, status: 'queued' }]]) {
    const delays: number[] = []
    let reads = 0
    await assert.rejects(
      review(
        sha,
        () => {
          reads++
          return { data: { total_count: check_runs.length, check_runs } }
        },
        delays,
      ),
      /Timed out/,
    )
    assert.equal(reads, 41)
    assert.equal(delays.length, 40)
  }
  await assert.rejects(
    review(sha, () => {
      throw new Error('HTTP 403')
    }),
    /HTTP 403/,
  )
  await assert.rejects(
    review('bad ref', () => assert.fail('invalid SHA reached GitHub')),
    /head SHA/,
  )
})
