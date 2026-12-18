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

test('the unprivileged protocol probe reads the resolved tree, not the checkout', t => {
  const directory = mkdtempSync(join(tmpdir(), 'proxy-source-'))
  t.after(() => rmSync(directory, { recursive: true, force: true }))
  const git = gitIn(directory)
  git('init', '-q')
  git('commit', '--allow-empty', '-qm', 'ordinary')
  const old = git('rev-parse', 'HEAD')
  const files = ['apps/api/src/main.ts', 'apps/api/src/box/outbound-proxy/proxy-route.service.ts',
    'apps/runner/pkg/runner/v2/poller/proxy.go']
  const revisions = [old]
  for (const path of files) {
    mkdirSync(dirname(join(directory, path)), { recursive: true })
    writeFileSync(join(directory, path), readFileSync(new URL('../../../../' + path, import.meta.url)))
    git('add', path)
    git('commit', '-qm', path)
    revisions.push(git('rev-parse', 'HEAD'))
  }
  const probe = step(deployment.jobs.resolve, 'protocol')
  const output = join(directory, 'output')
  const check = (sha: string) => run(probe.run, { CANDIDATE: sha, GITHUB_OUTPUT: output }, directory)
  for (const revision of revisions) assert.equal(check(revision).status, 0)
  assert.notEqual(check('f'.repeat(40)).status, 0)
  assert.deepEqual(readFileSync(output, 'utf8').trim().split('\n'),
    ['proxy_protocol=00', 'proxy_protocol=00', 'proxy_protocol=10', 'proxy_protocol=11'])
})

test('GCP refuses an incompatible selected Runner before any candidate or cloud credentials', () => {
  for (const job of [deployment.jobs.plan, deployment.jobs.deploy]) {
    const guard = step(job, 'confirm_env')
    const steps = job.steps
    const first = steps.findIndex((s: any) => s.with?.path === 'candidate-source' ||
      s.uses?.includes('google-github-actions/auth') || s.id === 'release_env')
    assert.ok(first > steps.indexOf(guard))
    for (const components of ['runner', 'api+runner', 'api']) {
      const result = run(guard.run, { COMPONENTS: components, PROXY_PROTOCOL: '10', APPLY: 'true',
        STAGE: 'dev', CONFIRMED: 'true', STAGE_CONFIG: '{"dev":{"home":"gcp"}}' })
      assert.equal(result.status, components === 'api' ? 0 : 1, components)
    }
    assert.equal(guard.env.PROXY_PROTOCOL, '${{ needs.resolve.outputs.proxy_protocol }}')
  }
})

test('an incompatible API cannot execute candidate tooling with GCP credentials', () => {
  for (const job of [deployment.jobs.plan, deployment.jobs.deploy]) {
    const guard = step(job, 'confirm_env')
    for (const components of ['api', 'api+runner']) {
      const env = { COMPONENTS: components, PROXY_PROTOCOL: '01', APPLY: 'true', STAGE: 'dev',
        CONFIRMED: 'true', STAGE_CONFIG: '{"dev":{"home":"gcp"}}', GITHUB_SHA: 'a'.repeat(40),
        INFRA_SHA: 'b'.repeat(40), VERSION: '' }
      assert.equal(run(guard.run, env).status, 1, components)
      assert.equal(run(guard.run, { ...env, VERSION: 'v1.2.3' }).status, 1)
      assert.equal(run(guard.run, { ...env, VERSION: 'v1.2.3', INFRA_SHA: env.GITHUB_SHA }).status, 0)
      assert.equal(run(guard.run, { ...env, PROXY_PROTOCOL: '11' }).status, 0)
    }
    assert.equal(guard.env.INFRA_SHA, '${{ needs.resolve.outputs.infra_sha }}')
    assert.equal(guard.env.VERSION, '${{ needs.resolve.outputs.version }}')
  }
})

test('GCP preview applies the same protocol checks before credentialed planning', () => {
  const guard = step(deployment.jobs.plan, 'confirm_env')
  const rejected = []
  for (const [components, protocol] of [['runner', '10'], ['api', '01'], ['api+runner', '10'], ['api+runner', '01']] as const) {
    const env = { COMPONENTS: components, APPLY: 'false', STAGE: 'dev', CONFIRMED: 'true',
      STAGE_CONFIG: '{"dev":{"home":"gcp"}}', GITHUB_SHA: 'a'.repeat(40), INFRA_SHA: 'b'.repeat(40), VERSION: '' }
    if (run(guard.run, { ...env, PROXY_PROTOCOL: protocol }).status === 1) rejected.push(components)
    assert.equal(run(guard.run, { ...env, PROXY_PROTOCOL: '11' }).status, 0)
  }
  assert.deepEqual(rejected, ['runner', 'api', 'api+runner', 'api+runner'])
})

