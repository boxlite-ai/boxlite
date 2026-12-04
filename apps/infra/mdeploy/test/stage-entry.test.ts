import assert from 'node:assert/strict'
import { execFileSync, spawnSync } from 'node:child_process'
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { tmpdir } from 'node:os'
import test from 'node:test'
import { load } from 'js-yaml'
import { Lexer, Parser, Evaluator, data } from '@actions/expressions'

const readWorkflow = (name: string): any =>
  load(readFileSync(new URL(`../../../../.github/workflows/${name}`, import.meta.url), 'utf8'))
const readAction = (name: string): any =>
  load(readFileSync(new URL(`../../../../.github/actions/${name}/action.yml`, import.meta.url), 'utf8'))
const deployment = readWorkflow('mdeploy-all.yml')
const step = (job: any, name: string): any => {
  const found = job.steps.find((candidate: any) => candidate.name === name || candidate.id === name)
  assert.ok(found, `missing workflow boundary: ${name}`)
  return found
}
const run = (script: string, env: Record<string, string>, cwd?: string, shell = 'bash') =>
  spawnSync(shell, ['-c', script], {
    cwd,
    encoding: 'utf8',
    env: { ...process.env, ...env },
  })

const gitIn = (cwd: string) => (...args: string[]) =>
  execFileSync('git', ['-c', 'core.hooksPath=/dev/null', '-c', 'commit.gpgsign=false', ...args], {
    cwd,
    encoding: 'utf8',
    env: { ...process.env, GIT_AUTHOR_NAME: 'Test', GIT_AUTHOR_EMAIL: 'test@example.com',
      GIT_COMMITTER_NAME: 'Test', GIT_COMMITTER_EMAIL: 'test@example.com' },
  }).trim()

test('stage release tags and explicitly selected dev PR heads deploy their resolved infrastructure', (t) => {
  const directory = mkdtempSync(join(tmpdir(), 'infra-source-'))
  t.after(() => rmSync(directory, { recursive: true, force: true }))
  const output = join(directory, 'output')
  const head = 'a'.repeat(40)
  const candidate = 'e'.repeat(40)
  for (const [stage, ref, prHead, base, expected, components = 'api+runner'] of [
    ['dev', '#123', head, 'main', candidate],
    ['dev', '#123', 'b'.repeat(40), 'main', head],
    ['dev', '#123', head, 'other', head],
    ['stage', 'v1.2.3', '', '', candidate],
    ['stage', 'v0.16.0', '', '', head, 'runner'],
    ['prod', 'v1.2.3', '', '', head],
  ]) {
    writeFileSync(output, '')
    const result = run(step(deployment.jobs.resolve, 'infra').run, {
      STAGE: stage!,
      COMPONENTS: components!,
      REF: ref!,
      PR_HEAD: prHead!,
      PR_BASE: base!,
      GITHUB_SHA: head,
      CANDIDATE: candidate,
      GITHUB_OUTPUT: output,
    })
    assert.equal(result.status, 0, result.stderr)
    assert.equal(readFileSync(output, 'utf8'), `sha=${expected}\n`)
  }
  assert.equal(step(deployment.jobs.resolve, 'infra').env.COMPONENTS, '${{ inputs.components }}')
  const checkouts = (job: any) => job.steps.filter((item: { uses?: string }) => item.uses?.startsWith('actions/checkout@'))
  const [build] = checkouts(deployment.jobs.plan)
  assert.equal(build.with.ref, '${{ needs.resolve.outputs.infra_sha }}')
  const deploy = deployment.jobs.deploy
  const [workflow, candidateCheckout] = checkouts(deploy)
  assert.equal(workflow.with.ref, '${{ github.sha }}')
  assert.equal(workflow.with['fetch-depth'], 0)
  const prepare = step(deploy, 'release_env')
  assert.ok(deploy.steps.indexOf(workflow) < deploy.steps.indexOf(prepare))
  assert.ok(deploy.steps.indexOf(prepare) < deploy.steps.indexOf(candidateCheckout))
  assert.equal(candidateCheckout.if, 'needs.resolve.outputs.infra_sha != github.sha')
  assert.equal(candidateCheckout.with.ref, '${{ needs.resolve.outputs.infra_sha }}')
  assert.ok(deploy.steps.indexOf(candidateCheckout) < deploy.steps.findIndex((s: any) => s.uses === './.github/actions/mdeploy'))
})

