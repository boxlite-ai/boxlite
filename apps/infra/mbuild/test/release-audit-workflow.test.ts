import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { createRequire } from 'node:module'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import test from 'node:test'
import { fileURLToPath } from 'node:url'
import { runInNewContext } from 'node:vm'
import { load } from 'js-yaml'
import { resolveRegistry } from '../src/address.ts'
import { parseBuildConfig } from '../src/config.ts'
import { AuditFailedError, publish, type RunOptions } from '../src/publish.ts'

const root = fileURLToPath(new URL('../../../../', import.meta.url))
const path = join(root, '.github/workflows/release-dependency-audit.yml')
const workflow = (): any => (existsSync(path) ? load(readFileSync(path, 'utf8')) : { on: {}, jobs: {} })
const auditJob = () => {
  const job = workflow().jobs.audit
  assert.ok(job, 'release version PRs need a dependency audit job before publication')
  return job
}
const releaseTitle = 'chore(release): bump version to 0.11.2'

const sharedAction = './.github/actions/is-release-pr'
const classifier = load(readFileSync(join(root, sharedAction, 'action.yml'), 'utf8')) as any
const plannerAction = './.github/actions/plan-merge-queue-ci'
const planner = load(readFileSync(join(root, plannerAction, 'action.yml'), 'utf8')) as any

async function classify(
  eventName: string,
  payload: object,
  lookup?: (request: any) => unknown,
  outputs: Record<string, boolean | string> = {},
) {
  const step = classifier.runs.steps[0]
  assert.equal(classifier.outputs['is-release'].value, `\${{ steps.${step.id}.outputs.result }}`)
  assert.equal(step.with['result-encoding'], 'string')
  return runInNewContext(
    `(async () => { ${step.with.script} })()`,
    {
      core: {
        setOutput(name: string, value: boolean | string) {
          outputs[name] = value
        },
      },
      context: { eventName, payload, repo: { owner: 'example', repo: 'boxlite' } },
      github: { rest: { pulls: { get: lookup } } },
    },
    { timeout: 1000 },
  )
}

test('release audit covers PR updates and title edits without changing Test triggers', () => {
  const spec = workflow()
  assert.ok(spec.on.pull_request, 'release preflight must subscribe to PR events')
  assert.deepEqual(spec.on.pull_request.branches, ['main'])
  for (const event of ['opened', 'synchronize', 'reopened', 'edited']) {
    assert.ok(spec.on.pull_request.types.includes(event), event)
  }
  assert.equal(spec.on.pull_request.paths, undefined, 'version-only releases must run the audit')
  assert.deepEqual(spec.on.merge_group.types, ['checks_requested'])
  const tests = load(readFileSync(join(root, '.github/workflows/test.yml'), 'utf8')) as any
  assert.ok(!tests.on.pull_request.types.includes('edited'), 'metadata edits must not rerun the test matrices')
})

test('Test and the release audit share release identification', async () => {
  const job = auditJob()
  assert.equal(job.if, "github.event_name == 'pull_request'")
  const release = job.steps.find((s: any) => s.uses === sharedAction)
  assert.ok(release)
  const after = job.steps.slice(job.steps.indexOf(release) + 1)
  assert.ok(after.length)
  for (const step of after) assert.equal(step.if, `steps.${release.id}.outputs.is-release == 'true'`)
  const testWorkflow = load(readFileSync(join(root, '.github/workflows/test.yml'), 'utf8')) as any
  const queue = testWorkflow.jobs.changes.steps.find((s: any) => s.uses === plannerAction)
  assert.equal(queue.if, "github.event_name == 'merge_group'")
  assert.equal(testWorkflow.jobs.changes.outputs['is-release'], `\${{ steps.${queue.id}.outputs.is-release }}`)
  assert.equal(planner.runs.steps[0].uses, sharedAction)

  for (const [title, expected] of [
    [releaseTitle, true],
    [releaseTitle.toUpperCase(), true],
    ['fix: ' + releaseTitle, false],
    ['chore(release): bump version to', false],
    ['chore: update release notes', false],
  ]) {
    const outputs: Record<string, boolean | string> = {}
    assert.equal(await classify('pull_request', { pull_request: { title, draft: true } }, undefined, outputs), expected)
    assert.equal(outputs['pull-number'], undefined)
  }
})

