import assert from 'node:assert/strict'
import { execFileSync, spawnSync } from 'node:child_process'
import { chownSync, mkdirSync, mkdtempSync, readFileSync, rmSync, statSync, symlinkSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import test, { type TestContext } from 'node:test'
import codex from '../runner-codex/codex.json' with { type: 'json' }
import { renderStagedCodexPolicy } from '../stack/runner-codex.ts'
import { guestFile } from '../stack/guest-tools.ts'
import { guestFixture } from './guest-tools-fixture.ts'

const archive = process.env.BOXLITE_TEST_CODEX_ARCHIVE
const gnu = spawnSync('sha256sum', ['--version'], { encoding: 'utf8' }).stdout?.includes('GNU coreutils')

function fixture(t: TestContext) {
  const work = mkdtempSync(join(tmpdir(), 'runner-codex-'))
  t.after(() => rmSync(work, { recursive: true, force: true }))
  const root = join(work, 'install')
  const bin = join(work, 'bin')
  mkdirSync(bin)
  writeFileSync(join(bin, 'uname'), '#!/bin/sh\ncase "$1" in -s) echo Linux ;; -m) echo x86_64 ;; esac\n', { mode: 0o755 })
  const tools = guestFixture(join(work, 'fixtures'))
  writeFileSync(join(bin, 'gcloud'), `#!/bin/sh\n${tools.command}\ncp "$ARCHIVE" "$4"\n`, { mode: 0o755 })
  const policy = renderStagedCodexPolicy('test-bucket')
  const run = (phase: 'validate' | 'enforce', source?: string) => {
    const script = tools.render(policy[phase]).replaceAll('/opt/boxlite/agents/codex', root)
    const result = spawnSync('bash', ['-c', script], {
      env: { PATH: `${bin}:${process.env.PATH}`, ARCHIVE: source },
      encoding: 'utf8',
    })
    return result.status
  }
  return { root, run, work }
}

test('Codex rejects corrupt downloads without installing an executable', { skip: !gnu }, t => {
  const { root, run, work } = fixture(t)
  const corrupt = join(work, 'corrupt')
  writeFileSync(corrupt, 'not a release')
  assert.equal(run('validate'), 101)
  assert.notEqual(run('enforce', corrupt), 100)
  assert.throws(() => statSync(join(root, 'bin/codex')), { code: 'ENOENT' })
})

test('real Codex release is verified, atomically published and reusable offline', {
  skip: !gnu || !archive ? 'requires GNU coreutils and BOXLITE_TEST_CODEX_ARCHIVE' : false,
}, t => {
  const { root, run } = fixture(t)
  assert.equal(run('enforce', archive), 100)
  const release = root
  assert.equal(run('validate'), 100)
  assert.equal(run('enforce'), 100)
  for (const name of ['bin/codex', 'bin/codex-code-mode-host', 'bin/codex-exec-server', 'codex-resources/bwrap', 'codex-path/rg']) {
    assert.ok(statSync(join(release, name)).mode & 0o111)
  }
  assert.equal(JSON.parse(readFileSync(join(release, 'codex-package.json'), 'utf8')).entrypoint, 'bin/codex')
  const executable = join(release, 'bin/codex')
  const owner = statSync(release)
  for (const path of [join(release, 'bin'), executable]) {
    assert.equal(statSync(path).uid, owner.uid)
    assert.equal(statSync(path).gid, owner.gid)
  }
  if (process.getuid?.() === 0) {
    chownSync(executable, 1001, 1001)
    assert.equal(run('validate'), 101)
    chownSync(executable, owner.uid, owner.gid)
  }
  rmSync(join(release, 'codex-path/rg'))
  assert.equal(run('validate'), 101)
  assert.equal(run('enforce', archive), 100)
  for (const name of ['common.sh', 'setup.sh', 'start.sh']) {
    const actual = readFileSync(join(release, name))
    assert.deepEqual(actual, guestFile('codex', name))
    assert.equal(spawnSync('sh', ['-n', join(release, name)]).status, 0)
  }
})

test('guest setup isolates Box tokens, reuses them and rejects foreign listeners', t => {
  const { root, work } = fixture(t)
  mkdirSync(root)
  const bin = join(work, 'bin')
  for (const script of ['setup.sh', 'common.sh']) {
    const source = readFileSync(new URL(`../runner-codex/${script}`, import.meta.url), 'utf8')
    writeFileSync(join(root, script), source.replace('/dev/shm/boxlite-codex', '"$TEST_RUNTIME"'))
  }
  mkdirSync(join(root, 'bin'))
  writeFileSync(join(root, 'bin/codex'), '#!/bin/sh\n[ -w "$CODEX_HOME" ] || exit 1\necho "codex-cli $VERSION"\n', { mode: 0o755 })
  writeFileSync(join(bin, 'curl'), '#!/bin/sh\nexit "$HEALTH"\n', { mode: 0o755 })
  const setup = (box: string, health = '1', version = codex.version) =>
    spawnSync('sh', [join(root, 'setup.sh')], {
      env: { PATH: `${bin}:${process.env.PATH}`, CODEX_HOME: join(work, box), TEST_RUNTIME: join(work, 'run-' + box), HEALTH: health, VERSION: version },
      encoding: 'utf8',
    })
  const token = (box: string) => join(work, 'run-' + box, 'boxlite.token')
  assert.equal(setup('first').stdout, 'stopped\n')
  const first = readFileSync(token('first'), 'utf8')
  assert.match(first.trim(), /^[a-f0-9]{64}$/)
  assert.equal(statSync(token('first')).mode & 0o777, 0o600)
  assert.equal(setup('first').status, 0)
  assert.equal(readFileSync(token('first'), 'utf8'), first)
  const sdkToken = join(work, 'first', 'boxlite.token')
  assert.equal(readFileSync(sdkToken, 'utf8'), first)
  rmSync(join(work, 'run-first'), { recursive: true })
  assert.throws(() => readFileSync(sdkToken), { code: 'ENOENT' })
  assert.equal(setup('first').status, 0)
  assert.equal(readFileSync(sdkToken, 'utf8'), readFileSync(token('first'), 'utf8'))
  assert.notEqual(readFileSync(token('first'), 'utf8'), first)
  assert.equal(setup('second').status, 0)
  assert.notEqual(readFileSync(token('second'), 'utf8'), first)
  // A pre-upgrade disk stores the generated credential directly at the SDK path.
  const legacy = join(work, 'legacy', 'boxlite.token')
  mkdirSync(join(work, 'legacy'))
  writeFileSync(legacy, first, { mode: 0o600 })
  assert.notEqual(setup('legacy', '0').status, 0)
  assert.ok(readFileSync(legacy, 'utf8') === first)
  assert.equal(setup('legacy').status, 0)
  const rotated = readFileSync(token('legacy'), 'utf8')
  assert.ok(rotated !== first && readFileSync(legacy, 'utf8') === rotated)
  assert.equal(setup('legacy').stdout, 'stopped\n')
  assert.ok(readFileSync(legacy, 'utf8') === rotated)
  rmSync(join(work, 'run-legacy'), { recursive: true })
  assert.equal(setup('legacy').status, 0)
  assert.ok(readFileSync(legacy, 'utf8') !== rotated)
  for (const invalid of ['unrelated', first.trim(), first + '\n', first + 'extra', 'z'.repeat(64) + '\n']) {
    rmSync(legacy)
    writeFileSync(legacy, invalid)
    assert.notEqual(setup('legacy').status, 0)
    assert.ok(readFileSync(legacy, 'utf8') === invalid)
  }
  rmSync(legacy)
  const foreign = readFileSync(token('first'), 'utf8')
  symlinkSync(token('first'), legacy)
  assert.notEqual(setup('legacy').status, 0)
  assert.ok(readFileSync(legacy, 'utf8') === foreign)
  assert.notEqual(setup('foreign', '0').status, 0)
  // Slim images supply the shell utilities but no HTTP client.
  rmSync(join(bin, 'curl'))
  for (const tool of ['cat', 'chmod', 'mkdir', 'ln', 'nohup', 'od', 'readlink', 'sleep', 'tr']) {
    symlinkSync(execFileSync('sh', ['-c', 'command -v "$1"', 'sh', tool], { encoding: 'utf8' }).trim(), join(bin, tool))
  }
  writeFileSync(join(root, 'busybox'), '#!/bin/sh\n[ "$*" = "nc -n -w 1 127.0.0.1 47098" ] || exit 2\necho checked > "$CODEX_HOME/check"\necho "HTTP/1.1 $HEALTH result"\n', { mode: 0o755 })
  const withoutCurl = (health: string) => spawnSync('/bin/sh', [join(root, 'setup.sh')], {
    env: { PATH: bin, CODEX_HOME: join(work, 'slim'), TEST_RUNTIME: join(work, 'run-slim'), HEALTH: health, VERSION: codex.version },
    encoding: 'utf8',
  })
  assert.equal(withoutCurl('503').stdout, 'stopped\n')
  assert.equal(readFileSync(join(work, 'slim/check'), 'utf8'), 'checked\n')
  assert.notEqual(withoutCurl('200').status, 0)
  assert.equal(setup('different-version', '1', '0.0.1').status, 0)
  mkdirSync(join(work, 'run-symlink'))
  symlinkSync(token('first'), token('symlink'))
  assert.notEqual(setup('symlink').status, 0)
})
