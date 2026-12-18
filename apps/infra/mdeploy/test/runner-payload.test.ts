/*
 * The host-side integrity gate, executed rather than read.
 *
 * These checks used to live in deployer-side TypeScript, where
 * `artifacts/runner.test.ts` proved them behaviourally against fake CLIs. They
 * now live in bash that a host runs as root, and a test that only matched the
 * rendered text would prove nothing about what that bash does — asserting the
 * escaped awk pattern is the test writing the pattern and then finding it.
 *
 * So the fragments are run. Both are self-contained by construction: the
 * verification needs two files, and the downgrade guard needs two variables.
 * What is deliberately not run here is the whole payload — it stops units and
 * talks to systemd — and the ordering claims about it stay in
 * `runner-upgrade.test.ts`, where ordering is all they are.
 */

import assert from 'node:assert/strict'
import { execFileSync, spawnSync } from 'node:child_process'
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, renameSync, rmSync, statSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join } from 'node:path'
import test from 'node:test'
import {
  renderHostConvergence,
  renderPolicyScripts,
  renderUnitEnvironmentPolicyScripts,
  renderUpgradePayload,
  type UpgradeTarget,
} from '../stack/runner-upgrade.ts'
import { diskBootPrefix, renderRunnerBoot } from '../stack/runner-boot.ts'
import { runnerInstallLock } from '../stack/runner-registry.ts'
import { kernelDeployment } from '../stack/runner-kernel.ts'
import { createHash } from 'node:crypto'
import { PREPARE_HOME, renderDataDiskMount } from '../stack/providers/gcp/runners.ts'
import { fetchVerifiedRunner, pinRunnerArchive, resolveRunnerBinary, verifyAgainstManifest } from '../stack/runner-binary.ts'

const TARBALL = 'boxlite-runner-v0.10.0-linux-amd64.tar.gz'

/** One bash fragment, run with `set -euo pipefail` as the payload runs it. */
const bash = (script: string): { code: number; out: string } => {
  try {
    const out = execFileSync('bash', ['-c', `set -euo pipefail\n${script}`], {
      encoding: 'utf8',
      stdio: ['ignore', 'pipe', 'pipe'],
    })
    return { code: 0, out }
  } catch (error: any) {
    return { code: error.status ?? 1, out: `${error.stdout ?? ''}${error.stderr ?? ''}` }
  }
}

/** A tarball of known bytes and a manifest a caller writes however it likes. */
const fixture = (manifest: (digest: string) => string) => {
  const work = mkdtempSync(join(tmpdir(), 'runner-payload-'))
  const tarball = join(work, 'runner.tar.gz')
  writeFileSync(tarball, 'not really a tarball, but it hashes\n')
  const digest = execFileSync('shasum', ['-a', '256', tarball], { encoding: 'utf8' }).split(/\s+/)[0] as string
  const path = join(work, 'runner.sha256')
  writeFileSync(path, manifest(digest))
  return { tarball, manifest: path, digest }
}

/*
 * `sha256sum` is the name the host script calls, so running that script here
 * needs it here. Ubuntu ships it and every runner is Ubuntu; macOS does not.
 *
 * Skipped rather than adapted. The fixture above already uses the portable
 * `shasum` for its own digest, so only the code under test depends on the
 * name — and rewriting that to `shasum` would be testing a script no host
 * runs. A skip with a reason is what a developer can act on; the alternative
 * is `bash: sha256sum: command not found` inside a refusal message.
 */
const digestsLocally = (() => {
  try {
    execFileSync('sha256sum', ['--version'], { stdio: 'ignore' })
    return {}
  } catch {
    return { skip: 'sha256sum is absent here, and the host script calls it by name' }
  }
})()

const verify = (manifest: (digest: string) => string, tarballName = TARBALL) => {
  const files = fixture(manifest)
  return bash(verifyAgainstManifest({ tarballName, tarball: files.tarball, manifest: files.manifest }))
}

test('bytes that match the manifest are accepted', digestsLocally, () => {
  const result = verify((digest) => `${digest}  ${TARBALL}\n`)
  assert.equal(result.code, 0, result.out)
  assert.match(result.out, /checksum verified/)
})

test('the checksum verifier treats the archive name and both local paths literally', digestsLocally, (t) => {
  const tarballName = "Runner's release candidate.tar.gz"
  const files = fixture((digest) => `${digest}  ${tarballName}\n`)
  const directory = dirname(files.tarball)
  t.after(() => rmSync(directory, { recursive: true, force: true }))
  const tarball = join(directory, 'download "A".tar.gz')
  const manifest = join(directory, 'checksums "A".txt')
  renameSync(files.tarball, tarball)
  renameSync(files.manifest, manifest)
  const result = bash(verifyAgainstManifest({ tarballName, tarball, manifest }))
  assert.equal(result.code, 0, result.out)
  assert.match(result.out, /checksum verified/)
})

test('the binary-mode asterisk sha256sum writes is part of the format', digestsLocally, () => {
  assert.equal(verify((digest) => `${digest} *${TARBALL}\n`).code, 0)
})

test('a manifest naming another file is refused, however valid its digest', digestsLocally, () => {
  // The case a digest comparison alone cannot catch, and the reason the awk
  // pattern is anchored on the filename at all.
  const result = verify((digest) => `${digest}  some-other-runner.tar.gz\n`)
  assert.equal(result.code, 1)
  assert.match(result.out, new RegExp(`does not name ${TARBALL.replace(/\./g, '\\.')}`))
})

