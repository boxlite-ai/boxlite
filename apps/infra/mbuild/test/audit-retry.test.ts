import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import test, { type TestContext } from 'node:test'
import { fileURLToPath } from 'node:url'
import { load } from 'js-yaml'
import { actionSteps } from 'mdeploy/workflow-source'
import { manifest } from './ghcr-fixture.ts'

const sha = 'a'.repeat(40)
const cli = fileURLToPath(new URL('../bin/mbuild.ts', import.meta.url))
const loader = fileURLToPath(new URL('../../node_modules/tsx/dist/loader.mjs', import.meta.url))

// Run the real CLI and workflow shell; replace only the external services.
const fixture = (t: TestContext, manager: 'npm' | 'yarn') => {
  const directory = mkdtempSync(join(tmpdir(), 'mbuild-audit-'))
  t.after(() => rmSync(directory, { recursive: true, force: true }))
  const script = (name: string, body: string) =>
    writeFileSync(join(directory, name), `#!/bin/bash\nset -eu\n${body}\n`, { mode: 0o755 })
  writeFileSync(join(directory, 'calls'), '')
  writeFileSync(
    join(directory, 'mstage.env.json'),
    JSON.stringify({
      app: 'audit-test',
      root: '.',
      artifacts: { api: { dockerfile: 'Dockerfile', context: '.' } },
      audit: { manager, directory: '.' },
    }),
  )
  writeFileSync(
    join(directory, '.mstage.config.json'),
    JSON.stringify({
      stages: {
        dev: {
          home: 'gcp',
          region: 'us-east1',
          project: 'audit-test',
          registry: { kind: 'artifact-registry', repository: 'images', immutableTags: true, scanOnPush: true },
          scan: { blockOn: 'DISABLED', timeoutSeconds: 300 },
        },
      },
    }),
  )
  script(
    'gcloud',
    'if [[ "$*" == *"repositories describe"* ]]; then echo True; elif [[ "$*" == *"--format=json"* ]]; then echo "[]"; fi',
  )
  script('docker', 'if [ "$1" = login ]; then cat >/dev/null; exit 0; fi; echo docker >> "$AUDIT_TEST_CALLS"; exit 99')
  // The fake GHCR registry mirrors a real one around a push: the manifest is
  // absent until docker has run, then retained for the registrar's read-back.
  script(
    'curl',
    `if [[ "$*" == *'/token?'* ]]; then
printf '%s\\n200\\napplication/json' '{"token":"test-token"}'
elif grep -qx 'docker' "$AUDIT_TEST_CALLS" 2>/dev/null; then
printf '%s\\n200\\napplication/vnd.docker.distribution.manifest.v2+json' '${manifest}'
else
printf '%s\\n404\\napplication/json' '{"errors":[{"code":"MANIFEST_UNKNOWN"}]}'
fi`,
  )
  script('sleep', 'echo sleep >> "$AUDIT_TEST_CALLS"')
  const audit = 'echo audit >> "$AUDIT_TEST_CALLS"; echo "$AUDIT_TEST_STDOUT"; echo "$AUDIT_TEST_STDERR" >&2; exit 1'
  script('corepack', audit)
  script(
    'npm',
    `if [[ "$1" == --prefix ]]; then ${audit}; fi
shift 3
command=$1
shift 2
exec "$AUDIT_TEST_NODE" --import "$AUDIT_TEST_LOADER" --conditions=development "$AUDIT_TEST_CLI" "$command" "$@"`,
  )
  const env = {
    ...process.env,
    PATH: `${directory}:${process.env.PATH}`,
    MSTAGE_ENV_CONFIG: join(directory, 'mstage.env.json'),
    MSTAGE_CONFIG: join(directory, '.mstage.config.json'),
    AUDIT_TEST_NODE: process.execPath,
    AUDIT_TEST_LOADER: loader,
    AUDIT_TEST_CLI: cli,
    AUDIT_TEST_CALLS: join(directory, 'calls'),
    AUDIT_TEST_STDOUT: 'high severity advisory',
    AUDIT_TEST_STDERR: 'audit diagnostic',
    IMAGE_TAG: sha,
    SHA: sha,
    TARGET_STAGE: 'dev',
    ARTIFACT: 'api',
    MODE: 'release',
    GHCR_REPOSITORY: 'boxlite-ai/boxlite',
    GHCR_USERNAME: 'test-actor',
    GHCR_TOKEN: 'test-token',
    GITHUB_ACTIONS: 'true',
    GITHUB_REPOSITORY: 'boxlite-ai/boxlite',
    GITHUB_WORKFLOW_REF: 'boxlite-ai/boxlite/.github/workflows/mbuild-release.yml@refs/heads/main',
    GITHUB_JOB: 'publish',
    GITHUB_RUN_ID: '123',
    GITHUB_RUN_ATTEMPT: '1',
    RUNNER_TEMP: directory,
    GITHUB_WORKSPACE: directory,
    TAG: 'v1.2.3',
  }
  return {
    env,
    script,
    calls: () => readFileSync(join(directory, 'calls'), 'utf8').trim().split('\n').filter(Boolean),
    run: (command: string, args: string[]) =>
      spawnSync(command, args, {
        cwd: directory,
        env,
        encoding: 'utf8',
        timeout: 30_000,
      }),
  }
}

