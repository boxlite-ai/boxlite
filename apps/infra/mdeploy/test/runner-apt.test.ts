import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import { mkdtempSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import test from 'node:test'
import { mockRunnerStack } from './support/gcp-runner-stack.ts'

const commands = ['update', 'install -y curl ca-certificates iproute2 nfs-common', 'update', 'install -y gcsfuse']
const listsLock = 'E: Could not get lock /var/lib/apt/lists/lock. It is held by process 42 (apt-get)'
const frontendLock = 'E: Could not get lock /var/lib/dpkg/lock-frontend. It is held by process 42'

test('Runner boot handles APT failures at the individual package step', async (t) => {
  const { provider, resources, requestFor } = mockRunnerStack(t)
  provider(requestFor(1))
  const boot: string = resources.get('Runner')!.args.metadataStartupScript.value
  const strict = boot.indexOf('set -euo pipefail')
  // Only the package steps belong in the fake host. Disk preparation and
  // the installer lock use absolute paths on the real Runner.
  const start = boot.indexOf('apt_with_lock_retry() (')
  const end = boot.indexOf('\ngroupadd -f kvm')
  assert.ok(strict >= 0 && start > strict && end > start)
  const packageSteps = boot.slice(strict, boot.indexOf('\n', strict) + 1) + boot.slice(start, end).replace('/etc/apt/sources.list.d/gcsfuse.list', 'gcsfuse.list')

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