test('stage refuses any API-only revision without the worker role before preparing artifacts', (t) => {
  const dir = mkdtempSync(join(tmpdir(), 'stage-worker-'))
  t.after(() => rmSync(dir, { recursive: true, force: true }))
  const git = gitIn(dir)
  git('init', '-q')
  git('commit', '-qm', 'API without Cloud Apps', '--allow-empty')
  const old = git('rev-parse', 'HEAD')
  for (const file of ['config/cloud-app-config.ts', 'cloud-app/cloud-app.module.ts', 'cloud-app/cloud-app-worker.ts']) {
    const dest = join(dir, 'apps/api/src', file)
    mkdirSync(dirname(dest), { recursive: true })
    writeFileSync(dest, readFileSync(new URL('../../../api/src/' + file, import.meta.url)))
  }
  git('add', '.')
  git('commit', '-qm', 'API with the Cloud Apps worker')
  const compatible = git('rev-parse', 'HEAD')
  git('commit', '-qm', 'Dispatch checkout', '--allow-empty')
  const current = git('rev-parse', 'HEAD')
  const output = join(dir, 'out')
  const select = (sha: string, ref: string) =>
    run(
      step(deployment.jobs.resolve, 'infra').run,
      {
        STAGE: 'stage',
        COMPONENTS: 'api',
        REF: ref,
        CANDIDATE: sha,
        GITHUB_SHA: current,
        PR_HEAD: '',
        PR_BASE: '',
        GITHUB_OUTPUT: output,
      },
      dir,
    )
  for (const ref of ['v0.16.0', old, '#123']) {
    const denied = select(old, ref)
    assert.notEqual(denied.status, 0, `incompatible API admitted through ${ref}`)
    assert.match(denied.stderr + denied.stdout, /CloudAppWorker/)
  }
  for (const ref of ['v0.16.1', compatible, '#124']) {
    writeFileSync(output, '')
    const admitted = select(compatible, ref)
    assert.equal(admitted.status, 0, admitted.stderr)
    assert.equal(readFileSync(output, 'utf8'), `sha=${current}\n`)
  }
})

test('stage admits SHA, PR and stable tags while prod admission remains', () => {
  const directory = mkdtempSync(join(tmpdir(), 'stage-ref-policy-'))
  try {
    const classify = step(deployment.jobs.resolve, 'classify').run
    for (const [stage, ref, allowed] of [
      ['stage', 'a'.repeat(40), true],
      ['stage', 'v1.2.3', true],
      ['stage', '#123', true],
      ['stage', 'v1.2.3-rc.1', false],
      ['dev', '#123', true],
      ['dev', 'b'.repeat(40), true],
      ['prod', 'v1.2.3', true],
      ['prod', 'c'.repeat(40), false],
      ['prod', '#123', false],
      ['prod', 'v1.2.3-rc.1', false],
      ['typo', 'v1.2.3', false],
    ] as const) {
      const result = run(classify, {
        REF: ref,
        FALLBACK: 'd'.repeat(40),
        STAGE: stage,
        GITHUB_REF: 'refs/heads/main',
        GITHUB_OUTPUT: join(directory, 'output'),
        GITHUB_STEP_SUMMARY: join(directory, 'summary'),
      })
      assert.equal(result.status === 0, allowed, `${stage}/${ref}: ${result.stdout}${result.stderr}`)
    }
  } finally {
    rmSync(directory, { recursive: true, force: true })
  }
})