for (const manager of ['npm', 'yarn'] as const) {
  for (const unavailable of [false, true]) {
    test(`${manager} audit ${unavailable ? 'service failure' : 'finding'} warns and publication proceeds`, (t) => {
      const probe = fixture(t, manager)
      if (unavailable) {
        probe.env.AUDIT_TEST_STDOUT = ''
        probe.env.AUDIT_TEST_STDERR = 'registry unavailable'
      }
      probe.script('docker', 'if [ "$1" = login ]; then cat >/dev/null; exit 0; fi; echo docker >> "$AUDIT_TEST_CALLS"')
      const result = probe.run(process.execPath, [
        '--import',
        loader,
        '--conditions=development',
        cli,
        'publish',
        '--tag',
        sha,
        '--stage',
        'dev',
      ])
      assert.match(result.stderr, new RegExp(`${manager} audit did not pass`))
      assert.match(result.stderr, new RegExp(probe.env.AUDIT_TEST_STDERR))
      if (!unavailable) assert.match(result.stderr, /high severity advisory/)
      assert.deepEqual(probe.calls(), ['audit', 'docker', 'docker'])
      assert.equal(result.status, 0, result.stderr)
    })
  }
}

for (const [filename, job] of [
  ['mbuild.yml', 'mbuild'],
  ['mbuild-release.yml', 'publish'],
]) {
  const workflow = load(
    readFileSync(new URL(`../../../../.github/workflows/${filename}`, import.meta.url), 'utf8'),
  ) as {
    jobs: Record<string, { steps: { name?: string; run?: string }[] }>
  }
  const steps = filename === 'mbuild.yml' ? actionSteps('mbuild') : workflow.jobs[job!]!.steps
  const shell = steps.find((step) => step.name === 'Build and upload')!.run!

  for (const manager of ['npm', 'yarn'] as const) {
    test(`${filename} ${manager} audit warning publishes without retries or annotations`, (t) => {
      const probe = fixture(t, manager)
      if (filename === 'mbuild-release.yml')
        probe.env.MSTAGE_CONFIG = join(probe.env.MSTAGE_ENV_CONFIG, 'no-cloud-stage')
      probe.script('docker', 'if [ "$1" = login ]; then cat >/dev/null; exit 0; fi; echo docker >> "$AUDIT_TEST_CALLS"')
      const result = probe.run('bash', ['-c', shell])
      assert.equal(result.status, 0, result.stderr)
      assert.match(result.stderr, new RegExp(`${manager} audit did not pass`))
      assert.deepEqual(probe.calls(), ['audit', 'docker', 'docker'])
      assert.doesNotMatch(result.stdout, /::error/)
      assert.doesNotMatch(result.stdout, /retrying/)
    })
  }

  // The release publisher retries the Docker upload itself; ghcr-publication tests that boundary.
  if (filename === 'mbuild-release.yml') continue
  for (const scanRefused of [true, false]) {
    test(`${filename} ${scanRefused ? 'stops on scan refusal' : 'retries a transient publication failure'}`, (t) => {
      const probe = fixture(t, 'yarn')
      probe.script(
        'npm',
        `echo publish >> "$AUDIT_TEST_CALLS"
${scanRefused ? 'exit 78' : '[[ $(wc -l < "$AUDIT_TEST_CALLS") -gt 1 ]]'}`,
      )
      const result = probe.run('bash', ['-c', shell])
      assert.equal(result.status, scanRefused ? 1 : 0, result.stderr)
      assert.deepEqual(probe.calls(), scanRefused ? ['publish'] : ['publish', 'sleep', 'publish'])
    })
  }
}