test('the dots in the name are anchors, not wildcards', digestsLocally, () => {
  // Unescaped they match any character, so a differently-named asset would
  // satisfy the check. `boxlite-runner-v0X10X0-…` differs from the wanted name
  // only where a dot stands.
  const result = verify((digest) => `${digest}  boxlite-runner-v0X10X0-linux-amd64XtarXgz\n`)
  assert.equal(result.code, 1, 'a name that only matches with dots as wildcards was accepted')
})

test('an uppercase digest is refused rather than compared', digestsLocally, () => {
  // sha256sum emits lowercase, so an uppercase manifest would never match — and
  // failing on the shape says why, where a mismatch would blame the bytes.
  const result = verify((digest) => `${digest.toUpperCase()}  ${TARBALL}\n`)
  assert.equal(result.code, 1)
  assert.match(result.out, /no lowercase sha256/)
})

test('a digest of the wrong length is refused before the comparison', digestsLocally, () => {
  const result = verify(() => `${'a'.repeat(63)}  ${TARBALL}\n`)
  assert.equal(result.code, 1)
  assert.match(result.out, /not 64 hex characters/)
})

test('bytes that do not match the manifest are fatal', digestsLocally, () => {
  const result = verify(() => `${'b'.repeat(64)}  ${TARBALL}\n`)
  assert.equal(result.code, 1)
  assert.match(result.out, /runner checksum mismatch/)
})

test('an empty manifest is refused rather than read as "no digest wanted"', digestsLocally, () => {
  const result = verify(() => '')
  assert.equal(result.code, 1)
  assert.match(result.out, /does not name/)
})

// ── the downgrade guard ─────────────────────────────────────────────────────

const target = (overrides: Partial<UpgradeTarget> = {}): UpgradeTarget => ({
  identity: '0.10.0',
  binary: {
    tarballUrl: `https://example.invalid/${TARBALL}`,
    checksumUrl: `https://example.invalid/${TARBALL}.sha256`,
    tarballName: TARBALL,
    transport: 'https',
    source: 'release',
    identity: '0.10.0',
  },
  port: 3003,
  ...overrides,
})

test('a healthy fallback cannot mask a failed or interrupted proxy rollout', digestsLocally, t => {
  const root = mkdtempSync(join(tmpdir(), 'runner-swap-'))
  t.after(() => rmSync(root, { recursive: true, force: true }))
  mkdirSync(join(root, 'source'))
  writeFileSync(join(root, 'source/boxlite-runner'), '0.10.0', { mode: 0o755 })
  execFileSync('tar', ['-czf', 'runner.tar.gz', '-C', 'source', 'boxlite-runner'], { cwd: root })
  const [archiveSha] = execFileSync('sha256sum', ['runner.tar.gz'], { encoding: 'utf8', cwd: root }).split(' ')
  assert.ok(archiveSha)
  writeFileSync(join(root, 'runner.sha256'), archiveSha + '  ' + TARBALL + '\n')
  const live = join(root, 'boxlite-runner')
  writeFileSync(live, '0.9.0', { mode: 0o755 })
  writeFileSync(join(root, 'unit'), '')
  const check = (proxyApplyRun: string, phase: 'validate' | 'enforce', fault = '') => {
    const binary = { ...target().binary, archiveSha }
    writeFileSync(join(root, 'env'), 'BOXLITE_API_URL=https://api.example.test/api\n')
    const script = renderPolicyScripts(target({ binary, proxyApplyRun, apiUrl: 'https://api.example.test' }))[phase]
      .replaceAll('/etc/boxlite/runner.env', './env')
      .replace(kernelDeployment().enforce, 'if [[ "$fault" == kernel ]]; then echo broken > boxlite-runner; fi\n')
      .replace(kernelDeployment().setup, 'runner_kernel_matches() { return 0; }\n')
      .replaceAll('/usr/local/bin/boxlite-runner', './boxlite-runner')
      .replaceAll('/etc/systemd/system/boxlite-runner.service', './unit')
      .replaceAll('/run/lock/boxlite-runner-upgrade.lock', './lock')
      .replaceAll('/proc/$pid/exe', './boxlite-runner')
    assert.doesNotMatch(script, /\/etc\/|\/run\/lock|\/usr\/local|\/opt\/boxlite/)
    const mocks = `
      systemctl() {
        if [[ "$1" == show ]]; then echo 123; fi
        if [[ "$1" == start && "$fault" == start ]]; then return 1; fi
        return 0
      }
      curl() {
        if [[ "$*" == *metadata.google.internal* ]]; then
          if [[ "$fault" == stale && -e downloaded ]]; then echo 'other'; else echo "${proxyApplyRun}"; fi
        elif [[ "$*" == *api.example.test/api/v1/config* ]]; then
          if [[ "$fault" == unknown && -e downloaded ]]; then echo '{}'; else echo '{"capabilities":{"outbound_proxy_registry_enabled":true}}'; fi
        elif [[ "$*" == *127.0.0.1* ]]; then
          printf '{"version":"%s"}' "$(cat boxlite-runner)"
        else
          local dst="\${!#}"
          cp "$(basename "$dst")" "$dst"
          touch downloaded
        fi
      }
      journalctl() { :; }
      flock() { :; }
      sync() { [[ "$fault" != sync ]]; }
      sleep() { :; }
    `
    const result = spawnSync('bash', ['-c', mocks + script.replace("bash <<'BOXLITE_RUNNER_UPGRADE'", "bash <<'BOXLITE_RUNNER_UPGRADE'\n" + mocks)], {
      cwd: root, env: { ...process.env, fault, TMPDIR: root }, encoding: 'utf8', timeout: 5000,
    })
    assert.ifError(result.error)
    return result
  }
  const failures = []
  for (const fault of ['stale', 'unknown']) {
    const failed = check('9', 'enforce', fault)
    if (failed.status === 100 || readFileSync(live, 'utf8') !== '0.9.0') failures.push(fault)
    writeFileSync(live, '0.9.0')
    rmSync(join(root, 'downloaded'))
  }
  assert.deepEqual(failures, [])
  assert.equal(check('10', 'validate').status, 101)
  assert.match(check('10', 'enforce', 'start').stderr, /rolling back/)
  assert.equal(readFileSync(live, 'utf8'), '0.9.0')
  for (const phase of ['validate', 'enforce'] as const)
    assert.match(check('10', phase).stderr, /Earlier swap failed/)
  assert.notEqual(check('11', 'enforce', 'sync').status, 100)
  assert.match(check('11', 'enforce').stderr, /Earlier swap failed/)
  const recovered = check('12', 'enforce')
  assert.equal(recovered.status, 100, recovered.stderr)
  assert.equal(check('12', 'validate').status, 100)
  writeFileSync(live, '0.10.0\n')
  assert.equal(check('12', 'validate').status, 101)
  assert.notEqual(check('12', 'enforce').status, 100)
  writeFileSync(live, '0.11.0')
  assert.notEqual(check('13', 'enforce').status, 100)
  assert.equal(readFileSync(live, 'utf8'), '0.11.0')
  writeFileSync(live, '0.9.0')
  assert.notEqual(check('14', 'enforce', 'kernel').status, 100)
})

