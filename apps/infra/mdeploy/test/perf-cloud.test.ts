import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import test from 'node:test'
import { fileURLToPath } from 'node:url'
import { Evaluator, Lexer, Parser, data } from '@actions/expressions'
import { load } from 'js-yaml'

const root = new URL('../../../../', import.meta.url)
const read = (path: string) => readFileSync(new URL(path, root), 'utf8')
const workflow = load(read('.github/workflows/perf-cloud.yml')) as any
const steps: any[] = workflow.jobs.tti.steps
const step = (name: string) => {
  const found = steps.find((candidate) => candidate.name === name)
  assert.ok(found, `missing step: ${name}`)
  return found
}

const report = (contents: string | null, env: Record<string, string> = {}) => {
  const directory = mkdtempSync(join(tmpdir(), 'perf-cloud-'))
  try {
    const file = join(directory, 'latest.json')
    const summary = join(directory, 'summary.md')
    if (contents !== null) writeFileSync(file, contents)
    writeFileSync(summary, '')
    const script = fileURLToPath(new URL('apps/e2e/computesdk/report.mjs', root))
    const { status, stdout } = spawnSync(process.execPath, [script, file, '100'], {
      encoding: 'utf8',
      env: { PATH: process.env.PATH, GITHUB_STEP_SUMMARY: summary, ...env },
    })
    assert.equal(readFileSync(summary, 'utf8').trim(), stdout.trim(), 'the summary must match the log')
    return { status, stdout }
  } finally {
    rmSync(directory, { recursive: true, force: true })
  }
}

/** The file shape the pinned suite writes: failed boxes carry an error and no time. */
const suiteResult = (total: number, failed: number) => {
  const passed = total - failed
  const iterations = Array.from({ length: total }, (_, index) =>
    index < passed ? { ttiMs: 500 + index } : { error: 'Error' },
  )
  const ttiMs = passed ? { median: 550, p95: 590, p99: 594 } : { median: 0, p95: 0, p99: 0 }
  return JSON.stringify({ version: '1.1', results: [{ provider: 'boxlite', iterations, summary: { ttiMs } }] })
}

test('the report passes only when every box became ready', () => {
  const sha = 'a'.repeat(40)
  const healthy = report(suiteResult(100, 0), { DEPLOYED_SHA: sha, STAGE: 'prod' })
  assert.equal(healthy.status, 0)
  assert.match(healthy.stdout, /\| Boxes ready \| 100 \/ 100 \|/)
  assert.match(healthy.stdout, /\| Slowest \(untrimmed\) \| 599 ms \|/)
  assert.ok(healthy.stdout.includes(sha))
  assert.match(healthy.stdout, /TTI on prod/)

  const oneFailed = report(suiteResult(100, 1))
  assert.equal(oneFailed.status, 1)
  assert.match(oneFailed.stdout, /\| Boxes ready \| 99 \/ 100 \|/)
  assert.match(oneFailed.stdout, /1 boxes failed/)
  assert.equal(report(suiteResult(100, 20)).status, 1)
})

test('a run where every box failed shows no time', () => {
  const { status, stdout } = report(suiteResult(100, 100))
  assert.equal(status, 1)
  assert.match(stdout, /\| Median \| n\/a \|/)
  assert.doesNotMatch(stdout, /\b0 ms\b|Infinity/)
})

test('a missing, short or foreign result fails with its reason', () => {
  for (const [contents, reason] of [
    [null, /No readable result file/],
    ['{', /No readable result file/],
    [suiteResult(99, 0), /has 99 boxes, expected 100/],
    [JSON.stringify({ results: [{ provider: 'other', iterations: [] }] }), /no BoxLite entry/],
  ] as const) {
    const { status, stdout } = report(contents)
    assert.equal(status, 1)
    assert.match(stdout, reason)
  }
})

const STAGES = ['dev', 'stage', 'prod']
const keyOf = (stage: string) => `BOXLITE_${stage.toUpperCase()}_API_KEY`
const sweep = step('Remove boxes an earlier run left')

/** Evaluate one `${{ }}` expression the way Actions does. */
const evaluate = (
  source: string,
  stage: string,
  secrets: Record<string, string>,
  vars: Record<string, string> = {},
) => {
  const context = (values: Record<string, string>) =>
    new data.Dictionary(...Object.entries(values).map(([key, value]) => ({ key, value: new data.StringData(value) })))
  const tokens = new Lexer(source.trim().slice(3, -2)).lex().tokens
  const contexts = new data.Dictionary(
    { key: 'inputs', value: context({ stage }) },
    { key: 'secrets', value: context(secrets) },
    { key: 'vars', value: context(vars) },
  )
  return new Evaluator(new Parser(tokens, ['inputs', 'secrets', 'vars'], []).parse(), contexts)
    .evaluate()
    .coerceString()
}

