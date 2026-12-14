import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import { mkdtempSync, readFileSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import test, { type TestContext } from 'node:test'
import { mockRunnerStack } from './support/gcp-runner-stack.ts'

const commands = ['update', 'install -y curl ca-certificates iproute2 nfs-common', 'update', 'install -y gcsfuse']
const listsLock = 'E: Could not get lock /var/lib/apt/lists/lock. It is held by process 42 (apt-get)'
const frontendLock = 'E: Could not get lock /var/lib/dpkg/lock-frontend. It is held by process 42'

function packageStepsFor(t: TestContext) {
  const { provider, resources, requestFor } = mockRunnerStack(t)
  provider(requestFor(1))
  const boot: string = resources.get('Runner')!.args.metadata['startup-script'].value
  const start = boot.indexOf('set -euo pipefail')
  const end = boot.indexOf('\ngroupadd -f kvm')
  assert.ok(start >= 0 && end > start)
  return boot.slice(start, end)
    .replaceAll('/usr/share/keyrings/cloud.google.gpg', 'cloud.google.gpg')
    .replaceAll('/etc/apt/sources.list.d/gcsfuse.list', 'gcsfuse.list')
}

test('consecutive Runner boots refresh the gcsfuse keyring without a terminal', t => {
  if (spawnSync('gpg', ['--version']).error) return t.skip('GnuPG is unavailable')
  const steps = packageStepsFor(t)
  const cwd = mkdtempSync(join(tmpdir(), 'runner-gpg-'))
  t.after(() => rmSync(cwd, { recursive: true, force: true }))
  const run = (key: string) => spawnSync('bash', ['-c',
    'fuser() { return 1; }; apt-get() { :; }; curl() { printf "%s\\n" "$KEY"; }\n' + steps,
  ], { cwd, encoding: 'utf8', timeout: 5000, env: { ...process.env, GNUPGHOME: cwd, KEY: key } })
  for (const bytes of ['first', 'second']) {
    const armor = spawnSync('gpg', ['--batch', '--enarmor'], {
      input: bytes, encoding: 'utf8', env: { ...process.env, GNUPGHOME: cwd },
    })
    assert.equal(armor.status, 0, armor.stderr)
    const result = run(armor.stdout)
    assert.equal(result.status, 0, result.stderr)
    assert.equal(readFileSync(join(cwd, 'cloud.google.gpg'), 'utf8'), bytes)
  }
  assert.notEqual(run('invalid').status, 0)
  assert.equal(readFileSync(join(cwd, 'cloud.google.gpg'), 'utf8'), 'second')
})

test('Runner boot handles APT failures at the individual package step', async (t) => {
  const packageSteps = packageStepsFor(t)

  function run(step: number, failures: number, diagnostic: string, status = 100) {
    const cwd = mkdtempSync(join(tmpdir(), 'runner-apt-'))
    t.after(() => rmSync(cwd, { recursive: true, force: true }))
    const mocks = `
fuser() { return 1; }
curl() { :; }
gpg() { :; }
sleep() { echo "sleep $*"; }
apt-get() {
  echo "apt $*"
  local call
  read -r call < count
  echo "$((call + 1))" > count
  if (( call >= STEP && call < STEP + FAILURES )); then
    echo "$DIAGNOSTIC" >&2
    return "$STATUS"
  fi
}
echo 0 > count
`
    const result = spawnSync('bash', ['-c', mocks + packageSteps + '\necho continued'], {
      cwd,
      env: {
        ...process.env,
        STEP: String(step),
        FAILURES: String(failures),
        DIAGNOSTIC: diagnostic,
        STATUS: String(status),
      },
      encoding: 'utf8',
      timeout: 5000,
    })
    assert.ifError(result.error)
    return { ...result, trace: result.stdout.trim().split('\n') }
  }

  const trace = commands.map((command) => 'apt ' + command)
  const diagnostics = [
    listsLock + '\nE: Unable to lock directory /var/lib/apt/lists/',
    frontendLock,
    'E: Could not get lock /var/lib/apt/lists/lock - open (11: Resource temporarily unavailable)',
    'E: Could not get lock /var/cache/apt/archives/lock. It is held by process 42',
  ]
  for (const [step, diagnostic] of diagnostics.entries()) {
    await t.test(`recovers at step ${step + 1}: ${commands[step]}`, () => {
      const result = run(step, 1, diagnostic)
      assert.equal(result.status, 0, result.stderr)
      assert.deepEqual(result.trace, [...trace.slice(0, step + 1), 'sleep 15', ...trace.slice(step), 'continued'])
      assert.ok(result.stderr.includes(diagnostic))
      assert.match(result.stderr, /waiting/i)
    })
  }

  await t.test('persistent frontend contention exhausts the budget before gcsfuse', () => {
    const result = run(1, 41, frontendLock)
    assert.equal(result.status, 100)
    const waits = Array.from({ length: 40 }, () => [trace[1], 'sleep 15']).flat()
    assert.deepEqual(result.trace, [trace[0], ...waits, trace[1]])
    assert.ok(result.stderr.includes(frontendLock))
    assert.match(result.stderr, /exhausted/i)
  })

  await t.test('the last allowed attempt can acquire the dpkg database lock', () => {
    const result = run(1, 40, 'E: Could not get lock /var/lib/dpkg/lock. It is held by process 42')
    assert.equal(result.status, 0, result.stderr)
    assert.equal(result.trace.filter((line) => line === 'sleep 15').length, 40)
    assert.deepEqual(result.trace.slice(-4), [...trace.slice(1), 'continued'])
  })

  for (const [diagnostic, status] of [
    ['E: Unable to locate package nfs-common', 100],
    [frontendLock + '\nE: Unable to locate package nfs-common', 100],
    ['E: Could not open lock file /var/lib/dpkg/lock-frontend - open (13: Permission denied)', 100],
    ['E: Could not open lock file /var/lib/dpkg/lock-frontend - open (11: Resource temporarily unavailable)', 100],
    ['unexpected failure', 42],
  ] as const) {
    await t.test(diagnostic, () => {
      const result = run(1, 1, diagnostic, status)
      assert.deepEqual(result.trace, trace.slice(0, 2))
      assert.equal(result.status, status)
      assert.ok(result.stderr.includes(diagnostic))
    })
  }
})