/**
 * The guard alone, asked whether it would refuse.
 *
 * Lifted out of the payload by taking everything from `live_is_newer` up to the
 * refusal, because the rest of the payload probes a health route and talks to
 * systemd. `TARGET` and `CURRENT` are what it reads, and `echo ok` is what
 * running past it looks like.
 */
const guard = (current: string, wanted: string, { allowDowngrade = false } = {}) => {
  const payload = renderUpgradePayload(target({ identity: wanted, allowDowngrade }))
  const fragment = payload.slice(payload.indexOf('live_is_newer() {'), payload.indexOf('WORK=$(mktemp -d)', payload.indexOf('live_is_newer() {')))
  return bash(`TARGET="${wanted}"\nCURRENT="${current}"\nALLOW_DOWNGRADE="${allowDowngrade ? '1' : ''}"\n${fragment}\necho ok`)
}

test('a host behind the target is upgraded', () => {
  for (const current of ['0.9.9', '0.9.10', '0.10.0-rc.1', '0.10.0+' + 'a'.repeat(40)]) {
    assert.match(guard(current, '0.10.0').out, /ok/, `${current} was refused as newer than 0.10.0`)
  }
})

test('a host ahead of the target is refused, and sort -V orders the cores correctly', () => {
  // `0.9.10` above `0.9.9` is the comparison a string sort gets backwards, and
  // the one a fleet numbered past nine actually hits.
  for (const [current, wanted] of [
    ['0.10.0', '0.9.9'],
    ['0.9.10', '0.9.9'],
    ['1.0.0', '0.99.99'],
  ]) {
    const result = guard(current as string, wanted as string)
    assert.match(result.out, /refusing to downgrade/, `${current} was allowed to be replaced by ${wanted}`)
    assert.doesNotMatch(result.out, /ok/, 'the refusal has to stop the payload, not warn and continue')
  }
})

test('a prerelease of the target is behind it, which semver requires and sort -V gets wrong', () => {
  // `sort -V` calls 0.9.8-alpha newer than 0.9.8; the guard applies "a
  // prerelease precedes its release" by hand, and this is that.
  assert.match(guard('0.10.0-alpha', '0.10.0').out, /ok/)
})

test('build metadata is ignored for precedence, so a dev build is replaceable', () => {
  // Semver ignores it. Without stripping, a release deploy would read
  // `0.10.0+abc` as newer than `0.10.0` and refuse to replace a dev build.
  assert.match(guard(`0.10.0+${'f'.repeat(40)}`, '0.10.0').out, /ok/)
})

test('a host that is not serving is never newer, so an unhealthy one is repaired', () => {
  assert.match(guard('', '0.10.0').out, /ok/)
})

test('an enrolled release waits for the running version before deciding to downgrade', () => {
  const payload = renderUpgradePayload(target({ requireServingVersion: true }))
  const checks = payload.slice(payload.indexOf('CURRENT=$(probe_identity'), payload.indexOf('WORK=$(mktemp -d)', payload.indexOf('live_is_newer() {')))
  for (const ready of [true, false]) {
    const result = bash(`TARGET=0.10.0; ALLOW_DOWNGRADE=0; CURRENT=''; tries=0
sleep() { tries=$((tries+1)); }
probe_identity() { [[ ${ready} == true && $tries -gt 0 ]] && echo 0.11.0; }
${checks}
echo SWAPPING`)
    assert.doesNotMatch(result.out, /SWAPPING/, 'missing identity permitted a release swap')
    if (ready) assert.match(result.out, /refusing to downgrade/)
    else assert.notEqual(result.code, 0)
  }
})

test('the refusal is what --allow-downgrade lifts', () => {
  const forced = guard('0.10.0', '0.9.5', { allowDowngrade: true })
  assert.match(forced.out, /ok/)
  assert.doesNotMatch(forced.out, /refusing to downgrade/)
})