test('stage shares dev branch access and keeps the existing branch containment action', () => {
  assert.deepEqual(deployment.on.workflow_dispatch.inputs.stage.options, ['dev', 'stage', 'prod'])
  for (const name of ['resolve', 'plan', 'deploy']) {
    assert.match(
      deployment.jobs[name].if,
      /github.ref == 'refs\/heads\/main' \|\| inputs.stage == 'dev' \|\| inputs.stage == 'stage'/,
      name,
    )
  }
  const resolve = step(deployment.jobs.resolve, 'ref')
  assert.equal(resolve.uses, './.github/actions/resolve-ref')
  assert.equal(resolve.with.branch, '${{ github.ref_name }}')
  assert.equal(deployment.jobs.plan.steps.find((candidate: any) => candidate.uses === './.github/actions/mbuild').with.stage, '${{ inputs.stage }}')
})

test('caller and reusable image jobs admit stage candidate branches without admitting prod', () => {
  const build = readWorkflow('mbuild.yml')
  const jobs = [deployment.jobs.resolve, build.jobs.declaration, build.jobs.mbuild]
  for (const job of jobs) {
    const expression = job.if.trim().slice(3, -2).replaceAll('cancelled()', 'false').replaceAll('failure()', 'false')
    for (const stage of ['dev', 'stage', 'prod', 'unknown']) {
      for (const ref of ['refs/heads/main', 'refs/heads/feature']) {
        const contexts = new data.Dictionary(
          { key: 'github', value: new data.Dictionary({ key: 'ref', value: new data.StringData(ref) }) },
          {
            key: 'inputs',
            value: new data.Dictionary(
              { key: 'stage', value: new data.StringData(stage) },
              { key: 'to', value: new data.StringData(stage) },
              { key: 'command', value: new data.StringData('promote') },
            ),
          },
        )
        const ast = new Parser(new Lexer(expression).lex().tokens, ['inputs', 'github'], []).parse()
        assert.equal(
          new Evaluator(ast, contexts).evaluate().coerceString(),
          String(ref === 'refs/heads/main' || ['dev', 'stage'].includes(stage)),
        )
      }
    }
  }
})

test('missing stage commit images build while dev and prod import existing releases', () => {
  const directory = mkdtempSync(join(tmpdir(), 'stage-image-plan-'))
  try {
    writeFileSync(
      join(directory, 'npm'),
      '#!/bin/sh\ncase "$*" in *--ghcr*) exit 0 ;; *runner:build*) echo staged=missing ;; *) exit 66 ;; esac\n',
      { mode: 0o755 },
    )
    const script = step(deployment.jobs.plan, 'Decide').run
    for (const [stage, ref, expected] of [
      ['dev', 'v1.2.3', 'release-import'],
      ['prod', 'v1.2.3', 'release-import'],
      ['stage', 'v1.2.3', 'build'],
      ['stage', 'a'.repeat(40), 'build'],
    ]) {
      const output = join(directory, 'output')
      writeFileSync(output, '')
      const classified = run(step(deployment.jobs.resolve, 'classify').run, {
        REF: ref,
        STAGE: stage,
        GITHUB_REF: 'refs/heads/main',
        GITHUB_OUTPUT: output,
      })
      assert.equal(classified.status, 0, classified.stdout + classified.stderr)
      const fields = Object.fromEntries(
        readFileSync(output, 'utf8').trimEnd().split('\n').map((line) => line.split('=')),
      )
      assert.equal(fields.candidate, ref)
      assert.equal(fields.version, stage === 'stage' ? '' : ref)
      writeFileSync(output, '')
      const addressed = run(step(deployment.jobs.resolve, 'tag').run, {
        VERSION: fields.version,
        COMPONENTS: deployment.on.workflow_dispatch.inputs.components.default,
        RESOLVED: 'a'.repeat(40),
        GITHUB_OUTPUT: output,
      })
      assert.equal(addressed.status, 0, addressed.stdout + addressed.stderr)
      const address = Object.fromEntries(
        readFileSync(output, 'utf8').trimEnd().split('\n').map((line) => line.split('=')),
      )
      assert.equal(address.image, stage === 'stage' ? address.sha : `${ref}-${address.sha}`)
      writeFileSync(output, '')
      const result = run(script, {
        PATH: `${directory}:${process.env.PATH}`,
        STAGE: stage,
        VERSION: fields.version,
        SHA: address.sha,
        IMAGE_TAG: address.image,
        LINE: fields.line,
        COMPONENTS: 'api+runner',
        GHCR_REPOSITORY: 'boxlite-ai/boxlite',
        GITHUB_OUTPUT: output,
        GITHUB_STEP_SUMMARY: join(directory, 'summary'),
      })
      assert.equal(result.status, 0, `${stage}: ${result.stdout}${result.stderr}`)
      assert.match(readFileSync(output, 'utf8'), new RegExp(`^api=${expected}$`, 'm'), stage)
      assert.match(readFileSync(output, 'utf8'), new RegExp(`^runner=${stage === 'stage' ? 'build' : 'skip'}$`, 'm'), stage)
    }
  } finally {
    rmSync(directory, { recursive: true, force: true })
  }
})