test('each stage gets only its own key and URL', () => {
  assert.deepEqual(workflow.on.workflow_dispatch.inputs.stage.options, STAGES)
  assert.equal(workflow.on.workflow_dispatch.inputs.stage.default, 'dev')
  const secrets = Object.fromEntries(STAGES.map(keyOf).map((name) => [name, `value-of-${name}`]))
  const urls = ['https://api.dev.boxlite.ai', 'https://api.stage.boxlite.ai', 'https://api.boxlite.ai']
  STAGES.forEach((stage, index) => {
    const own = keyOf(stage)
    for (const key of [sweep.env.BOXLITE_E2E_API_KEY, step('Run the TTI case').env.BOXLITE_API_KEY]) {
      assert.equal(evaluate(key, stage, secrets), `value-of-${own}`)
      // A missing key must not fall through to another stage's.
      assert.equal(evaluate(key, stage, { ...secrets, [own]: '' }), '')
    }
    assert.equal(evaluate(workflow.env.API_URL, stage, {}), urls[index])
    const override = { [`BOXLITE_${stage.toUpperCase()}_API_URL`]: 'https://configured.example.test' }
    assert.equal(evaluate(workflow.env.API_URL, stage, {}, override), 'https://configured.example.test')
  })
})

test('a missing key stops the run before any box is created', () => {
  const { status, stdout } = spawnSync('bash', ['-eo', 'pipefail', '-c', sweep.run], {
    encoding: 'utf8',
    env: { PATH: process.env.PATH, STAGE: 'prod', BOXLITE_E2E_API_KEY: '' },
  })
  assert.equal(status, 1)
  assert.match(stdout, /BOXLITE_PROD_API_KEY is not set/)
  assert.ok(steps.indexOf(sweep) < steps.indexOf(step('Run the TTI case')))
})

test('the benchmark queues with cloud E2E for its stage and never replaces a waiting run', () => {
  const e2e = load(read('.github/workflows/e2e-cloud.yml')) as any
  assert.equal(workflow.concurrency.group, 'e2e-cloud-${{ inputs.stage }}')
  assert.equal(e2e.concurrency.group.replace(" || 'dev'", ''), workflow.concurrency.group)
  assert.equal(workflow.concurrency['cancel-in-progress'], false)
  assert.equal(workflow.concurrency.queue, e2e.concurrency.queue)
})

test('only the benchmark and sweep steps receive a key', () => {
  const holders = steps.filter((candidate) => JSON.stringify(candidate).includes('secrets.')).map(({ name }) => name)
  assert.deepEqual(holders, ['Remove boxes an earlier run left', 'Run the TTI case', 'Remove boxes this run left'])
  assert.ok(!JSON.stringify([workflow.env, workflow.jobs.tti.env ?? {}]).includes('secrets.'))
  assert.deepEqual(workflow.permissions, { contents: 'read' })
  assert.match(step('Install the suite with BoxLite only').run, /npm ci --ignore-scripts/)
})

test('the suite is pinned and its results stay out of the ComputeSDK rankings', () => {
  const checkout = step('Check out the pinned ComputeSDK suite')
  assert.equal(checkout.with.repository, 'computesdk/benchmarks')
  assert.match(checkout.with.ref, /^[0-9a-f]{40}$/)
  assert.match(step('Run the TTI case').run, /--no-ingest/)
})

test('both sweeps remove fresh boxes by the prefix the provider gives them', () => {
  const prefix = /name: `([a-z-]+)\$\{randomUUID\(\)\}`/.exec(read('apps/e2e/computesdk/providers.ts'))?.[1]
  assert.ok(prefix, 'the provider must name its boxes')
  for (const name of ['Remove boxes an earlier run left', 'Remove boxes this run left']) {
    assert.ok(step(name).run.includes(`sweep.py --name-prefix ${prefix} --idle-minutes 1 --apply`), name)
  }
  const last = steps.at(-1)
  assert.equal(last.name, 'Remove boxes this run left')
  // `always()` is what runs the sweep after a failed or cancelled benchmark.
  assert.match(last.if, /^always\(\)/)
  assert.ok(Number(/sleep (\d+)/.exec(last.run)?.[1]) > 60, 'the newest box must pass the one-minute threshold')
})

test('the last sweep retries a failed delete, looks again for late boxes and reports what it could not remove', () => {
  const last = steps.at(-1)
  // Each character is one pass: `0` succeeds and `1` leaves a box behind.
  for (const [passes, status, expected] of [
    ['0000', 0, 2],
    ['1000', 0, 3],
    ['0100', 0, 4],
    ['0101', 1, 4],
    ['1111', 1, 4],
  ] as const) {
    const directory = mkdtempSync(join(tmpdir(), 'perf-sweep-'))
    try {
      const log = join(directory, 'log')
      writeFileSync(join(directory, 'sleep'), '#!/bin/sh\n', { mode: 0o755 })
      writeFileSync(
        join(directory, 'python3'),
        `#!/bin/bash\necho run >> "$LOG"\nn=$(wc -l < "$LOG")\nexit "\${PASSES:n-1:1}"\n`,
        { mode: 0o755 },
      )
      const run = spawnSync('bash', ['-eo', 'pipefail', '-c', last.run], {
        encoding: 'utf8',
        env: { PATH: `${directory}:${process.env.PATH}`, STAGE: 'prod', LOG: log, PASSES: passes },
      })
      assert.equal(run.status, status, passes)
      assert.ok(existsSync(log), 'the sweep never ran')
      assert.equal(readFileSync(log, 'utf8').trim().split('\n').length, expected, passes)
      assert.equal(run.stdout.includes('::error::'), status === 1, passes)
    } finally {
      rmSync(directory, { recursive: true, force: true })
    }
  }
})
