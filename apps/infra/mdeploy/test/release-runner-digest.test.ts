import { kernelDeployment } from '../stack/runner-kernel.ts'
import assert from 'node:assert/strict'
import { test, type TestContext } from 'node:test'
import { resolveRunnerBinary } from '../stack/runner-binary.ts'
import { renderRunnerBoot, renderRunnerBootInstaller } from '../stack/runner-boot.ts'
import { renderUpgradePayload, renderPolicyScripts, renderHostConvergence, upgradeTrigger } from '../stack/runner-upgrade.ts'

import { createHash } from 'node:crypto'
import { existsSync, linkSync, mkdirSync, chmodSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { tmpdir } from 'node:os'
import { execFileSync, spawnSync } from 'node:child_process'
import { registrySetup, recordRunnerDigest, runnerDigestFile } from '../stack/runner-registry.ts'

const sha = 'a'.repeat(40)
function target(manifest: string, archive: string, version = '1.2.3') {
  const environment = {
    VERSION: version,
    BOXLITE_RELEASE_DIGESTS: JSON.stringify({
      tag: 'v' + version,
      sha,
      runner: { manifest, archive },
    }),
  }
  const binary = resolveRunnerBinary({ configRoot: process.cwd(), environment })
  return { binary, identity: binary.identity, port: 3003 }
}
const digest = (digit: string) => 'sha256:' + digit.repeat(64)
test('draft host installs using the release candidate alone', () => {
  const candidate = target(digest('1'), digest('2'))
  const boot = renderRunnerBoot({
    ...candidate,
    apiUrl: 'https://api.example.com',
    otlpUrl: 'http://localhost:4318',
    environment: {},
    platform: {
      hostAddress: '',
      installVolumeMount: '',
      prepareKvm: '',
      prepareHome: '',
      startWrapper: null,
      unitEnvironment: {},
    },
  })
  const script = Buffer.from(boot, 'base64').toString()
  assert.ok(script.includes(digest('1')) && script.includes(digest('2')), 'host discarded the candidate pins')
  assert.ok(!script.includes('github.com/boxlite-ai/boxlite/releases/download/v1.2.3/'))
})
test('replacing a same-version runner changes both upgrade trigger and payload', () => {
  const old = target(digest('1'), digest('2'))
  const next = target(digest('3'), digest('4'))
  assert.notEqual(upgradeTrigger(old), upgradeTrigger(next))
  assert.notEqual(renderUpgradePayload(old), renderUpgradePayload(next))
})

test('fresh host verifies GHCR bytes without a Release attachment; a replaced digest reaches the swap', (t) => {
  const dir = mkdtempSync(join(tmpdir(), 'release-runner-'))
  t.after(() => rmSync(dir, { recursive: true, force: true }))
  const archive = 'candidate archive'
  const hash = (data: string) => 'sha256:' + createHash('sha256').update(data).digest('hex')
  const layer = hash(archive)
  const manifest = JSON.stringify({
    artifactType: 'application/vnd.boxlite.runner.v1',
    annotations: { 'org.opencontainers.image.version': 'v1.2.3', 'org.opencontainers.image.revision': sha },
    layers: [{ digest: layer, mediaType: 'application/gzip' }],
  })
  const image = hash(manifest)
  const candidate = target(image, layer)
  const boot = Buffer.from(
    renderRunnerBoot({
      ...candidate,
      apiUrl: 'https://api.example.com',
      otlpUrl: 'http://localhost:4318',
      environment: {},
      platform: {
        hostAddress: '',
        installVolumeMount: '',
        prepareKvm: '',
        prepareHome: '',
        startWrapper: null,
        unitEnvironment: {},
      },
    }),
    'base64',
  ).toString()
  const start = boot.indexOf('RUNNER_TAG=')
  const end = boot.indexOf('\n(\n  set -e', start)
  assert.ok(start >= 0 && end > start)
  const download = boot.slice(start, end).replaceAll('/tmp/boxlite-runner.', dir + '/download.')
    .replaceAll(runnerDigestFile, join(dir, 'installed'))
  writeFileSync(join(dir, 'manifest'), manifest)
  writeFileSync(join(dir, 'bytes'), archive)
  const mock = `curl() {
    case "$*" in
      *ghcr.io/token*) printf '%s' '{"token":"fixture"}' ;;
      *ghcr.io/v2/boxlite-ai/boxlite/runner/manifests/${image}*) cp "$FIXTURE/manifest" "\${@: -1}" ;;
      *ghcr.io/v2/boxlite-ai/boxlite/runner/blobs/${layer}*) cp "$FIXTURE/bytes" "\${@: -1}" ;;
      *127.0.0.1*) printf '%s' '{"version":"1.2.3"}' ;;
      *) return 22 ;;
    esac
  }
  systemctl() { echo 123; }`
  const run = (fragment: string) =>
    spawnSync('bash', ['-c', 'set -euo pipefail\n' + mock + '\n' + fragment], {
      encoding: 'utf8',
      env: { ...process.env, FIXTURE: dir },
    })
  let result = run(download)
  assert.equal(result.status, 0, result.stderr)
  assert.equal(readFileSync(join(dir, 'download.tar.gz'), 'utf8'), archive)
  writeFileSync(join(dir, 'bytes'), 'wrong archive')
  assert.notEqual(run(download).status, 0)
  writeFileSync(join(dir, 'manifest'), manifest + ' ')
  assert.notEqual(run(download).status, 0)

  const script = renderUpgradePayload(candidate)
  const guardEnd = script.indexOf('\nfi\n', script.indexOf('already serving $TARGET'))
  const guard = script
    .slice(script.indexOf('TARGET='), guardEnd + 4)
    .replaceAll(runnerDigestFile, join(dir, 'installed'))
    .replaceAll('/proc/$pid/exe', join(dir, 'binary'))
    .replaceAll('/usr/local/bin/boxlite-runner', join(dir, 'binary'))
    .replaceAll('/etc/systemd/system/boxlite-runner.service', join(dir, 'unit'))
  writeFileSync(join(dir, 'binary'), 'fixture')
  chmodSync(join(dir, 'binary'), 0o755)
  writeFileSync(join(dir, 'unit'), 'fixture')
  writeFileSync(join(dir, 'installed'), image + ' ' + layer + ' ' + hash('fixture').slice(7) + '\n')
  result = run(guard + '\necho SWAP')
  assert.equal(result.status, 0, result.stderr)
  assert.doesNotMatch(result.stdout, /SWAP/)
  writeFileSync(join(dir, 'installed'), digest('3') + ' ' + digest('4') + '\n')
  result = run(guard + '\necho SWAP')
  assert.equal(result.status, 0, result.stderr)
  assert.match(result.stdout, /SWAP/)
})

test('version-only manual installation reads the same pins from the published receipt', () => {
  const manual = resolveRunnerBinary({ configRoot: process.cwd(), environment: { VERSION: '1.2.3' } })
  const receipt = { tag: 'v1.2.3', sha, runner: { manifest: digest('a'), archive: digest('b') } }
  assert.ok(manual.release)
  const script = registrySetup(manual.release)
  const read = (data: object) =>
    spawnSync(
      'bash',
      [
        '-c',
        `set -euo pipefail
curl() {
  [[ "$*" == *"https://github.com/boxlite-ai/boxlite/releases/download/v1.2.3/release-candidate.json" ]] || return 22
  printf '%s' "$RECEIPT"
}
${script}
printf '%s %s %s' "$RUNNER_MANIFEST" "$RUNNER_ARCHIVE" "$RUNNER_REVISION"`,
      ],
      { encoding: 'utf8', env: { ...process.env, RECEIPT: JSON.stringify(data) } },
    )
  const selected = read(receipt)
  assert.equal(selected.status, 0, selected.stderr)
  assert.equal(selected.stdout, [receipt.runner.manifest, receipt.runner.archive, sha].join(' '))
  assert.notEqual(read({ ...receipt, tag: 'v1.2.4' }).status, 0)
  assert.notEqual(read({ ...receipt, runner: { ...receipt.runner, archive: 'invalid' } }).status, 0)
  assert.match(read({}).stderr, /backfill/i, 'missing metadata must identify the required backfill')
  assert.throws(() => target(digest('a'), 'invalid'), /Invalid release candidate pins/)
})

test('concurrent host installers stop before reading or swapping the installed Runner', (t) => {
  const dir = mkdtempSync(join(tmpdir(), 'runner-lock-'))
  t.after(() => rmSync(dir, { recursive: true, force: true }))
  const item = target(digest('1'), digest('2'))
  const boot = renderRunnerBoot({
    ...item,
    environment: {},
    apiUrl: 'https://api.example.com',
    otlpUrl: 'http://localhost:4318',
    platform: {
      hostAddress: '',
      installVolumeMount: '',
      prepareHome: '',
      prepareKvm: '',
      unitEnvironment: {},
      startWrapper: null,
    },
  })
  const lock = join(dir, 'boxlite-runner-upgrade.lock')
  for (const payload of [
    renderUpgradePayload(item),
    renderHostConvergence(item),
    Buffer.from(boot, 'base64').toString(),
  ]) {
    const start = payload.indexOf('exec 8>')
    const guard = payload.indexOf('if [ ! -x /usr/local/bin/boxlite-runner ]', start)
    const end = guard < 0 ? payload.indexOf('read_installed_version() {', start) : guard
    const critical = payload
      .slice(Math.max(0, start), end)
      .replaceAll('/run/lock/boxlite-runner-upgrade.lock', lock)
      .replace('flock -w 120 8', 'flock -n 8')
    const run = (held: boolean) =>
      spawnSync(
        'bash',
        [
          '-ec',
          (held ? 'exec 9>"$TEST_LOCK"; flock -n 9; ' : '') + '(\n' + (start < 0 ? '' : critical) + '\necho READY\n)',
        ],
        { env: { ...process.env, TEST_LOCK: lock }, encoding: 'utf8' },
      )
    assert.notEqual(run(true).status, 0, 'a second installer entered the binary swap')
    assert.equal(run(false).status, 0, 'lock must release when the installer exits')
  }
})

test('an offline enrolled Runner accepts a forward repair only for its verified installed binary', (t) => {
  const dir = mkdtempSync(join(tmpdir(), 'runner-offline-'))
  t.after(() => rmSync(dir, { recursive: true, force: true }))
  const binary = join(dir, 'boxlite-runner')
  const unit = join(dir, 'unit')
  writeFileSync(binary, 'installed bytes', { mode: 0o755 })
  writeFileSync(unit, '')
  const onHost = (script: string) => spawnSync('bash', ['-c', [
    'systemctl() { return 0; }; curl() { return 22; }; sleep() { :; }',
    script.replaceAll('/usr/local/bin/boxlite-runner', binary)
      .replaceAll('/run/lock/', dir + '/')
      .replaceAll('/etc/systemd/system/boxlite-runner.service', unit),
  ].join('\n')], { encoding: 'utf8' })
  const candidate = { ...target(digest('a'), digest('b')), requireServingVersion: true }
  const validate = renderPolicyScripts(candidate).validate
  const installed = (version: string) => {
    const receipt = registrySetup({ tag: 'v' + version, pins: { manifest: digest('1'), archive: digest('2'), sha } })
    const result = onHost('set -euo pipefail\n' + receipt + '\n' + recordRunnerDigest)
    assert.equal(result.status, 0, result.stderr)
  }
  assert.equal(onHost(validate).status, 1, 'missing evidence must fail closed')
  installed('1.2.2')
  const forward = onHost(validate)
  assert.equal(forward.status, 101, 'expected OS Config to repair the offline host: ' + forward.stderr)
  for (const version of ['1.2.3', '1.2.4']) {
    installed(version)
    assert.notEqual(onHost(validate).status, 101, version)
  }
  installed('1.2.2')
  writeFileSync(binary, 'manual replacement')
  assert.equal(onHost(validate).status, 1, 'a stale record cannot authorize a repair')
})

function healthyRunner(t: TestContext, source: 'release' | 'build', bytes = 'verified release', version = '1.2.3') {
  const dir = mkdtempSync(join(tmpdir(), 'runner-backfill-'))
  t.after(() => rmSync(dir, { recursive: true, force: true }))
  const binary = join(dir, 'boxlite-runner')
  const running = join(dir, 'proc/123/exe')
  mkdirSync(dirname(running), { recursive: true })
  writeFileSync(binary, bytes, { mode: 0o755 })
  linkSync(binary, running)
  writeFileSync(join(dir, 'unit'), '')
  const archive = join(dir, 'archive')
  execFileSync('tar', ['-czf', archive, '-C', dir, 'boxlite-runner'])
  const hash = (bytes: Buffer | string) => 'sha256:' + createHash('sha256').update(bytes).digest('hex')
  const layer = hash(readFileSync(archive))
  const manifest = JSON.stringify({ artifactType: 'application/vnd.boxlite.runner.v1',
    annotations: { 'org.opencontainers.image.version': 'v' + version, 'org.opencontainers.image.revision': sha },
    layers: [{ digest: layer, mediaType: 'application/gzip' }] })
  writeFileSync(join(dir, 'manifest'), manifest)
  const release = target(hash(manifest), layer, version)
  assert.ok(release.binary.release)
  const staged = resolveRunnerBinary({ configRoot: process.cwd(),
    environment: { VERSION: '1.2.3', RUNNER_ARTIFACT_SOURCE: 'build', RUNNER_ARTIFACT_REF: sha },
    staging: { cloud: 'gcp', bucket: 'runner-stage-artifacts' } })
  const artifact = source === 'release' ? release.binary : staged
  writeFileSync(join(dir, 'checksum'), layer.slice(7) + '  ' + staged.tarballName + '\n')
  const current = { ...release, identity: artifact.identity, binary: artifact, requireServingVersion: true }
  const next = { ...current, identity: '1.2.4', binary: { ...release.binary, identity: '1.2.4',
    release: { ...release.binary.release, tag: 'v1.2.4' } } }
  const run = (script: string, healthy = true) => {
    const host = script
      .replaceAll('/usr/local/bin/boxlite-runner', binary)
      .replaceAll('/etc/systemd/system/boxlite-runner.service', join(dir, 'unit'))
      .replaceAll('/run/lock/', dir + '/')
      .replaceAll('/proc/', dir + '/proc/')
      .replaceAll('runner_kernel_matches() {', 'runner_kernel_matches() { return 0;')
    const mocks = `systemctl() {
  if [[ "$*" == *google-startup-scripts.service* ]]; then
    printf '%s\\n' LoadState=loaded Type=oneshot ActiveState=inactive SubState=dead Result=success ExecMainExitTimestampMonotonic=12345
    return
  fi
  case "$1" in
    show)
      if [[ -f "$DIR/change-pid" && -f "$DIR/pid-read" ]]; then echo 456; else echo 123; fi
      touch "$DIR/pid-read" ;;
    is-enabled|is-active) return 0 ;;
    stop|daemon-reload|start)
      echo "$*" >> "$MUTATIONS"
      if [[ "$1" == start && ! -f "$DIR/keep-running-bytes" ]]; then
        rm -f "$DIR/proc/123/exe" && ln "$DIR/boxlite-runner" "$DIR/proc/123/exe"
      fi ;;
    *) return 1 ;;
  esac
}
curl() { case "$*" in
  *127.0.0.1*) [[ "$HEALTHY" == true ]] && echo '{"version":"${current.identity}"}' ;;
  *ghcr.io/token*) echo '{"token":"fixture"}' ;;
  */manifests/${hash(manifest)}*) cp "$DIR/manifest" "\${@: -1}" ;;
  */blobs/${layer}*) echo download >> "$DIR/downloads"; cp "$DIR/archive" "\${@: -1}" ;;
  *) return 22 ;; esac; }
gcloud() { case "$3" in
  "${staged.tarballUrl}") cp "$DIR/archive" "$4" ;;
  "${staged.checksumUrl}") cp "$DIR/checksum" "$4" ;;
  *) return 1 ;; esac; }
sleep() { :; }
export -f systemctl curl sleep gcloud`
    return spawnSync('bash', ['-c', mocks + '\n' + host], { encoding: 'utf8',
      env: { ...process.env, DIR: dir, HEALTHY: String(healthy), MUTATIONS: join(dir, 'mutations') } })
  }
  const receipt = run('set -eu\n' + registrySetup(release.binary.release) + '\n' + recordRunnerDigest)
  assert.equal(receipt.status, 0, receipt.stderr)
  rmSync(binary + '.installed-version')
  const bootOn = (installedBinary: string, mock = '') => {
    const installer = renderRunnerBootInstaller(current.binary)
      .replaceAll('/usr/local/bin/', dirname(installedBinary) + '/')
      .replaceAll('/tmp/boxlite-runner.', join(dir, 'download.'))
    return run('set -euo pipefail\n' + mock + '\n' + installer + '\necho CONTINUE_BOOT')
  }
  return { dir, binary, running, current, next, hash, run, bootOn }
}

for (const path of ['enrolled', 'unenrolled', 'SSM'] as const) {
  test(`ordinary ${path} updates keep a boot-installed release ahead of the live process`, t => {
    const host = healthyRunner(t, 'release')
    const newer = healthyRunner(t, 'release', 'newer executable', '1.3.0')
    const { binary, running, current, dir, run } = host
    const target = { ...current, requireServingVersion: path === 'enrolled' }
    const files = [binary, binary + '.installed-version', binary + '.oci-digest']
    const snapshot = () => files.map(file => readFileSync(file, 'utf8'))
    const initial = readFileSync(running, 'utf8')
    writeFileSync(binary + '.installed-version', current.identity + ' ' + host.hash(initial).slice(7) + '\n')

    // The old process keeps its inode across the boot installer's rename.
    const boot = newer.bootOn(binary)
    assert.equal(boot.status, 0, boot.stderr)
    const installed = snapshot()
    assert.equal(installed[0], 'newer executable')
    assert.match(installed[1] ?? '', /^1\.3\.0 /)
    assert.equal(readFileSync(running, 'utf8'), initial)
    assert.equal(host.bootOn(binary).status, 0)
    assert.deepEqual(snapshot(), installed)

    const apply = (allowDowngrade: boolean) => {
      const request = { ...target, allowDowngrade }
      if (path === 'SSM') return run(renderHostConvergence(request))
      const policy = renderPolicyScripts({ ...request, waitForStartup: true })
      assert.equal(run(policy.validate).status, 101)
      return run(policy.enforce)
    }
    const ordinary = apply(false)
    assert.equal(ordinary.status, path === 'SSM' ? 0 : 100, ordinary.stdout + ordinary.stderr)
    assert.deepEqual(snapshot(), installed, 'a normal rollout downgraded the installed release')
    assert.equal(existsSync(join(dir, 'mutations')), false)
    assert.equal(existsSync(join(dir, 'downloads')), false)
    assert.match(ordinary.stdout, /refusing to downgrade/)

    const rollback = apply(true)
    assert.equal(rollback.status, path === 'SSM' ? 0 : 100, rollback.stdout + rollback.stderr)
    assert.equal(readFileSync(binary, 'utf8'), initial)
    assert.equal(readFileSync(running, 'utf8'), initial)
    assert.match(readFileSync(binary + '.installed-version', 'utf8'), /^1\.2\.3 /)
    assert.equal(readFileSync(join(dir, 'downloads'), 'utf8'), 'download\n')
  })
}

test('failed boot extraction preserves the live executable and receipts for retry', t => {
  const host = healthyRunner(t, 'release')
  const replacement = healthyRunner(t, 'release', 'new build')
  rmSync(host.binary)
  assert.equal(host.bootOn(host.binary).status, 0)
  const records = [host.binary, host.binary + '.installed-version', host.binary + '.oci-digest']
  const before = records.map(path => readFileSync(path, 'utf8'))
  const partial = replacement.bootOn(host.binary, 'tar() { printf partial > "$4/boxlite-runner"; return 2; }')
  assert.equal(partial.status, 2, partial.stderr)
  assert.equal(readFileSync(host.binary, 'utf8'), before[0])
  assert.deepEqual(records.map(path => readFileSync(path, 'utf8')), before)
  assert.equal(replacement.bootOn(host.binary).status, 0)
  assert.equal(readFileSync(host.binary, 'utf8'), 'new build')
})

for (const waitForStartup of [false, true]) {
  for (const enrolled of [true, false]) {
    test(`ordinary release cannot certify a live process without its unit (startup=${waitForStartup}, enrolled=${enrolled})`, t => {
      const { dir, current, binary, hash, running, run } = healthyRunner(t, 'release')
      writeFileSync(binary + '.installed-version', current.identity + ' ' + hash(readFileSync(binary)).slice(7) + '\n')
      rmSync(running)
      writeFileSync(running, 'previous build of 1.2.3')
      rmSync(join(dir, 'unit'))
      const scripts = renderPolicyScripts({ ...current, requireServingVersion: enrolled, waitForStartup })
      for (const script of Object.values(scripts)) {
        const result = run(script)
        assert.notEqual(result.status, 100, result.stdout + result.stderr)
      }
      assert.equal(existsSync(join(dir, 'mutations')), false)
    })
  }

  for (const damaged of ['version', 'digest']) {
    test(`ordinary release replaces a stale enrolled process despite a damaged ${damaged} record (startup=${waitForStartup})`, t => {
      const { dir, current, binary, hash, running, run } = healthyRunner(t, 'release')
      const expected = readFileSync(binary)
      const digest = readFileSync(binary + '.oci-digest', 'utf8')
      const checksum = hash(expected).slice(7)
      if (damaged === 'digest') {
        writeFileSync(binary + '.installed-version', current.identity + ' ' + checksum + '\n')
        writeFileSync(binary + '.oci-digest', digest.replace(checksum, '0'.repeat(64)))
      }
      rmSync(running)
      writeFileSync(running, expected, { mode: 0o755 })
      const scripts = renderPolicyScripts({ ...current, waitForStartup })
      assert.equal(run(scripts.enforce).status, 101, 'record repair requires the installed inode')
      assert.equal(existsSync(join(dir, 'mutations')), false)
      rmSync(join(dir, 'downloads'))
      writeFileSync(running, 'previous build of 1.2.3')
      assert.equal(run(scripts.validate).status, 101)
      const repair = run(scripts.enforce)
      assert.equal(repair.status, 100, repair.stdout + repair.stderr)
      assert.deepEqual(readFileSync(running), expected)
      assert.equal(readFileSync(binary + '.oci-digest', 'utf8'), digest)
      assert.equal(readFileSync(binary + '.installed-version', 'utf8'), current.identity + ' ' + checksum + '\n')
      assert.equal(run(scripts.validate).status, 100)
      assert.equal(run(scripts.enforce).status, 100)
      assert.equal(readFileSync(join(dir, 'downloads'), 'utf8'), 'download\n')
      assert.deepEqual(readFileSync(join(dir, 'mutations'), 'utf8').trim().split('\n'),
        ['stop boxlite-runner', 'daemon-reload', 'start boxlite-runner'])
    })
  }
}

test('missing unit cannot certify a still-running mismatched executable', t => {
  const { dir, current, binary, hash, running, run } = healthyRunner(t, 'release')
  writeFileSync(binary + '.installed-version', current.identity + ' ' + hash(readFileSync(binary)).slice(7) + '\n')
  rmSync(running)
  writeFileSync(running, 'old build')
  const scripts = renderPolicyScripts({ ...current, allowDowngrade: true })
  assert.equal(run(scripts.validate).status, 101)
  rmSync(join(dir, 'unit'))
  for (const script of Object.values(scripts)) assert.notEqual(run(script).status, 100)
  assert.equal(existsSync(join(dir, 'mutations')), false)
})

for (const unbound of [true, false]) test('reject mixed release and executable records, unbound=' + unbound, t => {
  const { dir, binary, running, current, hash, run } = healthyRunner(t, 'release')
  const expected = readFileSync(binary)
  // Both paths point to the running build. Only the release digest is from the selected archive.
  if (unbound) {
    const pins = current.binary.release?.pins
    assert.ok(pins)
    writeFileSync(binary + '.oci-digest', pins.manifest + ' ' + pins.archive + '\n')
  }
  writeFileSync(binary, 'other build of 1.2.3')
  writeFileSync(binary + '.installed-version', current.identity + ' ' + hash(readFileSync(binary)).slice(7) + '\n')
  const scripts = renderPolicyScripts({ ...current, allowDowngrade: true })
  const validation = run(scripts.validate)
  const enforcement = run(scripts.enforce)
  assert.equal(validation.status, 101, validation.stdout)
  assert.equal(enforcement.status, 100, enforcement.stderr)
  assert.deepEqual(readFileSync(running), expected)
  assert.equal(readFileSync(join(dir, 'downloads'), 'utf8'), 'download\n')
  assert.equal(run(scripts.validate).status, 100)
})

for (const enrolled of [true, false]) {
  test('digest publication retries leave matching Runner bytes serving, enrolled=' + enrolled, t => {
    const { dir, current, binary, hash, run } = healthyRunner(t, 'release')
    const digest = binary + '.oci-digest'
    const expected = readFileSync(digest)
    writeFileSync(binary + '.installed-version', current.identity + ' ' + hash(readFileSync(binary)).slice(7) + '\n')
    rmSync(digest)
    mkdirSync(digest + '.new')
    const policy = renderPolicyScripts({ ...current, requireServingVersion: enrolled, allowDowngrade: true })
    for (let attempt = 0; attempt < 2; attempt++) {
      assert.equal(run(policy.enforce).status, 101)
      assert.equal(run(policy.validate).status, 101)
    }
    rmSync(digest + '.new', { recursive: true })
    const retry = run(policy.enforce)
    assert.equal(retry.status, 100, retry.stderr)
    assert.deepEqual(readFileSync(digest), expected)
    assert.equal(run(policy.validate).status, 100)
    assert.equal(existsSync(join(dir, 'mutations')), false)
  })
}

test('boot receipt failure stops bootstrap and rollback restores the selected same-version build', t => {
  const host = healthyRunner(t, 'release')
  const rebuilt = healthyRunner(t, 'release', 'second build of 1.2.3')
  rmSync(host.binary)
  assert.equal(host.bootOn(host.binary).status, 0)
  const digest = host.binary + '.oci-digest'
  const originalDigest = readFileSync(digest, 'utf8')
  const originalBytes = readFileSync(host.binary)
  rmSync(join(host.dir, 'downloads'))

  // A directory at the staging path makes the real receipt redirection fail, even when running as root.
  mkdirSync(digest + '.new')
  const interrupted = rebuilt.bootOn(host.binary)
  const digestAfterBoot = existsSync(digest) ? readFileSync(digest, 'utf8') : null
  assert.match(interrupted.stderr, /directory/i)
  assert.deepEqual(readFileSync(host.binary), readFileSync(rebuilt.binary))
  assert.equal(readFileSync(host.binary + '.installed-version', 'utf8').trim(),
    host.current.identity + ' ' + host.hash(readFileSync(rebuilt.binary)).slice(7))

  rmSync(digest + '.new', { recursive: true })
  rmSync(host.running)
  linkSync(host.binary, host.running)
  const rollback = renderPolicyScripts({ ...host.current, allowDowngrade: true })
  const validation = host.run(rollback.validate)
  const enforcement = host.run(rollback.enforce)
  assert.deepEqual({
    bootFailed: interrupted.status !== 0, bootContinued: interrupted.stdout.includes('CONTINUE_BOOT'),
    digestAfterBoot, validation: validation.status, enforcement: enforcement.status,
    downloaded: existsSync(join(host.dir, 'downloads')), restored: readFileSync(host.running).equals(originalBytes),
  }, {
    bootFailed: true, bootContinued: false, digestAfterBoot: null, validation: 101, enforcement: 100,
    downloaded: true, restored: true,
  }, enforcement.stderr)
  assert.equal(readFileSync(digest, 'utf8'), originalDigest)
  assert.deepEqual(readFileSync(host.binary), originalBytes)
  assert.equal(host.run(rollback.validate).status, 100)
})

test('boot receipt invalidation must succeed before extraction', t => {
  const host = healthyRunner(t, 'release')
  const rebuilt = healthyRunner(t, 'release', 'second build of 1.2.3')
  rmSync(host.binary)
  assert.equal(host.bootOn(host.binary).status, 0)
  const bytes = readFileSync(host.binary)
  const record = readFileSync(host.binary + '.installed-version')
  const digest = host.binary + '.oci-digest'
  rmSync(digest)
  mkdirSync(digest)
  const result = rebuilt.bootOn(host.binary)
  assert.deepEqual(readFileSync(host.binary), bytes, 'failed removal must leave the installed bytes in place')
  assert.deepEqual(readFileSync(host.binary + '.installed-version'), record)
  assert.notEqual(result.status, 0)
  assert.doesNotMatch(result.stdout, /CONTINUE_BOOT/)
})

test('boot receipt survives rejected staged bytes and is cleared when a staged build replaces a release', t => {
  const host = healthyRunner(t, 'release')
  const staged = healthyRunner(t, 'build', 'commit build')
  rmSync(host.binary)
  assert.equal(host.bootOn(host.binary).status, 0)
  const digest = host.binary + '.oci-digest'
  const originalDigest = readFileSync(digest)
  const originalBytes = readFileSync(host.binary)
  const archive = join(staged.dir, 'archive')
  const verified = readFileSync(archive)
  writeFileSync(archive, 'damaged download')
  assert.notEqual(staged.bootOn(host.binary).status, 0)
  assert.deepEqual(readFileSync(host.binary), originalBytes)
  assert.deepEqual(readFileSync(digest), originalDigest)

  writeFileSync(archive, verified)
  const replaced = staged.bootOn(host.binary)
  assert.equal(replaced.status, 0, replaced.stderr)
  assert.deepEqual(readFileSync(host.binary), readFileSync(staged.binary))
  assert.equal(existsSync(digest), false)
})

test('rollback receipt write failure withholds compliance until the digest can be published', t => {
  const host = healthyRunner(t, 'release')
  const digest = host.binary + '.oci-digest'
  const expected = readFileSync(digest)
  rmSync(digest)
  mkdirSync(digest + '.new')
  const policy = renderPolicyScripts({ ...host.current, allowDowngrade: true })
  const failed = host.run(policy.enforce)
  assert.notEqual(failed.status, 100, 'the verified archive was installed but its digest was not published')
  assert.equal(existsSync(digest), false)
  assert.equal(host.run(policy.validate).status, 101)

  rmSync(digest + '.new', { recursive: true })
  const retry = host.run(policy.enforce)
  assert.equal(retry.status, 100, retry.stderr)
  assert.deepEqual(readFileSync(digest), expected)
  assert.equal(host.run(policy.validate).status, 100)
})

for (const source of ['release', 'build'] as const) test(`a healthy legacy ${source} Runner verifies its artifact before an offline upgrade`, (t) => {
  const { dir, binary, running, current, next, hash, run } = healthyRunner(t, source)
  const policy = renderPolicyScripts(current)
  const upgrade = renderPolicyScripts(next)
  assert.equal(run(policy.validate).status, 101, 'missing installation record needs enforcement')
  const repaired = run(policy.enforce)
  assert.equal(repaired.status, 100, repaired.stderr)
  assert.equal(readFileSync(binary + '.installed-version', 'utf8').trim(),
    current.identity + ' ' + createHash('sha256').update('verified release').digest('hex'))
  assert.equal(run(policy.validate).status, 100)

  const currentChecksum = hash(readFileSync(binary)).slice(7)
  const staleChecksum = hash('different build').slice(7)
  const record = binary + '.installed-version'
  for (const [version, checksum] of [['1.2.5', currentChecksum], [current.identity, staleChecksum]]) {
    writeFileSync(record, `${version} ${checksum}\n`)
    assert.equal(run(upgrade.validate, false).status, 1, 'a newer or stale record cannot authorize an offline upgrade')

    assert.equal(run(policy.validate).status, 101, 'a different installation record needs enforcement')
    const refresh = run(policy.enforce)
    assert.equal(refresh.status, 100, refresh.stderr)
    if (source === 'release' && version === '1.2.5') {
      assert.match(refresh.stdout, /refusing to downgrade/)
      assert.equal(readFileSync(record, 'utf8'), `${version} ${checksum}\n`)
      continue
    }
    assert.equal(readFileSync(record, 'utf8'), `${current.identity} ${currentChecksum}\n`)
    assert.equal(run(policy.validate).status, 100)
  }
  assert.equal(existsSync(join(dir, 'mutations')), false)
  assert.equal(run(upgrade.validate, false).status, 101)
  rmSync(binary + '.installed-version')
  assert.equal(run(upgrade.validate, false).status, 1)
  rmSync(binary)
  writeFileSync(binary, 'manual replacement', { mode: 0o755 })
  assert.notEqual(run(policy.enforce).status, 100)
  assert.equal(existsSync(binary + '.installed-version'), false)
  rmSync(running)
  linkSync(binary, running)
  assert.notEqual(run(policy.enforce).status, 100, 'same-version replacement must differ from published bytes')
  assert.equal(existsSync(binary + '.installed-version'), false)
})

for (const enrolled of [true, false]) {
  test(`explicit rollback repairs a healthy Runner record without a service interruption (enrolled=${enrolled})`, t => {
    const { dir, binary, running, current, hash, run } = healthyRunner(t, 'release')
    const policy = renderPolicyScripts({ ...current, requireServingVersion: enrolled, allowDowngrade: true })
    const record = binary + '.installed-version'
    const expected = current.identity + ' ' + hash(readFileSync(binary)).slice(7)
    const mutations = join(dir, 'mutations')
    // Exercise missing evidence, stale evidence and a running inode with identical installed bytes.
    for (const scenario of ['missing', 'stale', 'detached']) {
      rmSync(record, { force: true })
      if (scenario === 'stale') writeFileSync(record, '1.2.2 ' + '1'.repeat(64) + '\n')
      if (scenario === 'detached') {
        rmSync(running)
        writeFileSync(running, readFileSync(binary), { mode: 0o755 })
      }
      assert.equal(run(policy.validate).status, 101)
      const result = run(policy.enforce)
      assert.equal(result.status, 100, result.stderr)
      assert.equal(existsSync(mutations), false, scenario + ' record must not interrupt the service')
      assert.equal(readFileSync(record, 'utf8').trim(), expected)
      assert.equal(run(policy.validate).status, 100)
    }

    for (const changed of [running, binary]) {
      rmSync(record)
      rmSync(changed)
      writeFileSync(changed, 'different executable', { mode: 0o755 })
      rmSync(join(dir, 'downloads'))
      const result = run(policy.enforce)
      assert.equal(result.status, 100, result.stderr)
      assert.equal(readFileSync(binary, 'utf8'), 'verified release')
      assert.equal(readFileSync(record, 'utf8').trim(), expected)
      assert.deepEqual(readFileSync(mutations, 'utf8').trim().split('\n'), ['stop boxlite-runner', 'daemon-reload', 'start boxlite-runner'])
      assert.equal(readFileSync(join(dir, 'downloads'), 'utf8'), 'download\n')
      rmSync(mutations)
    }
  })
}

for (const allowDowngrade of [true, false]) {
  const operation = allowDowngrade ? 'rollback' : 'release'
  for (const phase of ['validate', 'enforce'] as const) {
    for (const enrolled of [true, false]) {
      test(`same-version ${operation} ${phase} checks the running bytes with a valid record (enrolled=${enrolled})`, t => {
        const { dir, running, current, binary, hash, run } = healthyRunner(t, 'release')
        const policy = renderPolicyScripts({ ...current, requireServingVersion: enrolled, allowDowngrade })
        writeFileSync(binary + '.installed-version', current.identity + ' ' + hash(readFileSync(binary)).slice(7) + '\n')
        // The file on disk has been replaced since startup, but both artifacts report the same version.
        rmSync(running)
        writeFileSync(running, readFileSync(binary), { mode: 0o755 })
        assert.equal(run(policy[phase]).status, 100)
        assert.equal(existsSync(join(dir, 'downloads')), false)
        assert.equal(existsSync(join(dir, 'mutations')), false)

        writeFileSync(running, 'previous build of 1.2.3')
        const result = run(policy[phase])
        if (phase === 'validate') {
          assert.equal(result.status, 101, result.stdout + result.stderr)
          assert.equal(existsSync(join(dir, 'downloads')), false)
          assert.equal(existsSync(join(dir, 'mutations')), false)
        } else {
          assert.equal(result.status, 100, result.stdout + result.stderr)
          assert.deepEqual(readFileSync(running), readFileSync(binary))
          assert.deepEqual(readFileSync(join(dir, 'mutations'), 'utf8').trim().split('\n'),
            ['stop boxlite-runner', 'daemon-reload', 'start boxlite-runner'])
          assert.equal(run(policy.validate).status, 100)
        }
      })
    }

    test(`same-version ${operation} ${phase} withholds compliance when the recorded process cannot be verified`, t => {
      const { dir, running, binary, current, hash, run } = healthyRunner(t, 'release')
      const policy = renderPolicyScripts({ ...current, allowDowngrade })
      writeFileSync(binary + '.installed-version', current.identity + ' ' + hash(readFileSync(binary)).slice(7) + '\n')
      writeFileSync(join(dir, 'change-pid'), '')
      assert.notEqual(run(policy[phase]).status, 100, 'changing MainPID')
      rmSync(join(dir, 'change-pid'))
      rmSync(running)
      assert.notEqual(run(policy[phase]).status, 100, 'unreadable executable')
      assert.equal(existsSync(join(dir, 'mutations')), false)
      assert.equal(existsSync(join(dir, 'downloads')), false)
    })
  }

  test(`same-version ${operation} withholds success when the restarted unit still serves old bytes`, t => {
    const { dir, running, binary, current, hash, run } = healthyRunner(t, 'release')
    const policy = renderPolicyScripts({ ...current, allowDowngrade })
    writeFileSync(binary + '.installed-version', current.identity + ' ' + hash(readFileSync(binary)).slice(7) + '\n')
    rmSync(running)
    writeFileSync(running, 'previous build of 1.2.3')
    writeFileSync(join(dir, 'keep-running-bytes'), '')
    const result = run(policy.enforce)
    assert.notEqual(result.status, 100, result.stdout + result.stderr)
    assert.equal(readFileSync(running, 'utf8'), 'previous build of 1.2.3')
    assert.notEqual(run(policy.validate).status, 100)
  })
}

for (const receipt of ['unbound', 'missing']) {
  test(`SSM verifies and repairs the ${receipt} release digest without restarting the matching process`, t => {
    const { dir, binary, current, hash, run } = healthyRunner(t, 'release')
    const pins = current.binary.release?.pins
    assert.ok(pins)
    const checksum = hash(readFileSync(binary)).slice(7)
    writeFileSync(binary + '.installed-version', current.identity + ' ' + checksum + '\n')
    if (receipt === 'unbound') writeFileSync(binary + '.oci-digest', pins.manifest + ' ' + pins.archive + '\n')
    else rmSync(binary + '.oci-digest')

    const script = renderHostConvergence({ ...current, requireServingVersion: false })
    for (const attempt of ['repair', 'retry']) {
      const result = run(script)
      assert.equal(result.status, 0, result.stdout + result.stderr)
      assert.equal(existsSync(join(dir, 'mutations')), false, attempt)
      assert.equal(readFileSync(join(dir, 'downloads'), 'utf8'), 'download\n')
      assert.equal(readFileSync(binary + '.oci-digest', 'utf8'), [pins.manifest, pins.archive, checksum].join(' ') + '\n')
    }
  })
}

test('explicit rollback withholds receipt and service changes when MainPID changes during verification', t => {
  const { dir, binary, current, run } = healthyRunner(t, 'release')
  writeFileSync(join(dir, 'change-pid'), '')
  const policy = renderPolicyScripts({ ...current, allowDowngrade: true })
  const result = run(policy.enforce)
  assert.notEqual(result.status, 100)
  assert.equal(existsSync(binary + '.installed-version'), false)
  assert.equal(existsSync(join(dir, 'mutations')), false)
})

test('reboot keeps a newer or unverifiable Runner and permits first install and forward release updates', (t) => {
  const dir = mkdtempSync(join(tmpdir(), 'runner-reboot-'))
  t.after(() => rmSync(dir, { recursive: true, force: true }))
  const binary = join(dir, 'bin/boxlite-runner')
  mkdirSync(dirname(binary))
  const hash = (bytes: Buffer | string) => createHash('sha256').update(bytes).digest('hex')
  writeFileSync(join(dir, 'boxlite-runner'), 'candidate binary', { mode: 0o755 })
  execFileSync('tar', ['-czf', join(dir, 'archive'), '-C', dir, 'boxlite-runner'])
  const layer = 'sha256:' + hash(readFileSync(join(dir, 'archive')))
  const manifest = JSON.stringify({ artifactType: 'application/vnd.boxlite.runner.v1',
    annotations: { 'org.opencontainers.image.version': 'v1.2.3', 'org.opencontainers.image.revision': sha },
    layers: [{ digest: layer, mediaType: 'application/gzip' }] })
  writeFileSync(join(dir, 'manifest'), manifest)
  const rendered = Buffer.from(renderRunnerBoot({ ...target('sha256:' + hash(manifest), layer),
    apiUrl: 'https://api.example.com', otlpUrl: '', environment: {},
    platform: { hostAddress: '', installVolumeMount: '', prepareKvm: '', prepareHome: '', startWrapper: null, unitEnvironment: {} },
  }), 'base64').toString()
  const begin = rendered.indexOf('exec 8>')
  const end = rendered.indexOf(kernelDeployment().install, begin)
  assert.ok(begin > 0 && end > begin)
  const host = rendered.slice(begin, end).replaceAll('/usr/local/bin/', dirname(binary) + '/')
    .replaceAll('/run/lock/', dir + '/').replaceAll('/tmp/boxlite-runner.', dir + '/download.')
  const mock = `flock() { :; }
curl() { case "$*" in
  *ghcr.io/token*) echo '{"token":"fixture"}' ;;
  */manifests/*) cp "$DIR/manifest" "\${@: -1}" ;;
  */blobs/*) cp "$DIR/archive" "\${@: -1}" ;;
  *) return 22 ;; esac; }`
  for (const version of ['1.3.0', 'unknown', 'stale', '', '1.2.1']) {
    rmSync(binary, { force: true })
    rmSync(binary + '.installed-version', { force: true })
    if (version) {
      writeFileSync(binary, 'installed binary', { mode: 0o755 })
      if (version === 'stale') writeFileSync(binary + '.installed-version', '1.2.1 ' + hash('old binary') + '\n')
      else if (version !== 'unknown') writeFileSync(binary + '.installed-version', version + ' ' + hash('installed binary') + '\n')
    }
    const result = spawnSync('bash', ['-c', 'set -eu\n' + mock + '\n' + host + '\necho CONTINUE_BOOT'], {
      encoding: 'utf8', env: { ...process.env, DIR: dir, ALLOW_DOWNGRADE: '1' },
    })
    assert.equal(result.status, 0, result.stderr)
    assert.match(result.stdout, /CONTINUE_BOOT/)
    const preserve = ['1.3.0', 'unknown', 'stale'].includes(version)
    assert.equal(readFileSync(binary, 'utf8'), preserve ? 'installed binary' : 'candidate binary', version || 'first install')
  }
})