test('stage PR resolution requires an open, mergeable request and uses its merge SHA', () => {
  const directory = mkdtempSync(join(tmpdir(), 'stage-pr-resolve-'))
  try {
    writeFileSync(join(directory, 'gh'), '#!/bin/sh\nprintf "%s\\n" "$PR_RESPONSE"\n', { mode: 0o755 })
    writeFileSync(join(directory, 'sleep'), '#!/bin/sh\nexit 0\n', { mode: 0o755 })
    const merge = 'e'.repeat(40)
    for (const [state, mergeable, allowed] of [
      ['OPEN', 'MERGEABLE', true],
      ['CLOSED', 'MERGEABLE', false],
      ['MERGED', 'MERGEABLE', false],
      ['OPEN', 'CONFLICTING', false],
      ['OPEN', 'UNKNOWN', false],
    ] as const) {
      const output = join(directory, 'output')
      writeFileSync(output, '')
      const result = run(step(deployment.jobs.resolve, 'pr').run, {
        PATH: `${directory}:${process.env.PATH}`,
        PR: '123',
        GITHUB_REPOSITORY: 'boxlite-ai/boxlite',
        GITHUB_OUTPUT: output,
        PR_RESPONSE: JSON.stringify({
          state,
          mergeable,
          potentialMergeCommit: { oid: merge },
          headRefOid: 'a'.repeat(40),
          baseRefName: 'main',
          isCrossRepository: true,
        }),
      })
      assert.equal(result.status === 0, allowed, `${state}/${mergeable}: ${result.stdout}${result.stderr}`)
      assert.equal(readFileSync(output, 'utf8'), allowed ? `head=${'a'.repeat(40)}\nbase=main\nsha=${merge}\n` : '')
    }
  } finally {
    rmSync(directory, { recursive: true, force: true })
  }
})