test('the same guard is absent in build mode, where there is no ordering', () => {
  const build = renderUpgradePayload(
    target({
      identity: `0.10.0+${'c'.repeat(40)}`,
      binary: { ...target().binary, source: 'build', identity: `0.10.0+${'c'.repeat(40)}` },
    }),
  )
  assert.doesNotMatch(build, /live_is_newer/)
})

test('the same rendered lines guard both install paths', () => {
  /*
   * One rendering, so first boot and every later upgrade cannot disagree about
   * what counts as the right bytes — which is the whole reason the fragment is
   * a function rather than two copies of the same bash.
   *
   * Asserted by finding the identical text in both renderings, because that is
   * the property: not that two functions agree, but that there is one.
   */
  const shared = verifyAgainstManifest({
    tarballName: TARBALL,
    tarball: '/tmp/boxlite-runner.tar.gz',
    manifest: '/tmp/boxlite-runner.sha256',
  })
  const boot = Buffer.from(
    renderRunnerBoot({
      apiUrl: 'https://api.invalid/',
      otlpUrl: 'http://collector:4318',
      binary: { identity: '0.10.0', tarballUrl: 'https://x/t.tar.gz', checksumUrl: 'https://x/t.tar.gz.sha256', tarballName: TARBALL, transport: 'https' },
      port: 3003,
      environment: {},
      platform: {
        hostAddress: 'HOST_IP=1',
        installVolumeMount: '',
        prepareKvm: '',
        prepareHome: '',
        startWrapper: null,
        unitEnvironment: {},
      },
    }),
    'base64',
  ).toString('utf8')
  assert.ok(boot.includes(shared), 'the boot script renders its own verification')

  const upgrade = renderUpgradePayload(target())
  const inUpgrade = verifyAgainstManifest({
    tarballName: TARBALL,
    tarball: '$WORK/runner.tar.gz',
    manifest: '$WORK/runner.sha256',
  })
  assert.ok(upgrade.includes(inUpgrade), 'the upgrade payload renders its own verification')
})

/*
 * The unit-environment scripts, run rather than read.
 *
 * Every one of them opens with `set -euo pipefail`, so a name that does not
 * exist is not a typo the reader spots — it is exit 1 from a branch whose whole
 * job is to answer "nothing to do". A rendered script that is only matched
 * against a pattern proves nothing about that, which is how a bare `$ENV_FILE`
 * survived a green suite: the text read correctly and the shell refused it.
 *
 * The bootstrapping branch is the one a workstation can reach — no runner host
 * here has `/etc/boxlite/runner.env` — and it is also the branch that must be
 * cheapest to be right, because every fresh instance passes through it.
 */
const ENVIRONMENT = { apiUrl: 'https://api.dev.boxlite.ai', volumeBackend: 'gcs' }

test('an OS policy answers "satisfied" on a host that has not written the file yet', () => {
  const { validate, enforce } = renderUnitEnvironmentPolicyScripts(ENVIRONMENT)
  for (const [name, script] of [
    ['validate', validate],
    ['enforce', enforce],
  ] as const) {
    const { code, out } = bash(script)
    assert.equal(code, 100, `${name} answered ${code} instead of satisfied: ${out}`)
    assert.match(out, /still bootstrapping/)
  }
})

test('a payload leaves a bootstrapping host alone rather than failing on it', () => {
  // The SSM half of the same claim. The binary part is not runnable here — it
  // talks to systemd — so what is run is the block that follows it, which is
  // where every name this module introduced lives.
  const payload = renderHostConvergence({
    identity: '0.10.0',
    binary: {
      tarballUrl: `https://example.invalid/${TARBALL}`,
      checksumUrl: `https://example.invalid/${TARBALL}.sha256`,
      tarballName: TARBALL,
      transport: 'https',
      source: 'release',
      identity: '0.10.0',
    },
    port: 3003,
    ...ENVIRONMENT,
  })
  assert.equal(bash(`bash -n <<'PAYLOAD'\n${payload}\nPAYLOAD`).code, 0, 'the whole payload must at least parse')

  const block = payload.slice(payload.indexOf('UNIT_ENV_FILE='))
  const { code, out } = bash(block)
  assert.equal(code, 0, `the unit-environment half exited ${code}: ${out}`)
  assert.match(out, /still bootstrapping/)
})

/*
 * The rewrite itself, on a file, with a systemd this test supplies.
 *
 * Everything above proves the branch that answers "nothing to do". This is the
 * other one: a host whose environment names a control plane the stage no longer
 * serves. What has to be true afterwards is not only that the line changed —
 * the file carries BOXLITE_RUNNER_TOKEN, so a converged host must be left
 * holding no second copy of it, and a fleet already converged must not restart
 * on the next cycle.
 */