test('ref selection pins infrastructure independently of component and workflow branch', t => {
  const directory = mkdtempSync(join(tmpdir(), 'infra-source-'))
  t.after(() => rmSync(directory, { recursive: true, force: true }))
  const workflow = 'a'.repeat(40)
  const candidate = 'e'.repeat(40)
  const output = join(directory, 'output')
  for (const stage of ['dev', 'stage', 'prod']) {
    for (const ref of ['v0.16.1', '#123', candidate]) {
      if (stage === 'prod' && ref !== 'v0.16.1') continue
      const version = ref.startsWith('v') ? ref : ''
      const result = run(step(deployment.jobs.resolve, 'infra').run, { STAGE: stage, COMPONENTS: 'api+runner',
        REF: ref, SELECTOR: ref, VERSION: version, GITHUB_SHA: workflow, CANDIDATE: candidate,
        GITHUB_OUTPUT: output, GITHUB_STEP_SUMMARY: join(directory, 'summary') })
      assert.equal(result.status, 0, result.stderr)
      assert.equal(readFileSync(output, 'utf8').trim().split('\n').at(-1), 'sha=' + (version ? workflow : candidate))
    }
  }
  for (const job of [deployment.jobs.plan, deployment.jobs.deploy]) {
    const checkouts = job.steps.filter((item: any) => item.uses?.startsWith('actions/checkout@'))
    assert.deepEqual(checkouts.map((item: any) => [item.with.ref, item.with.path]), [
      ['${{ github.sha }}', undefined], ['${{ needs.resolve.outputs.infra_sha }}', 'candidate-source'],
    ])
  }
  for (const name of ['mbuild', 'build-staged-runner']) {
    const steps = readAction(name).runs.steps
    assert.equal(steps.find((s: any) => s.uses?.startsWith('actions/checkout')).with.path, 'candidate-source')
    assert.match(steps.find((s: any) => s.uses === './.github/actions/setup-infra').with['source-root'], /candidate-source/)
  }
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
        REF: ref, VERSION: ref.startsWith('v') ? ref : '', SELECTOR: ref, GITHUB_STEP_SUMMARY: join(dir, 'summary'),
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
    assert.equal(readFileSync(output, 'utf8'), `sha=${ref.startsWith('v') ? current : compatible}\n`)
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

test('HEAD and blank select the workflow SHA; a custom branch admits release imports only in dev and stage', t => {
  const cwd = mkdtempSync(join(tmpdir(), 'branch-release-'))
  t.after(() => rmSync(cwd, { recursive: true, force: true }))
  const output = join(cwd, 'output')
  const classify = step(deployment.jobs.resolve, 'classify').run
  const branch = 'refs/heads/feature/deploy-fix'
  const sha = 'a'.repeat(40)
  for (const [stage, ref, workflowRef, allowed, selector] of [
    ['dev', 'HEAD', branch, true, sha], ['dev', '', branch, true, sha],
    ['dev', 'v0.16.1', branch, true, 'v0.16.1'], ['stage', 'v0.16.1', branch, true, 'v0.16.1'],
    ['prod', 'v0.16.1', branch, false, ''], ['prod', 'v0.16.1', 'refs/heads/main', true, 'v0.16.1'],
  ] as const) {
    writeFileSync(output, '')
    const result = run(classify, { STAGE: stage, REF: ref, FALLBACK: sha, GITHUB_REF: workflowRef, GITHUB_OUTPUT: output }, cwd)
    assert.equal(result.status === 0, allowed)
    if (allowed) assert.ok(readFileSync(output, 'utf8').includes('candidate=' + selector + '\n'))
  }

  const git = gitIn(cwd)
  git('init', '-q')
  git('commit', '-qm', 'published source', '--allow-empty')
  const released = git('rev-parse', 'HEAD')
  git('branch', 'v0.16.1')
  const resolve = readAction('resolve-ref').runs.steps[0].run
  const tagged = () => run(resolve, { REF: 'refs/tags/v0.16.1', BRANCH: '', GITHUB_OUTPUT: output }, cwd)
  assert.notEqual(tagged().status, 0)
  git('tag', '-am', 'published', 'v0.16.1')
  assert.equal(tagged().status, 0)
  assert.ok(readFileSync(output, 'utf8').includes('sha=' + released + '\n'))

  const pins = step(deployment.jobs.resolve, 'pins')
  const manifest = process.env.MDEPLOY_TEST_RELEASE ? JSON.parse(readFileSync(process.env.MDEPLOY_TEST_RELEASE, 'utf8')) :
    { tag: 'v0.16.1', sha: released, images: { api: 'sha256:' + 'a'.repeat(64) },
      runner: { manifest: 'sha256:' + 'b'.repeat(64), archive: 'sha256:' + 'c'.repeat(64) } }
  writeFileSync(join(cwd, 'manifest'), JSON.stringify(manifest))
  writeFileSync(join(cwd, 'gh'), '#!/bin/sh\ncase "$2" in view) echo \'{"isDraft":false}\';; download) cp manifest "$RUNNER_TEMP/release-candidate.json";; *) exit 1;; esac\n', { mode: 0o755 })
  for (const workflowSha of [sha, 'e'.repeat(40)]) {
    writeFileSync(output, '')
    const env = { STAGE: 'dev', REF: manifest.tag, TAG: manifest.tag, SELECTOR: manifest.tag, VERSION: manifest.tag,
      COMPONENTS: 'api+runner', CANDIDATE: manifest.sha, GITHUB_SHA: workflowSha, RELEASE_CALLER: '',
      SHA: manifest.sha, PATH: cwd + ':' + process.env.PATH, RUNNER_TEMP: cwd, GITHUB_OUTPUT: output, GITHUB_STEP_SUMMARY: join(cwd, 'summary') }
    assert.equal(run(step(deployment.jobs.resolve, 'infra').run, env, cwd).status, 0)
    assert.equal(run(pins.run, env, cwd).status, 0)
    const [infra, line] = readFileSync(output, 'utf8').trim().split('\n')
    assert.equal(infra, 'sha=' + workflowSha)
    const digests = JSON.parse(line!.slice('digests='.length))
    assert.deepEqual(digests.images, manifest.images)
    assert.deepEqual(digests.runner, manifest.runner)
    assert.notEqual(run(pins.run, { ...env, SHA: '0'.repeat(40) }, cwd).status, 0)
  }
})

test('prod requires the published tag commit on main while dev and stage admit an off-main tag', t => {
  const cwd = mkdtempSync(join(tmpdir(), 'tag-ancestry-'))
  t.after(() => rmSync(cwd, { recursive: true, force: true }))
  const git = gitIn(cwd)
  git('init', '-q', '-b', 'main')
  git('commit', '-qm', 'published main', '--allow-empty')
  git('tag', 'v1.0.0')
  git('checkout', '-qb', 'candidate')
  git('commit', '-qm', 'only on candidate', '--allow-empty')
  git('tag', 'v1.0.1')
  const action = step(deployment.jobs.resolve, 'ref')
  const evaluate = (value: string) => new Function('inputs', 'github', 'return (' +
    (action.with.branch?.slice(3, -2) || "''") + ')')({ stage: value }, { ref_name: 'main' })
  for (const stage of ['prod', 'stage', 'dev']) {
    for (const tag of ['v1.0.0', 'v1.0.1']) {
      const result = run(readAction('resolve-ref').runs.steps[0].run, { REF: 'refs/tags/' + tag, BRANCH: evaluate(stage),
        GITHUB_OUTPUT: join(cwd, 'output') }, cwd)
      assert.equal(result.status === 0, stage !== 'prod' || tag === 'v1.0.0', [stage, tag, result.stderr].join(' '))
    }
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
  assert.match(resolve.with.ref, /refs\/tags\//)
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

test('stable tags import in each stage and missing commit images build', () => {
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
      ['stage', 'v1.2.3', 'release-import'],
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
      assert.equal(fields.version, expected === 'build' ? '' : ref)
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
      assert.equal(address.image, expected === 'build' ? address.sha : `${ref}-${address.sha}`)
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
      assert.match(readFileSync(output, 'utf8'), new RegExp(`^runner=${expected === 'build' ? 'build' : 'skip'}$`, 'm'), stage)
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
    for (const [state, mergeable, allowed, base = 'main'] of [
      ['OPEN', 'MERGEABLE', true],
      ['CLOSED', 'MERGEABLE', false],
      ['OPEN', 'MERGEABLE', false, 'other'],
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
          baseRefName: base,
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