// The v0.16.1 API and CloudAppWorker use the same image; its build declaration has no Secret Server.
test('commit API-only rollout plans, publishes and verifies only the API image', (t) => {
  const directory = mkdtempSync(join(tmpdir(), 'api-only-'))
  t.after(() => rmSync(directory, { recursive: true, force: true }))
  const output = join(directory, 'output')
  const npm = join(directory, 'npm')
  writeFileSync(
    npm,
    `#!/bin/bash
printf '%s\\n' "$*" >> "$CALLS"
if [[ "$API_ONLY" == true ]]; then [[ "$*" == *"--artifact api"* ]] || exit 66
else [[ "$*" != *"--artifact"* ]] || exit 66; fi
`,
    { mode: 0o700 },
  )
  const env = {
    PATH: directory + ':' + process.env.PATH,
    CALLS: join(directory, 'calls'),
    STAGE: 'stage',
    TARGET_STAGE: 'stage',
    SHA: 'a'.repeat(40),
    IMAGE_TAG: 'a'.repeat(40),
    BOXLITE_IMAGE_TAG: 'a'.repeat(40),
    VERSION: '',
    COMPONENTS: 'api',
    API_ONLY: 'true',
    ARTIFACT: 'api',
    LINE: 'stage tag',
    GITHUB_OUTPUT: output,
    GITHUB_STEP_SUMMARY: join(directory, 'summary'),
  }
  assert.equal(run(step(deployment.jobs.plan, 'plan').run, env).status, 0)
  assert.match(readFileSync(output, 'utf8'), /^api=skip$/m)
  const publish = step(readAction('mbuild').runs, 'Build and upload')
  const verify = step(readAction('mdeploy').runs, 'Verify the images')
  assert.match(step(deployment.jobs.plan, 'plan').env.API_ONLY, /inputs.components == 'api'/)
  assert.match(
    step(deployment.jobs.plan, 'Build and upload missing images').with.artifact,
    /inputs.components == 'api'/,
  )
  assert.match(publish.env.ARTIFACT, /inputs.artifact/)
  assert.match(verify.env.API_ONLY, /inputs.components == 'api'/)
  assert.equal(run(publish.run, env).status, 0)
  assert.equal(run(verify.run, env).status, 0)
  assert.equal(readFileSync(env.CALLS, 'utf8').trim().split('\n').length, 3)
  // The API matrix leg of a full deployment prepares every container.
  const full = { ...env, API_ONLY: 'false', ARTIFACT: '' }
  writeFileSync(output, '')
  for (const script of [step(deployment.jobs.plan, 'plan').run, publish.run, verify.run]) {
    const result = run(script, full, directory, '/bin/bash')
    assert.equal(result.status, 0, result.stderr)
  }
  assert.match(readFileSync(output, 'utf8'), /^api=skip$/m)
})

test('a scoped stage Runner uses the build version from the selected commit', (t) => {
  const dir = mkdtempSync(join(tmpdir(), 'stage-runner-version-'))
  t.after(() => rmSync(dir, { recursive: true, force: true }))
  const git = gitIn(dir)
  git('init', '-q')
  writeFileSync(join(dir, 'Cargo.toml'), '[workspace.package]\nversion = "0.16.1"\n')
  writeFileSync(join(dir, 'tomllib.py'), '') // Inert name collision in the candidate tree.
  git('add', 'Cargo.toml', 'tomllib.py')
  git('commit', '-qm', 'candidate')
  const sha = git('rev-parse', 'HEAD')
  writeFileSync(join(dir, 'Cargo.toml'), '[workspace.package]\nversion = "0.17.0"\n')
  const resolve = step(deployment.jobs.resolve, 'runner-version')
  const address = step(readAction('mdeploy').runs, 'Address what this deploy installs')
  const output = join(dir, 'output')
  const env = join(dir, 'env')
  assert.equal(resolve.env.SHA, '${{ steps.tag.outputs.sha }}')
  assert.equal(deployment.jobs.resolve.outputs.runner_build_version, '${{ steps.runner-version.outputs.version }}')
  const deploy = deployment.jobs.deploy.steps.find((s: any) => s.uses === './.github/actions/mdeploy')
  assert.equal(deploy.with['runner-build-version'], '${{ needs.resolve.outputs.runner_build_version }}')
  assert.equal(address.env.RUNNER_BUILD_VERSION, '${{ inputs.runner-build-version }}')
  const resolved = run(resolve.run, { SHA: sha, GITHUB_OUTPUT: output }, dir)
  assert.equal(resolved.status, 0, resolved.stderr)
  const version = readFileSync(output, 'utf8').trim().split('=')[1]!
  for (const components of ['runner', 'api+runner']) {
    writeFileSync(env, '')
    const result = run(address.run, {
      SHA: sha, COMPONENTS: components, VERSION: '', RUNNER_BUILD_VERSION: version,
      IMAGE_TAG: sha, RELEASE_PINS: '', GITHUB_ENV: env,
    }, dir)
    assert.equal(result.status, 0, result.stderr)
    assert.match(readFileSync(env, 'utf8'), /^VERSION=0\.16\.1$/m)
  }
})
