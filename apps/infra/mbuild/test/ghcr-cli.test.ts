import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import { mkdtempSync, readFileSync, writeFileSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import test, { type TestContext } from 'node:test'
import { fileURLToPath } from 'node:url'

const sha = 'a'.repeat(40)
const tag = `v1.2.3-${sha}`
const mediaType = 'application/vnd.docker.distribution.manifest.v2+json'
const manifest = JSON.stringify({ schemaVersion: 2, mediaType, config: {}, layers: [] })
const digest = `sha256:${createHash('sha256').update(manifest).digest('hex')}`
const cli = fileURLToPath(new URL('../bin/mbuild.ts', import.meta.url))
const loader = fileURLToPath(new URL('../../node_modules/tsx/dist/loader.mjs', import.meta.url))

const fixture = (t: TestContext, cloud = false, prod?: 'aws' | 'gcp' | 'undeclared') => {
  const directory = mkdtempSync(join(tmpdir(), 'mbuild-ghcr-cli-'))
  t.after(() => rmSync(directory, { recursive: true, force: true }))
  const calls = join(directory, 'command-calls')
  const script = (name: string, body: string) => writeFileSync(join(directory, name), `#!/bin/bash\nset -eu\necho ${name} >> "$RUNNER_TEMP/command-calls"\n${body}\n`, { mode: 0o755 })
  const image = { dockerfile: 'Dockerfile', context: '.' }
  const artifacts = prod === undefined ? { api: image } : {
    api: image, proxy: image, 'registry-proxy': image, 'otel-collector': image,
    'secret-server': { ...image, deployStages: ['prod'], deployCloud: 'gcp' },
  }
  writeFileSync(join(directory, 'mstage.env.json'), JSON.stringify({ app: 'cli-test', root: '.', artifacts }))
  const gcp = { home: 'gcp', region: 'us-east1', project: 'project', registry: { kind: 'artifact-registry', repository: 'images', immutableTags: true, scanOnPush: true }, scan: { blockOn: 'DISABLED' } }
  const aws = { home: 'aws', region: 'us-east-1', registry: { ...gcp.registry, kind: 'ecr' }, scan: gcp.scan }
  writeFileSync(join(directory, '.mstage.config.json'), JSON.stringify({ stages: {
    dev: prod === 'aws' ? { ...aws, registry: { ...aws.registry, repository: 'images-dev' } } : gcp,
    ...(prod === 'aws'
      ? { prod: { ...aws, registry: { ...aws.registry, repository: 'images-prod' } } }
      : prod === 'gcp' ? { prod: gcp } : {}),
  } }))
  script('curl', `status=200
case "$*" in
  *'/token?'*) body='{"token":"bearer-token"}'; type='application/json' ;;
  *'/secret-server/manifests/'*) status=404; body='{"errors":[{"code":"MANIFEST_UNKNOWN"}]}'; type='application/json' ;;
  *) body='${manifest}'; type='${mediaType}' ;;
esac
printf '%s\\n%s' "$body" "$status"
if [[ "$*" == *'%{content_type}'* ]]; then printf '\\n%s' "$type"; fi`)
  script('gcloud', `if [[ "$*" == *'repositories describe'* ]]; then printf True;
elif [[ "$*" == *'--format=json'* ]]; then printf '%s' '${JSON.stringify([{ version: digest, tags: [tag] }])}';
elif [[ "$*" == *'images list'* ]]; then printf '%s' '${digest}'; fi`)
  script('aws', `case "$1 $2" in
  "sts get-caller-identity") echo 123456789012 ;;
  "ecr describe-images")
    if [[ "$*" == *images-prod* || "$*" == *-secret-server* ]]; then
      echo ImageNotFoundException >&2
      exit 254
    fi ;;
  "ecr describe-repositories"|"ecr get-login-password") ;;
  *) echo "unexpected mock AWS operation: $1 $2" >&2; exit 99 ;;
esac`)
  script('docker', 'exit 0')
  const env = { ...process.env, PATH: `${directory}:${process.env.PATH}`, MSTAGE_ENV_CONFIG: join(directory, 'mstage.env.json'), MSTAGE_CONFIG: join(directory, cloud ? '.mstage.config.json' : 'missing-stage-config.json'),
    GHCR_USERNAME: 'actor', GHCR_TOKEN: 'test-token', GITHUB_ACTIONS: 'true', GITHUB_REPOSITORY: 'boxlite-ai/boxlite',
    GITHUB_WORKFLOW_REF: 'boxlite-ai/boxlite/.github/workflows/mbuild-release.yml@refs/heads/main', GITHUB_JOB: 'publish', GITHUB_RUN_ID: '123', GITHUB_RUN_ATTEMPT: '1', RUNNER_TEMP: directory }
  return (args: string[], pins = '') => {
    writeFileSync(calls, '')
    const result = spawnSync(process.execPath, ['--import', loader, '--conditions=development', cli, ...args], {
      cwd: directory, env: { ...env, BOXLITE_RELEASE_DIGESTS: pins }, encoding: 'utf8', timeout: 10_000,
    })
    return { ...result, commands: readFileSync(calls, 'utf8').split('\n').filter(Boolean) }
  }
}

for (const command of ['publish', 'verify', 'import-release']) test(`GHCR CLI ${command} executes its production operation`, (t) => {
  const run = fixture(t, command === 'import-release')
  const result = run([command, '--ghcr', 'boxlite-ai/boxlite', '--tag', sha, '--version', 'v1.2.3', ...(command === 'import-release' ? ['--stage', 'dev'] : [])])
  assert.equal(result.status, 0, result.stderr)
  assert.match(result.stdout, command === 'import-release' ? /api=us-east1-docker.pkg.dev\/project\/images\/api:/ : /api=ghcr.io\/boxlite-ai\/boxlite\/api:/)
})

test('import-release rejects malformed check-manifest options before contacting any registry', t => {
  const run = fixture(t, true)
  const args = ['import-release', '--ghcr=example/fixture', '--tag', sha, '--version=v1.2.3', '--stage', 'dev']
  const pins = JSON.stringify({ tag: 'v1.2.3', sha, images: { api: digest } })
  const checked = run([...args, '--check-manifest'], pins)
  assert.equal(checked.status, 0, checked.stderr)
  assert.deepEqual(checked.commands, [])
  for (const flags of [
    ['--check-manifest=true'], ['--check-manifest=false'], ['--check-manifest='],
    ['--check-manifest', 'true'], ['--check-manfiest'],
  ]) {
    const result = run([...args, ...flags], pins)
    assert.deepEqual(result.commands, [], flags.join(' '))
    assert.equal(result.status, 1, flags.join(' '))
    assert.match(result.stderr, /check-manifest|check-manfiest|positional/i)
  }
})

test('import-release reports a missing required image as 66 and malformed pins as 1', t => {
  const run = fixture(t, true, 'gcp')
  const args = ['import-release', '--ghcr', 'example/fixture', '--tag', sha, '--version', 'v1.2.3', '--stage', 'prod']
  const images = { api: digest, proxy: digest, 'registry-proxy': digest, 'otel-collector': digest }
  for (const flags of [[], ['--check-manifest']]) {
    const missing = run([...args, ...flags], JSON.stringify({ tag: 'v1.2.3', sha, images }))
    assert.match(missing.stderr, /missing a digest for secret-server/)
    assert.deepEqual(missing.commands, [])
    assert.equal(missing.status, 66)
    const malformed = run([...args, ...flags], JSON.stringify({ tag: 'v1.2.3', sha, images: { ...images, 'secret-server': 'bad' } }))
    assert.equal(malformed.status, 1)
    assert.match(malformed.stderr, /SHA-256/)
    assert.deepEqual(malformed.commands, [])
  }
})

test('GHCR CLI rejects unsupported operations, incomplete releases and unknown artifacts', (t) => {
  const run = fixture(t, true)
  for (const [args, expected] of [
    [['import-release', '--tag', sha], /requires --ghcr/],
    [['import-release', '--ghcr', 'boxlite-ai/boxlite', '--stage', 'dev', '--tag', sha, '--version', 'v1.2.3', '--check-manifest'],
      /--check-manifest requires BOXLITE_RELEASE_DIGESTS/],
    [['inspect', '--ghcr', 'boxlite-ai/boxlite'], /requires.*verify/],
    [['verify', '--ghcr', 'boxlite-ai/boxlite', '--tag', sha], /requires --version/],
    [['verify', '--ghcr', 'boxlite-ai/boxlite', '--tag', 'short', '--version', 'v1.2.3'], /full commit SHA/],
    [['verify', '--ghcr', 'boxlite-ai/boxlite', '--tag', sha, '--version', 'v1.2.3', '--artifact', 'unknown'], /unknown|declares no artifact/],
  ] as const) {
    const result = run([...args])
    assert.equal(result.status, 1, result.stderr)
    assert.match(result.stderr, expected)
  }
})

for (const prod of ['aws', 'gcp', 'undeclared'] as const) test(`GHCR verify uses the declared prod stage (${prod})`, (t) => {
  const run = fixture(t, true, prod)
  const args = ['verify', '--ghcr', 'boxlite-ai/boxlite', '--tag', sha, '--version', 'v1.2.3', '--stage', 'prod']
  const result = run(args)
  if (prod === 'aws') {
    assert.equal(result.status, 0, result.stderr)
    assert.deepEqual(result.stdout.trim().split('\n').map((line) => line.split('=')[0]).sort(),
      ['api', 'otel-collector', 'proxy', 'registry-proxy'])
  } else if (prod === 'gcp') {
    assert.equal(result.status, 66, result.stderr)
    assert.match(result.stderr, /secret-server/)
  } else {
    for (const check of [result, run([...args, '--artifact', 'api'])]) {
      assert.equal(check.status, 1, check.stdout + check.stderr)
      assert.match(check.stderr, /declares no stage "prod"\. Declared: dev/)
    }
  }
})

test('AWS promotion copies the four images required by prod', (t) => {
  const run = fixture(t, true, 'aws')
  const verified = run(['verify', '--stage', 'dev', '--tag', sha])
  assert.equal(verified.status, 0, verified.stderr)

  const result = run(['promote', '--from', 'dev', '--to', 'prod', '--tag', sha])
  assert.equal(result.status, 0, result.stderr)
  const addresses = result.stdout.trim().split('\n').map((line) => line.split('='))
  assert.deepEqual(addresses.map(([name]) => name).sort(), ['api', 'otel-collector', 'proxy', 'registry-proxy'])
  for (const [name, address] of addresses) assert.match(address!, new RegExp(`/images-prod:${sha}-${name}$`))
})
