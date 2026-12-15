// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI
import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import { copyFileSync, mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { basename, delimiter, join } from 'node:path'
import { fileURLToPath } from 'node:url'
import test from 'node:test'
import { data, Evaluator, Lexer, Parser } from '@actions/expressions'
import { load } from 'js-yaml'
import { cacheKey } from '../../../.github/actions/release-build-cache/record.mjs'
import { stageUnits } from '../../../.github/actions/stage-release-draft/stage.mjs'
import { runScript } from './tests/release-cache-action.mjs'
import { draftUnits } from './release-candidate.mjs'
import { registryDownload } from '../mdeploy/stack/runner-registry.ts'
import { buildKey } from './release-build-plan.mjs'

const root = fileURLToPath(new URL('../../../', import.meta.url))
const jobs = load(readFileSync(join(root, '.github/workflows/mbuild-release.yml'), 'utf8')).jobs
const cache = load(readFileSync(join(root, '.github/actions/release-build-cache/action.yml'), 'utf8'))
const hash = bytes => createHash('sha256').update(bytes).digest('hex')
const tag = 'v1.2.3'
const sha = '1'.repeat(40)
const manifest = 'sha256:' + hash('manifest')
const blob = 'sha256:' + hash('runner bytes')

function evaluate(expression, context) {
  const raw = expression.replace(/^\$\{\{\s*|\s*\}\}$/g, '')
  const ast = new Parser(new Lexer(raw).lex().tokens, Object.keys(context), []).parse()
  return new Evaluator(ast, JSON.parse(JSON.stringify(context), data.reviver)).evaluate().coerceString()
}

function fixture(t) {
  const dir = mkdtempSync(join(tmpdir(), 'boxlite-publisher-'))
  t.after(() => rmSync(dir, { recursive: true, force: true }))
  const env = { ...process.env, PATH: dir + delimiter + process.env.PATH, GITHUB_REPOSITORY: 'boxlite-ai/boxlite',
    GITHUB_OUTPUT: join(dir, 'outputs'), RUNNER_TEMP: dir, GITHUB_ACTOR: 'fixture', GH_TOKEN: 'fixture',
    GITHUB_RUN_ATTEMPT: '2', GITHUB_RUN_ID: '10', TAG: tag, SHA: sha, REGISTRY_CONFIG: join(dir, 'auth.json'),
    GITHUB_ACTION_PATH: join(root, '.github/actions/release-build-cache'), GITHUB_WORKSPACE: dir,
    MANIFEST_TAG: tag, MANIFEST_SHA: sha, ARTIFACT_TYPE: 'application/vnd.boxlite.runner.v1', LAYER_TYPE: 'application/gzip',
    DENY_LOGIN: '0', DENY_MANIFEST: '0', DENY_BLOB: '0', BLOB_BYTES: 'runner bytes', REMOTE: manifest, BLOB: blob }
  symlinkSync(root, join(dir, '.release-ci'))
  writeFileSync(env.GITHUB_OUTPUT, '')
  writeFileSync(join(dir, 'oras'), `#!/bin/sh
set -eu
describe_manifest() {
  jq -nc --arg tag "$MANIFEST_TAG" --arg sha "$MANIFEST_SHA" --arg kind "$ARTIFACT_TYPE" --arg media "$LAYER_TYPE" --arg blob "$BLOB" \
    '{artifactType:$kind,annotations:{"org.opencontainers.image.version":$tag,"org.opencontainers.image.revision":$sha},layers:[{digest:$blob,mediaType:$media}]}'
}
case "$1" in
  login) cat >/dev/null; exit "$DENY_LOGIN" ;;
  resolve) test -n "$REMOTE" || exit 1; printf '%s\\n' "$REMOTE" ;;
  manifest|blob)
    test "$2" = fetch
    case "$*" in *verify-ghcr-cache.json*) describe_manifest; exit 0 ;; *anonymous*) ;; *) exit 4 ;; esac
    jq -e '. == {"auths":{}}' "$RUNNER_TEMP/anonymous-registry.json" >/dev/null
    if [ "$1" = manifest ]; then
      test "$DENY_MANIFEST" = 0
      describe_manifest
    else
      test "$DENY_BLOB" = 0
      case "$*" in *'--output -'*) printf '%s' "$BLOB_BYTES" ;; *) exit 5 ;; esac
    fi ;;
  *) exit 6 ;;
esac
`, { mode: 0o755 })
  return { dir, env }
}

test('resolve still plans a full retry when registry login is unavailable', t => {
  const { dir, env } = fixture(t)
  const wheel = JSON.stringify({ scope: buildKey(tag, sha, 10), unit: 'wheels-darwin-arm64', attempt: 1, check: '321', receipt: hash('wheel'), manifest: '' })
  const producer = { name: 'build wheels on macOS', conclusion: 'success', run_attempt: 1,
    check_run_url: 'checks/321', steps: [{ name: 'Build cache receipt ' + wheel, conclusion: 'success' }] }
  writeFileSync(join(dir, 'jobs.json'), JSON.stringify([{ jobs: [producer] }]))
  writeFileSync(join(dir, 'gh'), '#!/bin/sh\ncat "$RUNNER_TEMP/jobs.json"\n', { mode: 0o755 })
  const step = jobs.resolve.steps.find(step => step.id === 'retry')
  const result = spawnSync('bash', ['-c', step.run], { cwd: root, env: { ...env, DENY_LOGIN: '1' }, encoding: 'utf8' })
  assert.equal(result.status, 0, result.stderr)
  assert.equal(JSON.parse(readFileSync(env.GITHUB_OUTPUT, 'utf8').trim().slice(5)).sources['wheels-darwin-arm64'].key, cacheKey(wheel))
  assert.ok(!jobs.resolve.steps.some(step => step.uses?.startsWith('oras-project/')))
})

test('a new full release uses the live SHA-tagged manifest even without a build receipt, cache or release candidate', async t => {
  const { dir, env } = fixture(t)
  const steps = Object.fromEntries(cache.runs.steps.map(step => [step.id, step]))
  const source = '73c5adc1956aa118934b8233ee63575a6d0ed71a'
  const version = 'v0.16.3'
  const build = jobs.publish.steps.find(step => step.name === 'Build and upload')
  const read = name => JSON.parse(readFileSync(join(dir, name), 'utf8'))
  const archive = 'boxlite-runner-' + version + '-linux-amd64.tar.gz'
  writeFileSync(join(dir, archive), 'runner bytes')
  for (const [run, digest] of [
    ['48331881515', 'sha256:49bb86205c1494c69781757ef754b7db7dd200b03f00d3d6ece3299fe8faac67'],
    ['48486255918', 'sha256:7982195d3b536ca3debe2de240369e7647f3efe14372305a8c810ad4df24f8b9'],
  ]) {
    const ref = 'ghcr.io/boxlite-ai/boxlite/api:' + version + '-' + source
    const outputs = await runScript('select', { PLAN: JSON.stringify({ attempt: 1, sources: {}, drafts: {} }), UNIT: 'ghcr-api', GITHUB_RUN_ATTEMPT: '1' })
    assert.equal(evaluate(steps.oras.if, { inputs: { 'registry-ref': ref }, steps: { select: { outputs } } }), 'true')
    for (const unit of ['ghcr-api', 'ghcr-runner']) {
      writeFileSync(env.GITHUB_OUTPUT, '')
      const result = spawnSync('bash', ['-c', steps.registry.run], { cwd: dir, encoding: 'utf8', env: {
        ...env, TAG: version, MANIFEST_TAG: version, MANIFEST_SHA: source, SOURCE_SHA: source, GITHUB_RUN_ID: run, GITHUB_RUN_ATTEMPT: '1', REGISTRY_REF: ref.replace('/api:', '/' + unit.slice(5) + ':'),
        REMOTE: digest, UNIT: unit, DEPENDENCY: archive } })
      assert.equal(result.status, 0, result.stderr)
      assert.equal(readFileSync(env.GITHUB_OUTPUT, 'utf8').trim(), 'hit=true')
      const hit = evaluate(cache.outputs.hit.value, { steps: { registry: { outputs: { hit: 'true' } } } })
      assert.equal(evaluate(build.if, { steps: { cache: { outputs: { hit } } } }), 'false')
      assert.deepEqual(read('producer.json'), { sha: source, run: Number(run), attempt: 1 })
      if (unit === 'ghcr-api') assert.deepEqual(read('image.json'), [{ artifact: 'api', digest }])
      else assert.deepEqual(read('runner.json'), { manifest: digest, archive: blob })
    }
  }
  writeFileSync(env.GITHUB_OUTPUT, '')
  const missing = spawnSync('bash', ['-c', steps.registry.run], { cwd: dir, env: { ...env,
    REGISTRY_REF: 'ghcr.io/boxlite-ai/boxlite/api:missing', REMOTE: '', UNIT: 'ghcr-api', SOURCE_SHA: source } })
  assert.equal(missing.status, 0)
  assert.equal(readFileSync(env.GITHUB_OUTPUT, 'utf8'), '')
  assert.equal(evaluate(build.if, { steps: { cache: { outputs: {} } } }), 'true')
  for (const job of [jobs.publish, jobs['publish-runner']]) {
    assert.ok(job.concurrency.group)
    assert.ok(job.steps.find(step => step.id === 'cache').with['registry-ref'])
    assert.match(job.steps.find(step => step.id === 'built').if, /steps.cache.outputs.hit != 'true'/)
  }
})

test('a cached Runner must be anonymously downloadable before pins are uploaded', t => {
  const { dir, env } = fixture(t)
  const job = jobs['publish-runner']
  const upload = job.steps.findIndex(step => step.with?.name === 'ghcr-runner')
  const step = job.steps.slice(0, upload).find(step => step.run?.includes('anonymous-registry.json'))
  const hit = { steps: { cache: { outputs: { hit: 'true' } } } }
  assert.ok(step && (!step.if || evaluate(step.if, hit) === 'true'), 'a cache hit skips anonymous verification')
  writeFileSync(join(dir, 'runner.json'), JSON.stringify({ manifest, archive: blob }))
  writeFileSync(join(dir, 'boxlite-runner-' + tag + '-linux-amd64.tar.gz'), 'runner bytes')
  for (const [overrides, success] of [[{}, true], [{ BLOB: 'sha256:' + hash('wrong layer') }, false], [{ DENY_MANIFEST: '1' }, false], [{ DENY_BLOB: '1' }, false],
    [{ BLOB_BYTES: 'wrong bytes' }, false], [{ REMOTE: 'sha256:' + hash('replacement') }, false]]) {
    const result = spawnSync('bash', ['-c', step.run], { cwd: dir, env: { ...env, ...overrides }, encoding: 'utf8' })
    assert.equal(result.status === 0, success, JSON.stringify(overrides) + ' ' + result.stderr)
  }
})

test('an unavailable registry cache probe leaves the normal publisher runnable', t => {
  const { dir, env } = fixture(t)
  const setup = cache.runs.steps.find(step => step.uses?.startsWith('oras-project/'))
  const registry = cache.runs.steps.find(step => step.id === 'registry')
  const build = jobs.publish.steps.find(step => step.id === 'built')
  for (const failure of ['login', 'install']) {
    const context = { inputs: { 'registry-ref': 'ghcr.io/test/image:tag' }, steps: {
      select: { outputs: { active: 'true' } },
      registry: { outputs: {} }, draft: { outputs: {} }, verify: { outputs: {} },
    } }
    const installed = failure !== 'install'
    assert.equal(evaluate(setup.if, context), 'true')
    context.steps[setup.id] = { outcome: installed ? 'success' : 'failure' }
    const probe = evaluate(registry.if, context) === 'true'
    const result = probe && spawnSync('bash', ['-e', '-c', registry.run], { cwd: dir, encoding: 'utf8',
      env: { ...env, REGISTRY_REF: context.inputs['registry-ref'], MANIFEST: manifest.slice(7), DENY_LOGIN: '23' } })
    if (failure === 'login') assert.equal(result.status, 23, 'exercise the login error')
    else assert.equal(probe, false, 'failed setup skips the probe')
    const canProceed = (installed || setup['continue-on-error'] === true)
      && (!probe || result.status === 0 || registry['continue-on-error'] === true)
    const hit = evaluate(cache.outputs.hit.value, context)
    assert.equal(readFileSync(env.GITHUB_OUTPUT, 'utf8'), '')
    assert.equal(canProceed && evaluate(build.if, { steps: { cache: { outputs: { hit } } } }) === 'true', true,
      failure + ' failure prevented the image rebuild')
  }
})

test('Runner rebuilds its GHCR layer when the fresh archive differs from the build-only archive', t => {
  const { dir, env } = fixture(t)
  const registry = cache.runs.steps.find(step => step.id === 'registry')
  const build = jobs['publish-runner'].steps.find(step => step.id === 'built')
  const archive = 'boxlite-runner-' + tag + '-linux-amd64.tar.gz'
  for (const [bytes, expected] of [['new archive timestamps', false], ['runner bytes', true]]) {
    writeFileSync(join(dir, archive), bytes)
    writeFileSync(env.GITHUB_OUTPUT, '')
    const result = spawnSync('bash', ['-ec', registry.run], { cwd: dir, encoding: 'utf8',
      env: { ...env, UNIT: 'ghcr-runner', SOURCE_SHA: sha, DEPENDENCY: archive, REGISTRY_REF: 'ghcr.io/example/runner:' + tag + '-' + sha } })
    assert.equal(result.status, 0, result.stderr)
    const hit = readFileSync(env.GITHUB_OUTPUT, 'utf8').includes('hit=true')
    assert.equal(hit, expected, 'remote layer must match the current archive')
    assert.equal(evaluate(build.if, { steps: { cache: { outputs: { hit: String(hit) } } } }), String(!expected))
  }
  assert.equal(registry.env.DEPENDENCY, '${{ inputs.dependency }}')
})

test('a restored Runner with a stale checksum reuses GHCR and passes checksum verification in the candidate', async t => {
  const { dir, env } = fixture(t)
  env.GITHUB_RUN_ATTEMPT = '1'
  const archive = 'boxlite-runner-' + tag + '-linux-amd64.tar.gz'
  const checksum = archive + '.sha256'
  const draft = { [archive]: 'runner bytes', [checksum]: hash('previous archive') + '  ' + archive + '\n' }
  const assets = Object.entries(draft).map(([name, bytes], index) => ({
    name, id: index + 1, state: 'uploaded', size: Buffer.byteLength(bytes), digest: 'sha256:' + hash(bytes),
  }))
  const group = 'runner-linux-amd64'
  const artifactDir = join(dir, 'staged', group)
  const result = await stageUnits({
    plan: { tag, sha, attempt: 1, drafts: draftUnits({ tag, platforms: [], assets, wheels: {} }) },
    platforms: [], run: Number(env.GITHUB_RUN_ID),
    download({ name }, destination) { writeFileSync(join(destination, name), draft[name]) },
    client: {
      uploadArtifact(name, paths) {
        assert.equal(name, group)
        mkdirSync(artifactDir, { recursive: true })
        for (const file of paths) copyFileSync(file, join(artifactDir, basename(file)))
      },
    },
  })
  assert.deepEqual(result.prepared, ['runner'])

  const pinsDir = join(dir, 'staged', 'ghcr-runner')
  mkdirSync(pinsDir)
  const registry = cache.runs.steps.find(step => step.id === 'registry')
  const probe = spawnSync('bash', ['-ec', registry.run], { cwd: pinsDir, encoding: 'utf8', env: {
    ...env, SOURCE_SHA: sha, UNIT: 'ghcr-runner', DEPENDENCY: join(artifactDir, archive),
    REGISTRY_REF: 'ghcr.io/boxlite-ai/boxlite/runner:' + tag + '-' + sha,
  } })
  assert.equal(probe.status, 0, probe.stderr)
  assert.equal(readFileSync(env.GITHUB_OUTPUT, 'utf8').trim(), 'hit=true')

  mkdirSync(join(dir, '.github'))
  copyFileSync(join(root, '.github/ci-config.json'), join(dir, '.github/ci-config.json'))
  writeFileSync(join(dir, 'gh'), `#!/bin/sh
case "$*" in
  *commits/refs%2Ftags%2F*) echo '{"sha":"${sha}"}' ;;
  *actions/runs/10/artifacts*) echo '[{"artifacts":[{"name":"${group}","id":1},{"name":"ghcr-runner","id":2}]}]' ;;
  *) exit 1 ;;
esac
`, { mode: 0o755 })
  const candidate = join(dir, 'candidate')
  const stage = spawnSync(process.execPath, [join(root, 'apps/infra/scripts/release-candidate.mjs'), 'component'], {
    cwd: dir, encoding: 'utf8', env: { ...env, COMPONENT_GROUP: group, IMAGES: '[]', RELEASE_ASSET_DIR: candidate },
  })
  assert.equal(stage.status, 0, stage.stderr)
  const verify = spawnSync('sha256sum', ['-c', checksum], { cwd: candidate, encoding: 'utf8' })
  assert.equal(verify.status, 0, verify.stdout + verify.stderr)
})

test('unverified Runner downloads schedule only the Runner for rebuilding', async t => {
  const archive = 'boxlite-runner-' + tag + '-linux-amd64.tar.gz'
  const sdk = 'boxlite-c-' + tag + '-linux-x64-gnu.tar.gz'
  const bytes = 'runner bytes'
  const platforms = [{ target: 'linux-x64-gnu' }]
  for (const [reason, digest, downloaded] of [
    ['one changed byte at the same size', 'sha256:' + hash(bytes), 'Runner bytes'],
    ['missing GitHub digest', null, bytes],
    ['malformed GitHub digest', hash(bytes), bytes],
  ]) {
    await t.test(reason, async () => {
      const files = { [sdk]: 'sdk bytes', [archive]: downloaded, [archive + '.sha256']: hash(bytes) + '  ' + archive + '\n' }
      const assets = Object.entries(files).map(([name, content], index) => ({
        id: index + 1, state: 'uploaded', name, size: Buffer.byteLength(content),
        digest: name === archive ? digest : 'sha256:' + hash(content),
      }))
      const drafts = draftUnits({ tag, platforms, assets, wheels: {} })
      const uploads = []
      const result = await stageUnits({
        plan: { tag, sha, attempt: 1, drafts }, platforms, run: 10,
        download({ name }, directory) { writeFileSync(join(directory, name), files[name]) },
        client: { uploadArtifact(name) { uploads.push(name) } },
      })
      assert.deepEqual(result.prepared, ['c-linux-x64-gnu'])
      assert.deepEqual(uploads, ['c-sdk-linux-x64-gnu'])
    })
  }
})

test('Runner GHCR reuse and anonymous verification enforce the host manifest contract', t => {
  const { dir, env } = fixture(t)
  const archive = 'boxlite-runner-' + tag + '-linux-amd64.tar.gz'
  writeFileSync(join(dir, archive), 'runner bytes')
  writeFileSync(join(dir, 'runner.json'), JSON.stringify({ manifest, archive: blob }))
  const probe = cache.runs.steps.find(step => step.id === 'registry')
  const anonymous = jobs['publish-runner'].steps.find(step => step.run?.includes('anonymous-registry.json'))
  const hostCheck = registryDownload.split("<<'VERIFY_RUNNER'\n")[1].split('\nVERIFY_RUNNER')[0]
  for (const overrides of [{}, { MANIFEST_SHA: '0'.repeat(40) }, { MANIFEST_TAG: 'v0.0.1' },
    { ARTIFACT_TYPE: 'application/octet-stream' }, { LAYER_TYPE: 'application/zip' }]) {
    writeFileSync(env.GITHUB_OUTPUT, '')
    const scenario = { ...env, ...overrides, UNIT: 'ghcr-runner', DEPENDENCY: archive, SOURCE_SHA: sha,
      REGISTRY_REF: 'ghcr.io/example/runner:' + tag + '-' + sha }
    const run = step => spawnSync('bash', ['-ec', step.run], { cwd: dir, encoding: 'utf8', env: scenario })
    const manifestBytes = spawnSync('oras', ['manifest', 'fetch', '--registry-config', 'verify-ghcr-cache.json', 'fixture'], { env: scenario })
    assert.equal(manifestBytes.status, 0)
    const path = join(dir, 'manifest.json')
    writeFileSync(path, manifestBytes.stdout)
    const host = spawnSync('python3', ['-c', hostCheck, path, tag, sha, blob])
    assert.equal(host.status === 0, Object.keys(overrides).length === 0, JSON.stringify(overrides))
    const result = run(probe)
    assert.equal(result.status, 0, result.stderr)
    assert.equal(readFileSync(env.GITHUB_OUTPUT, 'utf8').includes('hit=true'), host.status === 0, JSON.stringify(overrides))
    assert.equal(run(anonymous).status === 0, host.status === 0, JSON.stringify(overrides))
  }
})
