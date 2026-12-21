import assert from 'node:assert/strict'
import { execFileSync, spawnSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import { mkdirSync, mkdtempSync, readFileSync, readlinkSync, rmSync, statSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import test, { type TestContext } from 'node:test'
import { fileURLToPath } from 'node:url'
import openCode from '../runner-opencode/opencode.json' with { type: 'json' }
import { renderStagedOpenCodePolicy } from '../stack/runner-opencode.ts'
import { guestFile } from '../stack/guest-tools.ts'
import { guestFixture } from './guest-tools-fixture.ts'

const installer = fileURLToPath(new URL('../runner-opencode/install-opencode.sh', import.meta.url))
const license = fileURLToPath(new URL('../runner-opencode/opencode.LICENSE', import.meta.url))
const digest = (bytes: Buffer) => createHash('sha256').update(bytes).digest('hex')

function requiresTools(...tools: string[]) {
  const missing = tools.filter((tool) => !spawnSync(tool, ['--version'], { encoding: 'utf8' }).stdout?.includes('GNU coreutils'))
  return missing.length ? { skip: `GNU coreutils required: ${missing.join(', ')}` } : {}
}

const checksumTools = requiresTools('sha256sum')

const fixture = (t: TestContext) => {
  const root = mkdtempSync(join(tmpdir(), 'runner-opencode-'))
  t.after(() => rmSync(root, { recursive: true, force: true }))
  const bin = join(root, 'bin')
  const archive = join(root, 'fixture.tar.gz')
  const bytes = Buffer.from('OpenCode artifact fixture')
  mkdirSync(bin)
  writeFileSync(join(root, 'opencode'), bytes)
  execFileSync('tar', ['-czf', archive, '-C', root, 'opencode'])
  writeFileSync(join(bin, 'uname'), '#!/bin/sh\ncase "$1" in -s) echo Linux ;; -m) echo x86_64 ;; esac\n', {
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
        OPENCODE_ARCHIVE: archive,
        OPENCODE_VERSION: openCode.version,
        OPENCODE_PLATFORM: openCode.platform,
        OPENCODE_ARCHIVE_SHA256: digest(readFileSync(archive)),
        OPENCODE_EXECUTABLE_SHA256: digest(bytes),
        OPENCODE_LICENSE: license,
        ...overrides,
      },
    })
  return { archive, bin, bytes, destination, executable, run }
}

test('mounted scripts use only the adjacent CLI and keep state in the Box', (t) => {
  const f = fixture(t)
  mkdirSync(f.destination)
  for (const name of ['setup.sh', 'common.sh', 'start.sh']) {
    writeFileSync(join(f.destination, name), guestFile('opencode', name))
  }
  const imageCli = join(f.bin, 'opencode')
  const cli = join(f.destination, 'opencode')
  writeFileSync(imageCli, '#!/bin/sh\necho image-cli\n', { mode: 0o755 })
  writeFileSync(cli, `#!/bin/sh
case "$*" in
  'service get remote') echo "$REMOTE" ;;
  'service get hostname') echo 0.0.0.0 ;;
  'service get port') echo 47096 ;;
  'service start') echo started ;;
  *) exit 98 ;;
esac
`, { mode: 0o755 })
  const run = (name: string, remote = 'false', home = f.bin, first = f.destination) =>
    spawnSync('sh', [join(f.destination, name), '47096'], {
      encoding: 'utf8',
      env: { PATH: `${first}:${f.bin}:${process.env.PATH}`, HOME: home, REMOTE: remote },
    })
  assert.equal(run('setup.sh', 'true').stdout, 'remote\n')
  assert.equal(run('setup.sh').stdout, 'stopped\n')
  // The account home must be resolved inside the guest, even for an unnamed image.
  assert.equal(run('setup.sh', 'true', '').stdout, 'remote\n')
  assert.equal(run('setup.sh', 'true', f.bin, f.bin).stdout, 'remote\n')
  assert.equal(run('start.sh').stdout, 'started\n')
  rmSync(cli)
  for (const name of ['setup.sh', 'start.sh']) {
    const result = run(name)
    assert.notEqual(result.status, 0)
    assert.doesNotMatch(result.stdout, /image-cli/)
  }
})

test('the staged archive installs a read-only executable, receipt and license', checksumTools, (t) => {
  const f = fixture(t)
  const build = f.run()
  assert.equal(build.status, 0, build.stderr)
  assert.deepEqual(readFileSync(f.executable), f.bytes)
  assert.equal(statSync(f.executable).mode & 0o777, 0o555)
  const receipt = join(f.destination, openCode.version, `${openCode.platform}.sha256`)
  assert.equal(readFileSync(receipt, 'utf8'), `${digest(f.bytes)}  ${openCode.platform}/opencode\n`)
  assert.deepEqual(readFileSync(join(f.destination, openCode.version, openCode.platform, 'LICENSE')), readFileSync(license))
})

test('the installer requires a local archive', (t) => {
  const f = fixture(t)
  const result = f.run({ OPENCODE_ARCHIVE: '' })
  assert.notEqual(result.status, 0)
  assert.match(result.stderr, /OpenCode requires a regular archive file/)
  assert.throws(() => statSync(f.executable), { code: 'ENOENT' })
})

for (const [variable, reason] of [
  ['OPENCODE_ARCHIVE_SHA256', 'archive'],
  ['OPENCODE_EXECUTABLE_SHA256', 'executable'],
] as const) {
  test(`a mismatched ${reason} prevents installation`, checksumTools, (t) => {
    const f = fixture(t)
    const build = f.run({ [variable]: '0'.repeat(64) })
    assert.notEqual(build.status, 0)
    assert.match(build.stderr, new RegExp(`OpenCode ${reason} SHA-256 mismatch`))
    assert.throws(() => statSync(f.executable), { code: 'ENOENT' })
  })
}

test('dev host policy retries an unavailable archive and reuses the verified install', requiresTools('sha256sum', 'timeout'), (t) => {
  const f = fixture(t)
  const bucket = 'boxlite-dev-artifacts'
  const tools = guestFixture(join(f.bin, 'fixtures'))
  const scripts = renderStagedOpenCodePolicy(bucket)
  const current = join(f.destination, 'current')
  const release = join(f.destination, openCode.version, openCode.platform)
  const archiveHash = digest(readFileSync(f.archive))
  const policy = (phase: 'validate' | 'enforce') =>
    tools.render(scripts[phase])
      .replaceAll('/opt/boxlite/agents/opencode/', `${f.destination}/`)
      .replaceAll("bash \"$work/install.sh\" '/opt/boxlite/agents/opencode'", `bash "$work/install.sh" '${f.destination}'`)
      .replaceAll(openCode.archiveSha256, archiveHash)
      .replaceAll(openCode.executableSha256, digest(f.bytes))
  writeFileSync(
    join(f.bin, 'gcloud'),
    `#!/bin/sh
[ "$1 $2" = "storage cp" ] || exit 2
${tools.command}
[ "$3" = "gs://${bucket}/runner/opencode/${openCode.version}/${archiveHash}.tar.gz" ] || exit 3
cp -- "$ARCHIVE_FIXTURE" "$4"
`,
    { mode: 0o755 },
  )
  writeFileSync(join(f.bin, 'logger'), '#!/bin/sh\nprintf "%s\\n" "$*"\n', { mode: 0o755 })
  const runPolicy = (phase: 'validate' | 'enforce', archive = f.archive) =>
    spawnSync('bash', ['-c', policy(phase)], {
      encoding: 'utf8',
      env: { ...process.env, PATH: `${f.bin}:${process.env.PATH}`, ARCHIVE_FIXTURE: archive },
    })
  const missing = join(f.destination, 'missing.tar.gz')
  assert.equal(runPolicy('validate').status, 101)
  const failed = runPolicy('enforce', missing)
  assert.equal(failed.status, 1, failed.stderr)
  assert.match(failed.stdout, /unavailable.*retry/)
  assert.throws(() => statSync(current), { code: 'ENOENT' })
  assert.equal(runPolicy('validate').status, 101)

  const installed = runPolicy('enforce')
  assert.equal(installed.status, 100, installed.stderr)
  assert.match(installed.stdout, /Installed managed OpenCode/, installed.stderr)
  assert.equal(readlinkSync(current), release)
  for (const name of ['setup.sh', 'common.sh', 'start.sh', 'launch.sh']) {
    const file = join(current, name)
    const expected = guestFile('opencode', name)
    assert.deepEqual(readFileSync(file), expected)
    assert.equal(statSync(file).mode & 0o777, 0o555)
    rmSync(file)
    writeFileSync(file, 'damaged')
    assert.equal(runPolicy('validate').status, 101)
    assert.equal(runPolicy('enforce', missing).status, 100)
    assert.deepEqual(readFileSync(file), expected)
  }
  rmSync(current)
  assert.equal(runPolicy('validate').status, 101)
  assert.equal(runPolicy('enforce', missing).status, 100)
  assert.equal(readlinkSync(current), release)
  assert.deepEqual(readFileSync(f.executable), f.bytes)
  assert.equal(statSync(f.executable).mode & 0o777, 0o555)
  assert.equal(runPolicy('validate').status, 100)
  assert.equal(runPolicy('enforce', missing).stdout, '')
})
