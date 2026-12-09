import assert from 'node:assert/strict'
import { execFileSync, spawnSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import { mkdirSync, mkdtempSync, readFileSync, rmSync, statSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import test, { type TestContext } from 'node:test'
import { fileURLToPath } from 'node:url'
import openCode from '../runner-image/opencode.json' with { type: 'json' }
import { checkRunnerOpenCode, RUNNER_OPENCODE } from '../stack/runner-opencode.ts'

const installer = fileURLToPath(new URL('../runner-image/install-opencode.sh', import.meta.url))
const license = fileURLToPath(new URL('../runner-image/opencode.LICENSE', import.meta.url))
const digest = (bytes: Buffer) => createHash('sha256').update(bytes).digest('hex')

const fixture = (t: TestContext) => {
  const root = mkdtempSync(join(tmpdir(), 'runner-opencode-'))
  t.after(() => rmSync(root, { recursive: true, force: true }))
  const bin = join(root, 'bin')
  const archive = join(root, 'fixture.tar.gz')
  const bytes = Buffer.from('OpenCode image fixture')
  mkdirSync(bin)
  writeFileSync(join(root, 'opencode'), bytes)
  execFileSync('tar', ['-czf', archive, '-C', root, 'opencode'])
  writeFileSync(join(bin, 'uname'), '#!/bin/sh\ncase "$1" in -s) echo Linux ;; -m) echo x86_64 ;; esac\n', {
    mode: 0o755,
  })
  writeFileSync(join(bin, 'curl'), '#!/bin/sh\nfor argument do :; done\ncp "$ARCHIVE_FIXTURE" "$argument"\n', {
    mode: 0o755,
  })
  const destination = join(root, 'install')
  const executable = join(destination, openCode.version, openCode.platform, 'opencode')
  const run = (overrides: NodeJS.ProcessEnv = {}) =>
    spawnSync('bash', [installer, destination], {
      encoding: 'utf8',
      env: {
        ...process.env,
        PATH: `${bin}:${process.env.PATH}`,
        ARCHIVE_FIXTURE: archive,
        OPENCODE_VERSION: openCode.version,
        OPENCODE_PLATFORM: openCode.platform,
        OPENCODE_URL: openCode.url,
        OPENCODE_ARCHIVE_SHA256: digest(readFileSync(archive)),
        OPENCODE_EXECUTABLE_SHA256: digest(bytes),
        OPENCODE_LICENSE: license,
        ...overrides,
      },
    })
  const bootCheck = () =>
    spawnSync(
      'bash',
      [
        '-ec',
        checkRunnerOpenCode.replaceAll(RUNNER_OPENCODE, executable).replace(openCode.executableSha256, digest(bytes)),
      ],
      { encoding: 'utf8' },
    )
  return { bootCheck, bytes, destination, executable, run }
}

test('build-time provisioning installs a read-only executable accepted by the offline boot check', (t) => {
  const f = fixture(t)
  const build = f.run()
  assert.equal(build.status, 0, build.stderr)
  assert.deepEqual(readFileSync(f.executable), f.bytes)
  assert.equal(statSync(f.executable).mode & 0o777, 0o555)
  const receipt = join(f.destination, openCode.version, `${openCode.platform}.sha256`)
  assert.equal(readFileSync(receipt, 'utf8'), `${digest(f.bytes)}  ${openCode.platform}/opencode\n`)
  assert.deepEqual(readFileSync(join(f.destination, openCode.version, openCode.platform, 'LICENSE')), readFileSync(license))
  const boot = f.bootCheck()
  assert.equal(boot.status, 0, boot.stderr)
  assert.equal(boot.stderr, '')
})

test('an unavailable archive leaves image provisioning incomplete', (t) => {
  const f = fixture(t)
  assert.notEqual(f.run({ ARCHIVE_FIXTURE: join(f.destination, 'missing.tar.gz') }).status, 0)
  assert.throws(() => statSync(f.executable), { code: 'ENOENT' })
})

for (const [variable, reason] of [
  ['OPENCODE_ARCHIVE_SHA256', 'archive'],
  ['OPENCODE_EXECUTABLE_SHA256', 'executable'],
] as const) {
  test(`a mismatched ${reason} prevents publication but an unprovisioned host can boot`, (t) => {
    const f = fixture(t)
    const build = f.run({ [variable]: '0'.repeat(64) })
    assert.notEqual(build.status, 0)
    assert.match(build.stderr, new RegExp(`OpenCode ${reason} SHA-256 mismatch`))
    assert.throws(() => statSync(f.executable), { code: 'ENOENT' })
    const boot = f.bootCheck()
    assert.equal(boot.status, 0)
    assert.match(boot.stderr, /Managed OpenCode .* is unavailable/)
  })
}