test('the queue planner reuses the owning PR classification and samples consistently', async () => {
  const [release, sample] = planner.runs.steps
  assert.equal(release.uses, sharedAction)
  assert.equal(planner.outputs['is-release'].value, `\${{ steps.${release.id}.outputs.is-release }}`)
  assert.equal(planner.outputs['run-queue-ci'].value, `\${{ steps.${sample.id}.outputs.result }}`)
  assert.equal(
    classifier.outputs['pull-number'].value,
    `\${{ steps.${classifier.runs.steps[0].id}.outputs.pull-number }}`,
  )
  assert.deepEqual(sample.env, {
    PULL_NUMBER: `\${{ steps.${release.id}.outputs.pull-number }}`,
    IS_RELEASE: `\${{ steps.${release.id}.outputs.is-release }}`,
  })
  assert.equal(sample.with['result-encoding'], 'string')
  const entry = (number: number, sha = 'a'.repeat(40)) => ({
    merge_group: {
      head_ref: `refs/heads/gh-readonly-queue/main/pr-${number}-${sha}`,
      head_commit: { message: releaseTitle },
    },
  })
  const calls: number[] = []
  const lookup = (request: any) => {
    assert.equal(request.owner, 'example')
    assert.equal(request.repo, 'boxlite')
    calls.push(request.pull_number)
    return { data: { title: request.pull_number === 42 ? releaseTitle : 'fix: docs' } }
  }
  for (const [number, isRelease, runCI] of [
    [42, true, true],
    [43, false, false],
    [50, false, true],
  ] as const) {
    for (const sha of ['a'.repeat(40), 'b'.repeat(40)]) {
      const output: Record<string, boolean | string> = {}
      const classified = await classify('merge_group', entry(number, sha), lookup, output)
      assert.equal(classified, isRelease)
      assert.equal(output['pull-number'], number)
      assert.equal(output.version, isRelease ? '0.11.2' : undefined)
      const sampled = runInNewContext(
        `(() => { ${sample.with.script} })()`,
        {
          require: createRequire(import.meta.url),
          process: { env: { PULL_NUMBER: String(output['pull-number']), IS_RELEASE: String(classified) } },
          context: { repo: { owner: 'example', repo: 'boxlite' } },
        },
        { timeout: 1000 },
      )
      assert.equal(sampled, runCI)
    }
  }
  await assert.rejects(classify('merge_group', { merge_group: { head_ref: 'refs/heads/main' } }, lookup), /queue ref/)
  assert.deepEqual(calls, [42, 42, 43, 43, 50, 50])
  await assert.rejects(
    classify('merge_group', entry(42), () => {
      throw Error('HTTP 403')
    }),
    /403/,
  )
  await assert.rejects(
    classify('merge_group', entry(42), () => ({ data: {} })),
    /title/,
  )
})

test('release audit uses a bounded job with read-only checkout and skips app dependency installation', () => {
  const spec = workflow()
  const job = auditJob()
  assert.equal(Object.keys(spec.jobs).length, 1)
  assert.equal(job.name, 'Release dependency audit')
  assert.deepEqual(spec.permissions, { contents: 'read' })
  assert.equal(job['runs-on'], 'boxlite')
  assert.ok(job['timeout-minutes'] > 0 && job['timeout-minutes'] <= 5)
  assert.equal(job['continue-on-error'], undefined)
  assert.equal(
    job.steps.find((step: any) => step.uses?.startsWith('actions/checkout@')).with['persist-credentials'],
    false,
  )
  assert.equal(
    String(job.steps.find((step: any) => step.uses?.startsWith('actions/setup-node@')).with['node-version']),
    '22',
  )
  assert.deepEqual(
    job.steps.filter((step: any) => step.run).map((step: any) => step.run),
    ['make audit:apps'],
  )
  assert.equal(job.steps.find((step: any) => step.run)['continue-on-error'], undefined)
  assert.equal(spec.concurrency['cancel-in-progress'], true)
  assert.match(spec.concurrency.group, /github\.ref/)
})

async function publicationAudit(): Promise<{ cwd: string | undefined; args: string[] }> {
  const basePath = join(root, 'apps/infra/mstage.env.json')
  const config = parseBuildConfig({
    basePath,
    base: readFileSync(basePath, 'utf8'),
    stagePath: join(root, 'apps/infra/.mstage.config.json'),
    stages: JSON.stringify({
      stages: {
        dev: {
          home: 'gcp',
          registry: { kind: 'artifact-registry', repository: 'images', immutableTags: true, scanOnPush: true },
          scan: { blockOn: 'DISABLED' },
        },
      },
    }),
  })
  let observed: { cwd: string | undefined; args: string[] } | undefined
  await assert.rejects(
    publish({
      config,
      stage: 'dev',
      registry: resolveRegistry({ config, stage: 'dev', region: 'us-east1', project: 'audit-test' }),
      tag: 'a'.repeat(40),
      log: () => {},
      run: async (file: string, args: string[], options?: RunOptions) => {
        if (file === 'corepack') {
          observed = { args, cwd: options?.cwd }
          return { code: 1, stdout: 'audit probe', stderr: '' }
        }
        assert.equal(file, 'gcloud', 'a failed audit must precede image commands')
        return { code: 0, stdout: args.includes('repositories') ? 'True' : '[]', stderr: '' }
      },
    }),
    AuditFailedError,
  )
  assert.ok(observed, 'capture the audit invocation from real publication code')
  return observed
}

for (const code of [0, 1]) {
  test(`release preflight preserves publication audit arguments, output, and exit ${code}`, async (t) => {
    const directory = mkdtempSync(join(tmpdir(), 'boxlite-release-audit-'))
    t.after(() => rmSync(directory, { recursive: true, force: true }))
    const calls = join(directory, 'calls')
    writeFileSync(
      join(directory, 'corepack'),
      `#!/bin/sh
printf '%s\\n' "$PWD" "$@" >> "$AUDIT_PROBE_CALLS"
echo 'audit stdout'
echo 'audit stderr' >&2
exit "$AUDIT_PROBE_EXIT"
`,
      { mode: 0o755 },
    )
    const step = auditJob().steps.find((candidate: any) => candidate.run)
    const result = spawnSync('bash', ['-eo', 'pipefail', '-c', step.run], {
      cwd: root,
      env: {
        ...process.env,
        PATH: `${directory}:${process.env.PATH}`,
        AUDIT_PROBE_CALLS: calls,
        AUDIT_PROBE_EXIT: String(code),
      },
      encoding: 'utf8',
      timeout: 30_000,
    })
    assert.equal(result.error, undefined)
    assert.equal(result.status === 0, code === 0, result.stderr)
    assert.match(result.stdout, /audit stdout/)
    assert.match(result.stderr, /audit stderr/)
    const audit = await publicationAudit()
    assert.deepEqual(readFileSync(calls, 'utf8').trim().split('\n'), [audit.cwd, ...audit.args])
  })
}
