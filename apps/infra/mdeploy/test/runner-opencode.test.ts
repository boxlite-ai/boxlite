import assert from 'node:assert/strict'
import { execFileSync, spawnSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import {
  chmodSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  readlinkSync,
  rmSync,
  writeFileSync,
} from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import test, { type TestContext } from 'node:test'
import { openCodeDeployment, RUNNER_OPENCODE_CACHE } from '../stack/runner-opencode.ts'

function openCodeFixture(t: TestContext) {
  const root = mkdtempSync(join(tmpdir(), 'runner-opencode-'))
  t.after(() => rmSync(root, { recursive: true, force: true }))
  const bin = join(root, 'bin')
  const cache = join(root, 'cache')
  const archive = join(root, 'download')
  const executable = Buffer.from('pinned OpenCode test payload\n')
  mkdirSync(bin)
  writeFileSync(join(root, 'opencode'), executable)
  execFileSync('tar', ['-czf', archive, '-C', root, 'opencode'])
  const digest = (bytes: Buffer) => createHash('sha256').update(bytes).digest('hex')
  const artifact = {
    url: 'https://example.test/opencode-linux-x64.tar.gz',
    archiveSha256: digest(readFileSync(archive)),
    executableSha256: digest(executable),
  }
  writeFileSync(join(bin, 'uname'), '#!/bin/bash\necho x86_64\n', { mode: 0o755 })
  writeFileSync(
    join(bin, 'curl'),
    '#!/bin/bash\necho download >> "$TEST_ROOT/events"\ncp "$TEST_ROOT/download" "${@: -1}"\n',
    { mode: 0o755 },
  )
  const run = (script: string) =>
    spawnSync('bash', ['-eu', '-c', script.replaceAll(RUNNER_OPENCODE_CACHE, cache)], {
      env: { ...process.env, PATH: `${bin}:${process.env.PATH}`, TEST_ROOT: root },
      encoding: 'utf8',
      timeout: 10_000,
    })
  return { archive, artifact, cache, executable, root, run }
}

test('publishes verified bytes once and repairs a damaged executable from the local archive', (t) => {
  const f = openCodeFixture(t)
  const { install } = openCodeDeployment(f.artifact)
  const current = join(f.cache, 'current')
  const binary = join(current, 'opencode')
  const first = f.run(install)
  assert.equal(first.status, 0, first.stderr)
  assert.deepEqual(readFileSync(binary), f.executable)
  const oldGeneration = readlinkSync(current)
  const again = f.run(install)
  assert.equal(again.status, 0, again.stderr)
  assert.equal(readlinkSync(current), oldGeneration)

  rmSync(f.archive)
  chmodSync(binary, 0o755)
  writeFileSync(binary, 'damaged')
  const repaired = f.run(install)
  assert.equal(repaired.status, 0, repaired.stderr)
  assert.notEqual(readlinkSync(current), oldGeneration)
  assert.deepEqual(readFileSync(binary), f.executable)
  assert.equal(readFileSync(join(f.cache, oldGeneration, 'opencode'), 'utf8'), 'damaged')
  assert.equal(readFileSync(join(f.root, 'events'), 'utf8'), 'download\n')
})

for (const field of ['archiveSha256', 'executableSha256'] as const) {
  test(`reports ${field} mismatch and leaves no published program`, (t) => {
    const f = openCodeFixture(t)
    const { install } = openCodeDeployment({ ...f.artifact, [field]: '0'.repeat(64) })
    const result = f.run(install)
    assert.equal(result.status, 0, result.stderr)
    assert.match(result.stderr, /SHA256 mismatch/)
    assert.match(result.stderr, /Managed OpenCode is unavailable/)
    assert.equal(existsSync(join(f.cache, 'current')), false)
  })
}