const converge = ({
  contents,
  work,
  registryProxyHost = null,
  runnerEnv,
}: {
  contents: string
  work: string
  registryProxyHost?: string | null
  runnerEnv?: string
}) => {
  const envFile = join(work, 'runner.env')
  writeFileSync(envFile, contents)
  // What `renderRunnerBoot` leaves behind: the file carries
  // BOXLITE_RUNNER_TOKEN, so it is not readable by anything else on the host.
  chmodSync(envFile, 0o640)
  const binDir = join(work, 'bin')
  if (!existsSync(binDir)) {
    mkdirSync(binDir)
    const systemctl = join(binDir, 'systemctl')
    // `is-enabled` answers yes; `restart` records that it was asked.
    writeFileSync(
      systemctl,
      ['#!/bin/sh', 'if [ "$1" = restart ]; then echo restart >> "$RESTARTS"; fi', 'exit 0', ''].join('\n'),
    )
    chmodSync(systemctl, 0o755)
  }
  const restarts = join(work, 'restarts')
  const { enforce } = renderUnitEnvironmentPolicyScripts({
    apiUrl: 'https://api.dev.boxlite.ai',
    otlpUrl: 'http://collector:4318',
    volumeBackend: 'gcs',
    registryProxyHost,
    ...{ runnerEnv },
  })
  const result = spawnSync('bash', ['-c', enforce], {
    encoding: 'utf8',
    env: {
      PATH: `${binDir}:/usr/bin:/bin`,
      BOXLITE_RUNNER_ENV_FILE: envFile,
      RESTARTS: restarts,
    },
  })
  return {
    code: result.status,
    out: `${result.stdout}${result.stderr}`,
    file: readFileSync(envFile, 'utf8'),
    mode: statSync(envFile).mode & 0o777,
    leftovers: readdirSync(work).filter((name) => name.startsWith('runner.env.')),
    restarts: existsSync(restarts) ? readFileSync(restarts, 'utf8').trim().split('\n').length : 0,
    enforce,
  }
}

test('a host pointed at a name this stage no longer serves is rewritten once', () => {
  const work = mkdtempSync(join(tmpdir(), 'runner-unit-env-'))
  // What the prod hosts actually hold: an address from before the domain moved,
  // and the collector endpoint frozen empty by a first boot that had no collector.
  const stale =
    'BOXLITE_API_URL=https://dev.boxlite.ai/api\nOTEL_EXPORTER_OTLP_ENDPOINT=\nBOXLITE_RUNNER_TOKEN=secret-token\n'

  const first = converge({ contents: stale, work })
  assert.equal(first.code, 100, `enforce did not converge: ${first.out}`)
  assert.match(first.file, /^BOXLITE_API_URL=https:\/\/api\.dev\.boxlite\.ai\/api$/m, 'the address was not rewritten')
  assert.match(first.file, /^VOLUME_STORAGE_BACKEND=gcs$/m, 'the key the file lacked was not appended')
  // The key that was present but empty: `^key=` has to match it too, or the
  // host keeps the value that silences its exporter.
  assert.match(
    first.file,
    /^OTEL_EXPORTER_OTLP_ENDPOINT=http:\/\/collector:4318$/m,
    'the endpoint that froze empty was not filled in',
  )
  assert.match(first.file, /^BOXLITE_RUNNER_TOKEN=secret-token$/m, 'the rewrite dropped the host’s own token')
  /*
   * Nothing beside it, and nothing loosened.
   *
   * Both halves are about the same secret. A copy left behind — the backup, or
   * the temporary the rewrite writes through — is a second readable copy of
   * BOXLITE_RUNNER_TOKEN; and a rewrite that renamed a new file over this one
   * would carry the umask's mode onto it, which is 644 by default and the token
   * readable by every account on the host.
   */
  assert.deepEqual(first.leftovers, [], 'a file carrying the token was left beside it')
  assert.equal(first.mode, 0o640, 'the rewrite widened the mode the boot script set')
  // The temporary it writes through carries the same secret, so it is created
  // unreadable rather than at the umask's default — asserted through the shell
  // that makes it, because a `umask` in the wrong subshell reads as correct.
  assert.match(first.enforce, /\(umask 077; awk/, 'the temporary is written at the default umask')
  assert.equal(first.restarts, 1, 'the unit must be restarted exactly once')

  // And again, against what the first run produced: a converged fleet enforces
  // nothing, which is what keeps this off every deploy.
  const second = converge({ contents: first.file, work })
  assert.equal(second.code, 100)
  assert.equal(second.restarts, 1, 'a converged host was restarted a second time')
  assert.match(second.out, /already pointed at the current control plane/)
})

/**
 * The GCP data-disk mount, run as the boot script runs it, against files and
 * stub commands: `blkid` answers `probe`, and `mkfs.ext4` and `mount` only
 * record that they were called. `cmp`, `awk` and `ls` are the real ones.
 */
const mountDataDisk = ({ work, probe, device = join(work, 'disk') }: { work: string; probe: number; device?: string }) => {
  const bin = join(work, 'bin')
  mkdirSync(bin, { recursive: true })
  const stub = (name: string, body: string) => {
    writeFileSync(join(bin, name), `#!/bin/sh\n${body}\n`)
    chmodSync(join(bin, name), 0o755)
  }
  stub('blkid', 'exit "$PROBE"')
  stub('mkfs.ext4', 'echo "mkfs.ext4 $*" >> "$CALLS"')
  stub('mount', 'echo "mount $*" >> "$CALLS"; touch "$MOUNTED"')
  stub('mountpoint', 'test -e "$MOUNTED"')
  stub('systemctl', 'exit 0')
  stub('udevadm', 'exit 0')
  const fstab = join(work, 'fstab')
  const home = join(work, 'home')
  const calls = join(work, 'calls')
  const result = spawnSync('bash', ['-c', `set -euo pipefail\n${renderDataDiskMount({ device, mountPoint: home, fstab })}`], {
    encoding: 'utf8',
    env: { PATH: `${bin}:/usr/bin:/bin`, PROBE: String(probe), CALLS: calls, MOUNTED: join(work, 'mounted') },
  })
  return {
    code: result.status,
    out: `${result.stdout}${result.stderr}`,
    calls: existsSync(calls) ? readFileSync(calls, 'utf8').trim().split('\n') : [],
    fstab: readFileSync(fstab, 'utf8'),
    device,
    home,
    fstabPath: fstab,
  }
}

/** A fresh host: a blank 1 MiB disk and an fstab that names only the root. */
const freshHost = (): string => {
  const work = mkdtempSync(join(tmpdir(), 'runner-data-disk-'))
  writeFileSync(join(work, 'disk'), Buffer.alloc(1 << 20))
  writeFileSync(join(work, 'fstab'), 'LABEL=cloudimg-rootfs / ext4 discard,errors=remount-ro 0 1\n')
  return work
}

test('a blank data disk is formatted once and mounted, and a later boot changes nothing', () => {
  const work = freshHost()
  const first = mountDataDisk({ work, probe: 2 })
  assert.equal(first.code, 0, first.out)
  assert.deepEqual(first.calls, [
    `mkfs.ext4 -m 0 -E lazy_itable_init=0,lazy_journal_init=0,discard ${first.device}`,
    `mount --fstab ${first.fstabPath} ${first.home}`,
  ])
  const entries = first.fstab.split('\n').filter((line) => line.split(/\s+/)[1] === first.home)
  assert.deepEqual(entries, [`${first.device} ${first.home} ext4 discard,defaults,nofail 0 2`])
  // GCE reruns the boot script at every boot, by which time the disk is
  // mounted and has a filesystem.
  const second = mountDataDisk({ work, probe: 0 })
  assert.equal(second.code, 0, second.out)
  assert.deepEqual(second.calls, first.calls, 'a later boot formatted or mounted again')
  assert.equal(second.fstab, first.fstab, 'a later boot touched fstab')
})

test('a data disk that already holds a filesystem is mounted, never formatted', () => {
  const run = mountDataDisk({ work: freshHost(), probe: 0 })
  assert.equal(run.code, 0, run.out)
  assert.deepEqual(run.calls, [`mount --fstab ${run.fstabPath} ${run.home}`])
})

test('a disk not provably blank, a missing disk and a populated home are refused untouched', () => {
  const cases: { name: string; probe: number; reason: RegExp; setup?: (work: string) => void; device?: string }[] = [
    { name: 'blkid could not probe', probe: 4, reason: /refusing to format/ },
    { name: 'blkid found two signatures', probe: 8, reason: /refusing to format/ },
    {
      name: 'blkid found nothing but the disk is not zeroed',
      probe: 2,
      reason: /refusing to format/,
      setup: (work) => {
        const disk = Buffer.alloc(1 << 20)
        disk[1080] = 0x53
        writeFileSync(join(work, 'disk'), disk)
      },
    },
    { name: 'the disk is not attached', probe: 2, reason: /is not attached/, device: '/nonexistent/boxlite-data' },
    {
      name: 'the home already holds state',
      probe: 2,
      reason: /refusing to hide/,
      setup: (work) => {
        mkdirSync(join(work, 'home'))
        writeFileSync(join(work, 'home', 'boxlite.db'), '')
      },
    },
  ]
  for (const each of cases) {
    const work = freshHost()
    each.setup?.(work)
    const before = readFileSync(join(work, 'fstab'), 'utf8')
    const run = mountDataDisk({ work, probe: each.probe, device: each.device })
    assert.notEqual(run.code, 0, `${each.name}: the mount went ahead`)
    assert.match(run.out, each.reason, each.name)
    assert.deepEqual(run.calls, [], `${each.name}: formatted or mounted anyway`)
    assert.equal(run.fstab, before, `${each.name}: fstab changed`)
  }
})

test('a host booted before the stage ran a registry proxy is given its host once', () => {
  /*
   * Its boot script is never run again, so without this the host holds no key
   * for the proxy and every private image it is handed is refused. Everything
   * else in its file is already current, which is the case this converges.
   */
  const work = mkdtempSync(join(tmpdir(), 'runner-unit-env-proxy-'))
  const current =
    'BOXLITE_API_URL=https://api.dev.boxlite.ai/api\nOTEL_EXPORTER_OTLP_ENDPOINT=http://collector:4318\n' +
    'VOLUME_STORAGE_BACKEND=gcs\nBOXLITE_RUNNER_TOKEN=secret-token\n'
  const proxy = 'registry-proxy-abc-uc.a.run.app'

  const first = converge({ contents: current, work, registryProxyHost: proxy })
  assert.equal(first.code, 100, `enforce did not converge: ${first.out}`)
  assert.match(first.file, new RegExp(`^REGISTRY_PROXY_HOST=${proxy.replaceAll('.', '\\.')}$`, 'm'))
  assert.match(first.file, /^BOXLITE_RUNNER_TOKEN=secret-token$/m, 'the rewrite dropped the host’s own token')
  assert.equal(first.restarts, 1, 'the unit must be restarted exactly once')

  const second = converge({ contents: first.file, work, registryProxyHost: proxy })
  assert.equal(second.code, 100)
  assert.equal(second.restarts, 1, 'a converged host must not restart again')
})

test('runner environment changes converge once and removal agrees with fresh boot', () => {
  const work = mkdtempSync(join(tmpdir(), 'runner-custom-env-'))
  const boot = (runnerEnv: string) => {
    const script = Buffer.from(
      renderRunnerBoot({
        apiUrl: 'https://api.dev.boxlite.ai',
        otlpUrl: 'http://collector:4318',
        port: 3003,
        binary: {
          identity: '0.10.0',
          tarballUrl: 'https://example.invalid/runner.tar.gz',
          checksumUrl: 'https://example.invalid/runner.tar.gz.sha256',
          tarballName: 'runner.tar.gz',
          transport: 'https',
        },
        environment: {
          BOXLITE_RUNNER_TOKEN: 'host-token',
          OTEL_LOGGING_ENABLED: 'false',
          BOXLITE_RUNNER_ENV: runnerEnv,
        },
        platform: {
          hostAddress: '',
          installVolumeMount: '',
          prepareKvm: '',
          prepareHome: '',
          startWrapper: null,
          unitEnvironment: { VOLUME_STORAGE_BACKEND: 'gcs' },
        },
      }),
      'base64',
    ).toString()
    assert.equal(bash(`bash -n <<'PAYLOAD'\n${script}\nPAYLOAD`).code, 0)
    return script.split("<< 'RUNNERENV'\n")[1]!.split('\nRUNNERENV')[0]! + '\n'
  }
  const raw = JSON.stringify({
    Z_LITERAL: `quotes" \\ $HOME $(touch ${work}/executed) \`touch ${work}/executed\``,
    BOXLITE_EXPERIMENTAL: 'nested-virtualization',
  })
  const baseline = boot('{}')
  // Migrate an old manually injected value without resurrecting it on removal.
  const first = converge({ contents: baseline + 'BOXLITE_EXPERIMENTAL=old\n', work, runnerEnv: raw })
  assert.equal(first.code, 100, first.out)
  assert.match(first.file, /^BOXLITE_EXPERIMENTAL="nested-virtualization"$/m)
  assert.equal(first.file, boot(raw))
  assert.equal(first.restarts, 1)
  assert.equal(first.mode, 0o640)
  assert.deepEqual(first.leftovers, [])
  assert.equal(existsSync(join(work, 'executed')), false)
  const reordered = JSON.stringify(Object.fromEntries(Object.entries(JSON.parse(raw)).reverse()))
  const second = converge({ contents: first.file, work, runnerEnv: reordered })
  assert.equal(second.code, 100, second.out)
  assert.equal(second.restarts, 1)
  const changed = converge({ contents: second.file, work, runnerEnv: '{"BOXLITE_EXPERIMENTAL":""}' })
  assert.equal(changed.code, 100, changed.out)
  assert.equal(changed.restarts, 2)
  assert.doesNotMatch(changed.file, /^Z_LITERAL=/m)
  const removed = converge({ contents: changed.file, work })
  assert.equal(removed.code, 100, removed.out)
  assert.equal(removed.restarts, 3)
  assert.equal(removed.file, baseline)
  assert.equal(converge({ contents: removed.file, work, runnerEnv: '{}' }).restarts, 3)
  const duplicate = converge({ contents: first.file + 'BOXLITE_EXPERIMENTAL=drift\n', work, runnerEnv: raw })
  assert.equal(duplicate.code, 100, duplicate.out)
  assert.equal(duplicate.file, first.file)
  assert.equal(duplicate.restarts, 4)
  // A truncated managed block must leave the original file intact and avoid restart.
  const malformed = first.file.replace('# END BOXLITE_RUNNER_ENV', '')
  const rejected = converge({ contents: malformed, work, runnerEnv: raw })
  assert.equal(rejected.code, 101, rejected.out)
  assert.equal(rejected.file, malformed)
  assert.equal(rejected.restarts, 4)
  assert.deepEqual(rejected.leftovers, [])
})

test('reboot mounts retained state and preserves the verified upgrade instead of fetching the boot image', () => {
  const root = mkdtempSync(join(tmpdir(), 'runner-reboot-'))
  try {
    const boot = Buffer.from(renderRunnerBoot({
      apiUrl: 'https://api.invalid/',
      otlpUrl: 'http://collector:4318',
      binary: { identity: '0.10.0', tarballUrl: 'https://x/t.tar.gz', checksumUrl: 'https://x/t.tar.gz.sha256', tarballName: TARBALL, transport: 'https' },
      port: 3003,
      environment: {},
      platform: {
        hostAddress: 'HOST_IP=1',
        installVolumeMount: '',
        prepareKvm: '',
        prepareHome: 'echo mounted',
        startWrapper: null,
        unitEnvironment: { GCP_ZONE: 'us-east1-b' },
      },
    }), 'base64').toString('utf8')
    const start = boot.indexOf(runnerInstallLock)
    const end = boot.indexOf('tar -xzf /tmp/boxlite-runner')
    assert.ok(start >= 0 && start < end)
    // Stop at the first download. The fixture never installs files or contacts a host.
    const packages = boot.indexOf('# Retry the command')
    const afterKvm = boot.indexOf('\n', boot.indexOf('/dev/kvm is absent'))
    assert.ok(packages >= 0 && packages < afterKvm && afterKvm < end)
    const install = boot.slice(start + runnerInstallLock.length, end)
      .replace(boot.slice(packages, afterKvm), '')
      .replaceAll('/usr/local/bin/', '"$FIXTURE"/')
      .replaceAll('/etc/boxlite/', '"$FIXTURE"/')
      .replaceAll('/etc/systemd/system/', '"$FIXTURE"/')
      .replaceAll('/tmp/', '"$FIXTURE"/')
    const probe = () => spawnSync('bash', ['-c', `set -euo pipefail
curl() { echo download; exit 42; }
systemctl() { return 0; }
sha256sum() { shasum -a 256 "$@"; }
${install}`], { env: { ...process.env, FIXTURE: root }, encoding: 'utf8' })
    const binary = join(root, 'boxlite-runner')
    const receipt = binary + '.installed-version'
    const digest = createHash('sha256').update('upgraded').digest('hex')
    writeFileSync(binary, 'upgraded', { mode: 0o755 })
    writeFileSync(receipt, `0.11.0 ${digest}\n`)
    writeFileSync(join(root, 'boxlite-runner.service'), 'unit')
    writeFileSync(join(root, 'runner.env'), 'CURRENT=1')
    const saved = probe()
    assert.equal(saved.status, 0, saved.stdout + saved.stderr)
    assert.match(saved.stdout, /^mounted$/m)
    assert.equal(readFileSync(binary, 'utf8'), 'upgraded')
    assert.equal(readFileSync(join(root, 'runner.env'), 'utf8'), 'CURRENT=1')

    writeFileSync(binary, 'unexpected')
    const damaged = probe()
    assert.notEqual(damaged.status, 0)
    assert.doesNotMatch(damaged.stdout, /download/)

    for (const file of readdirSync(root)) rmSync(join(root, file))
    const fresh = probe()
    assert.equal(fresh.status, 42, fresh.stdout + fresh.stderr)
    assert.match(fresh.stdout, /mounted\ndownload/)
  } finally {
    rmSync(root, { recursive: true, force: true })
  }
})

test('a locked GCE swap rechecks the completed installer, live boot script and mounted disk', () => {
  const root = mkdtempSync(join(tmpdir(), 'gce-swap-'))
  try {
    const bootPrefix = diskBootPrefix(PREPARE_HOME)
    const script = renderUpgradePayload(target({ bootPrefix, allowDowngrade: true }))
    const lock = script.indexOf(runnerInstallLock)
    const check = script.indexOf('startup=$(systemctl')
    const end = script.indexOf('if [ ! -x /usr/local/bin/boxlite-runner ]')
    const recheck = script.lastIndexOf('startup=$(systemctl')
    assert.ok(lock >= 0 && check > lock && end > check)
    assert.ok(recheck > script.indexOf('tar -xzf') && recheck < script.indexOf('systemctl stop boxlite-runner'))
    const probe = script.slice(check, end).replace('/dev/disk/by-id/google-boxlite-data', '"$EXPECTED_DISK"')
    writeFileSync(join(root, 'disk'), '')
    const run = (state: string, boot: string, mounted: string) => spawnSync('bash', ['-c', `set -euo pipefail
systemctl() { printf 'SubState=%s\\nResult=success\\nExecMainStartTimestamp=started\\n' "$STATE"; }
curl() { printf '%s' "$BOOT"; }
sha256sum() { shasum -a 256 "$@"; }
findmnt() { echo "$MOUNTED"; }
${probe}
echo ready`], {
      encoding: 'utf8', cwd: root, env: {
        ...process.env, STATE: state, BOOT: boot + 'private host settings', MOUNTED: mounted, EXPECTED_DISK: 'disk',
      },
    })
    const ready = run('exited', bootPrefix, 'disk')
    assert.equal(ready.status, 0, ready.stderr)
    assert.equal(ready.stdout.trim(), 'ready')
    for (const refused of [run('start', bootPrefix, 'disk'), run('exited', 'stale', 'disk'), run('dead', bootPrefix, 'other')]) {
      assert.equal(refused.status, 1)
      assert.doesNotMatch(refused.stdout + refused.stderr, /ready|private host settings/)
    }
  } finally {
    rmSync(root, { recursive: true, force: true })
  }
})

test('a matching replacement archive and checksum cannot change the bytes selected by Apply', digestsLocally, () => {
  const staged = resolveRunnerBinary({
    configRoot: '.', readVersion: () => '0.10.0',
    environment: { RUNNER_ARTIFACT_SOURCE: 'build', RUNNER_ARTIFACT_REF: 'c'.repeat(40) },
    staging: { cloud: 'gcp', bucket: 'boxlite-dev-test-bucket' },
  })
  const sidecar = (bytes: string) => createHash('sha256').update(bytes).digest('hex') + '  ' + staged.tarballName
  const pin = (stdout: string) => pinRunnerArchive(staged, (program, args) => {
    assert.equal(program, 'gcloud')
    assert.ok(args.includes(staged.checksumUrl))
    return { stdout, ok: true, status: 0, stderr: '' }
  })
  assert.throws(() => pin(sidecar('a') + '\n' + sidecar('b')), /Cannot pin/)
  assert.throws(() => pin(sidecar('a').replace(staged.tarballName, 'other')), /Cannot pin/)
  const archive = pin(sidecar('a'))
  const work = mkdtempSync(join(tmpdir(), 'runner-pin-'))
  try {
    const install = (bytes: string) => {
      writeFileSync(join(work, 'runner.tar.gz'), bytes)
      writeFileSync(join(work, 'runner.sha256'), sidecar(bytes))
      return bash(`WORK="${work}"
gcloud() { :; }
${fetchVerifiedRunner(archive, 'upgrade', 'us-east-1')}`)
    }
    assert.equal(install('a').code, 0)
    const changed = install('b')
    assert.equal(changed.code, 1)
    assert.match(changed.out, /archive changed after selection/)
  } finally {
    rmSync(work, { recursive: true, force: true })
  }
})
