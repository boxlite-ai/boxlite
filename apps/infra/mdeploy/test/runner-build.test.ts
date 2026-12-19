/*
 * Staging a runner for one commit.
 *
 * What is worth pinning are the three properties the incumbent script earned the
 * hard way: the commit an object claims has to be the commit it holds, the
 * destination is checked before minutes of compilation, and a key is written
 * once. The last one is the subtle one — everything downstream treats
 * version+commit as an identity and looks at no content, so a second
 * publication under one key is a fleet split across two sets of bytes under one
 * reported version.
 */

import assert from 'node:assert/strict'
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { isAbsolute, join } from 'node:path'
import test, { type TestContext } from 'node:test'
import { fileURLToPath } from 'node:url'
import { RunnerBuildError, buildRunner, inspectCheckout } from '../src/runner-build.ts'
import codex from '../runner-codex/codex.json' with { type: 'json' }
import { CODEX_ARTIFACT } from '../stack/runner-codex.ts'
import openCode from '../runner-opencode/opencode.json' with { type: 'json' }
import { OPEN_CODE_ARTIFACT } from '../stack/runner-opencode.ts'
import { guestTools } from '../stack/guest-tools.ts'
import { readWorkspaceVersion } from '../stack/runner-binary.ts'
import type { CommandResult, RunCommand } from '../src/upgrade-runners.ts'

const REF = 'a'.repeat(40)

/**
 * The committed example, not this machine's stage file.
 *
 * These drive the real `--stage` resolution, so the stages they name have to be
 * declared somewhere — and `.mstage.config.json` is not committed, so on a
 * runner there is nothing to declare them. Reading the example also keeps it
 * from going stale: a stage dropped from it fails here.
 */
const EXAMPLE = fileURLToPath(new URL('../../.mstage.config.example.json', import.meta.url))
/**
 * What `rev-parse --show-toplevel` answers, and this checkout really — because
 * `inspectCheckout` reads the workspace Cargo.toml off disk, so a made-up root
 * would fail on that rather than on what is being asserted.
 */
const CHECKOUT = new URL('../../../..', import.meta.url).pathname.replace(/\/$/, '')

/**
 * The name a staged object actually has, read rather than restated.
 *
 * `runner:build` composes it from the workspace version, so a literal here is a
 * second copy of a number the repository bumps on every release — and the copy
 * only fails on the merge commit, where the version is main's rather than the
 * branch's. That is exactly the failure that is invisible locally.
 */
const STAGED_ARCHIVE = `boxlite-runner-v${readWorkspaceVersion({ from: CHECKOUT })}-${REF}-linux-amd64.tar.gz`
const ok = (stdout = ''): CommandResult => ({ ok: true, status: 0, stdout, stderr: '' })
const failed = (stderr: string): CommandResult => ({ ok: false, status: 1, stdout: '', stderr })

/** A clean checkout, an existing empty bucket, and a build that produces both files. */
const happy = (calls: string[][] = [], overrides: Record<string, CommandResult> = {}): RunCommand => {
  return (file, args) => {
    calls.push([file, ...args])
    const asked = args.join(' ')
    for (const [needle, answer] of Object.entries(overrides)) if (asked.includes(needle)) return answer
    if (file === 'git' && asked.includes('rev-parse --show-toplevel')) return ok(CHECKOUT)
    if (file === 'git' && asked.includes('rev-parse HEAD')) return ok(REF)
    if (file === 'git' && asked.includes('status --porcelain')) return ok('')
    if (file === 'git' && asked.includes('submodule status')) return ok(' abc123 src/vendor (v1)')
    if (asked.includes('get-caller-identity')) return ok('123456789012')
    if (asked.includes('head-bucket')) return ok('')
    if (asked.includes('list-objects-v2')) return ok('None')
    return ok('')
  }
}

const drive = (run: RunCommand, argv = ['--stage', 'dev'], log: string[] = []) =>
  buildRunner({
    argv,
    environment: { MSTAGE_CONFIG: EXAMPLE },
    cwd: new URL('../..', import.meta.url).pathname,
    log: (line) => log.push(line),
    checkLogin: async () => 0,
    resolveHomeWith: (async () => ({
      identity: { home: 'aws', childEnvironment: async () => ({ env: {}, expiresAt: null }) },
      backend: {},
    })) as never,
    run,
    makeWorkDirectory: () => '/tmp/work',
    removeWorkDirectory: () => {},
    fileExists: () => true,
  })

test('the destination is proved reachable before anything is compiled', async () => {
  // Compiling libkrun takes minutes; discovering a missing bucket or an expired
  // session at the end of them wastes all of them.
  const calls: string[][] = []
  assert.equal(await drive(happy(calls)), 0)
  const order = calls.map((call) => call.join(' '))
  const bucket = order.findIndex((line) => line.includes('head-bucket'))
  const built = order.findIndex((line) => line.startsWith('docker build'))
  assert.ok(bucket !== -1 && built !== -1)
  assert.ok(bucket < built, 'the bucket was looked up after the build')
})

test('the object is named for the commit and the workspace version, and both are stamped in', async () => {
  // The name is what `stack/runner-binary.ts` resolves in build mode, and the
  // identity is what a host reports on its health route — an upgrade that could
  // not tell two builds of one checkout apart would skip every dev deploy after
  // the first.
  const calls: string[][] = []
  await drive(happy(calls))
  const build = calls.find((call) => call[1] === 'build')?.join(' ') as string
  assert.match(build, /--build-arg BUILD_REF=a{40}/)
  assert.match(build, /--build-arg VERSION=\d+\.\d+\.\d+/)
  assert.match(build, new RegExp(`--build-arg VERSION_IDENTITY=\\d+\\.\\d+\\.\\d+\\+${REF}`))

  const uploads = calls.filter((call) => call.includes('put-object'))
  assert.equal(uploads.length, 2, 'the tarball and its manifest')
  for (const upload of uploads) {
    assert.match(upload.join(' '), new RegExp(`--key runner/${REF}/boxlite-runner-v\\d+\\.\\d+\\.\\d+-${REF}-linux-amd64\\.tar\\.gz`))
  }
})

test('the Dockerfile is addressed from the checkout root, not from wherever this ran', async () => {
  /*
   * Docker resolves a relative `--file` against its client's own directory,
   * which is not the build context and not the repository root: this tool finds
   * its config by walking up, so it runs from `apps/infra` or below and never
   * from the root. A relative path there fails with `unable to prepare context:
   * unable to evaluate symlinks in Dockerfile path`, which reads as a broken
   * checkout rather than as a wrong cwd — and `RunCommand` has no `cwd` to pass,
   * deliberately, because every other call here is already anchored with
   * `git -C` or an absolute name.
   */
  const calls: string[][] = []
  await drive(happy(calls))
  const build = calls.find((call) => call[1] === 'build') as string[]
  const file = build[build.indexOf('--file') + 1] as string
  assert.ok(isAbsolute(file), `docker was handed a relative Dockerfile: ${file}`)
  assert.equal(file, `${CHECKOUT}/apps/runner/packaging/dev-artifact.Dockerfile`)
  // The context is that same root, or the two disagree about which checkout is
  // being built — and the Dockerfile copies Cargo.toml, src/ and sdks/, none of
  // which exist under the directory `mstage.config.json` lives in.
  assert.equal(build[build.length - 1], CHECKOUT)
})

test('a key is written once, so changed bytes need a new commit', async () => {
  // Everything downstream treats version+commit as an identity and looks at no
  // content. A second publication would leave installed hosts on the old bytes
  // while new hosts got the new ones, under one reported version.
  const calls: string[][] = []
  await drive(happy(calls))
  for (const upload of calls.filter((call) => call.includes('put-object'))) {
    const flag = upload.indexOf('--if-none-match')
    assert.notEqual(flag, -1, 'S3 was allowed to overwrite an existing identity')
    assert.equal(upload[flag + 1], '*')
  }
})

test('a commit already published is a no-op, because rerunning is normal here', async () => {
  const archive = /boxlite-runner-v\d+\.\d+\.\d+-a{40}-linux-amd64\.tar\.gz/
  const log: string[] = []
  const calls: string[][] = []
  const listed = (file: string, args: string[]): CommandResult => {
    const asked = args.join(' ')
    if (asked.includes('list-objects-v2')) {
      // Both objects, as the API would name them.
      return ok(`runner/${REF}/${STAGED_ARCHIVE} runner/${REF}/${STAGED_ARCHIVE}.sha256`)
    }
    return happy(calls)(file, args)
  }
  assert.equal(await drive(listed, ['--stage', 'dev'], log), 0)
  assert.ok(!calls.some((call) => call[1] === 'build'), 'it rebuilt an artifact that was already there')
  assert.ok(log.some((line) => line.includes('already published')))
  assert.ok(log.some((line) => archive.test(line) || line.includes('RUNNER_ARTIFACT_REF')))
})

test('a half-published commit is reported rather than completed', async () => {
  // A rebuild is not byte-identical — gzip alone stamps an mtime — so writing
  // the missing manifest would describe bytes that are not the ones stored, and
  // every host would then fail its digest check.
  const partial = (file: string, args: string[]): CommandResult =>
    args.join(' ').includes('list-objects-v2')
      ? ok(`runner/${REF}/${STAGED_ARCHIVE}`)
      : happy()(file, args)
  await assert.rejects(
    () => drive(partial),
    (error: Error) => {
      assert.ok(error instanceof RunnerBuildError)
      assert.match(error.message, /partially published/)
      assert.match(error.message, /Delete the objects under runner\/a{40}\/ and rerun/)
      return true
    },
  )
})

test('an unclean checkout is refused, submodules included', () => {
  // A commit-keyed object holding uncommitted work would claim bytes that commit
  // does not produce, and nothing downstream could tell.
  const run = (answers: Record<string, CommandResult>): RunCommand => happy([], answers)
  assert.throws(
    () => inspectCheckout({ root: '/repo', run: run({ 'status --porcelain': ok(' M src/main.rs') }) }),
    /uncommitted changes/,
  )
  assert.throws(
    () => inspectCheckout({ root: '/repo', run: run({ 'submodule status': ok('-abc123 src/vendor') }) }),
    /these submodules are not initialised: src\/vendor/,
  )
  assert.throws(
    () => inspectCheckout({ root: '/repo', run: run({ 'submodule status': ok('+abc123 src/vendor') }) }),
    /these submodules do not match the commit: src\/vendor/,
  )
  assert.throws(
    () => inspectCheckout({ root: '/repo', run: run({ 'rev-parse HEAD': ok('abc') }) }),
    /git returned an invalid commit "abc"/,
  )
})

test('a GCP stage stages into Cloud Storage, under the same key and written once', async () => {
  /*
   * The other half of one rule. `stack/runner-binary.ts` composes
   * `runner/<commit>/<name>` for the deploy on both clouds, so this uploads to
   * exactly that — and refuses to overwrite, because everything downstream
   * treats version+commit as an identity and looks at no content.
   */
  const calls: string[][] = []
  const log: string[] = []
  const run: RunCommand = (file, args) => {
    calls.push([file, ...args])
    const asked = args.join(' ')
    if (file === 'git' && asked.includes('rev-parse --show-toplevel')) return ok(CHECKOUT)
    if (file === 'git' && asked.includes('rev-parse HEAD')) return ok(REF)
    if (file === 'git' && asked.includes('status --porcelain')) return ok('')
    if (file === 'git' && asked.includes('submodule status')) return ok(' abc123 src/vendor (v1)')
    if (file === 'sha256sum' && args[0]?.endsWith(CODEX_ARTIFACT.name)) return ok(codex.archiveSha256)
    if (file === 'sha256sum' && args[0]?.endsWith(OPEN_CODE_ARTIFACT.name)) return ok(openCode.archiveSha256)
    const tool = guestTools.find(({ artifact }) => args[0]?.endsWith(artifact.name))
    if (file === 'sha256sum' && tool) return ok(tool.manifest.archiveSha256)
    // An empty prefix is an error with a message, not an empty listing.
    if (asked.includes('storage ls')) return failed('matched no objects')
    return ok('')
  }
  const code = await buildRunner({
    argv: ['--stage', 'dev2'],
    environment: { MSTAGE_CONFIG: EXAMPLE },
    cwd: new URL('../..', import.meta.url).pathname,
    log: (line) => log.push(line),
    checkLogin: async () => 0,
    resolveHomeWith: (async () => ({
      identity: { home: 'gcp', childEnvironment: async () => ({ env: {}, expiresAt: null }) },
      backend: {},
    })) as never,
    run,
    makeWorkDirectory: () => '/tmp/work',
    removeWorkDirectory: () => {},
    fileExists: () => true,
  })
  assert.equal(code, 0)

  const bucket = 'boxlite-app-dev2-artifacts-your-gcp-project-id'
  const uploads = calls.filter(([file, , verb]) => file === 'gcloud' && verb === 'cp')
  assert.equal(uploads.length, 4 + guestTools.length)
  for (const artifact of [OPEN_CODE_ARTIFACT, CODEX_ARTIFACT, ...guestTools.map(tool => tool.artifact)]) {
    assert.ok(uploads.some(upload => upload.includes(`gs://${bucket}/${artifact.prefix}/${artifact.name}`)))
  }
  const binaries = uploads.filter(upload => upload.some(arg => arg.startsWith(`gs://${bucket}/runner/${REF}/`)))
  assert.equal(binaries.length, 2, 'the tarball and its manifest are both staged')
  for (const upload of uploads) {
    assert.ok(upload.includes('--if-generation-match=0'), 'a second publication under one key must be refused')
  }
  assert.ok(
    calls.some(([file, ...rest]) => file === 'gcloud' && rest.join(' ') === `storage buckets describe gs://${bucket}`),
    'the bucket is proved to exist before libkrun is compiled',
  )
  assert.ok(log.some((line) => line.includes(`gs://${bucket}/runner/${REF}/`)))
})

test('a build that produced nothing is named, rather than uploading an absent file', async () => {
  await assert.rejects(
    () =>
      buildRunner({
        argv: ['--stage', 'dev'],
        environment: { MSTAGE_CONFIG: EXAMPLE },
        cwd: new URL('../..', import.meta.url).pathname,
        log: () => {},
        checkLogin: async () => 0,
        resolveHomeWith: (async () => ({
          identity: { home: 'aws', childEnvironment: async () => ({ env: {}, expiresAt: null }) },
          backend: {},
        })) as never,
        run: happy(),
        makeWorkDirectory: () => '/tmp/work',
        removeWorkDirectory: () => {},
        fileExists: () => false,
      }),
    /the build produced no boxlite-runner-v.*and this command disagree/,
  )
})

test('a failing command stops the run with what it said', async () => {
  const denied = (file: string, args: string[]): CommandResult =>
    args.join(' ').includes('head-bucket') ? failed('An error occurred (403) when calling HeadBucket') : happy()(file, args)
  await assert.rejects(() => drive(denied), /finding the bucket boxlite-app-dev-artifacts-123456789012 failed: .*403/)
})

/*
 * `--check`: the same question the skip asks, without the build behind it.
 *
 * What an orchestrating workflow needs before it decides whether to spend a job
 * on compiling libkrun — and what it must not need is a pristine tree, since
 * asking is not staging.
 */
test('--check answers whether the commit is staged and compiles nothing', async () => {
  const calls: string[][] = []
  const log: string[] = []
  // A bucket that already holds both objects for this commit.
  const staged = happy(calls, {
    'list-objects-v2': ok(`runner/${REF}/${STAGED_ARCHIVE}\nrunner/${REF}/${STAGED_ARCHIVE}.sha256`),
  })
  assert.equal(await drive(staged, ['--stage', 'dev', '--check'], log), 0)
  assert.ok(log.includes('staged=complete'), `expected a verdict, got ${JSON.stringify(log)}`)
  assert.ok(log.some((line) => line.startsWith('address=')), 'a caller needs the prefix it would read')
  assert.ok(!calls.some((call) => call[0] === 'docker'), 'a check must not build')
  assert.ok(!calls.some((call) => call.includes('put-object')), 'and must not write')
})

test('--check asks about the commit it was given, not the one checked out', async () => {
  /*
   * What `mdeploy-all`'s plan job actually hit: it checks out the branch tip and
   * deploys the commit its `resolve` job named, and asked about HEAD it read a
   * staged binary as absent, scheduled a build, and the build job — which does
   * check out the resolved commit — finished in 69 seconds having staged
   * nothing. `mbuild verify` took `--tag` from the start; this is the same
   * question about the third artifact.
   */
  const asked = 'b'.repeat(40)
  // The archive carries the commit in its own name, so a bucket holding the
  // asked-about one holds it under that name and not the checkout's.
  const askedArchive = STAGED_ARCHIVE.replace(REF, asked)
  const calls: string[][] = []
  const log: string[] = []
  const staged = happy(calls, {
    'list-objects-v2': ok(`runner/${asked}/${askedArchive}\nrunner/${asked}/${askedArchive}.sha256`),
  })
  assert.equal(await drive(staged, ['--stage', 'dev', '--check', '--tag', asked], log), 0)
  assert.ok(log.includes('staged=complete'), `HEAD was asked about instead: ${JSON.stringify(log)}`)
  assert.ok(
    log.some((line) => line.startsWith('address=') && line.includes(asked) && !line.includes(REF)),
    `the address names the checkout rather than the commit asked about: ${JSON.stringify(log)}`,
  )
})

test('--tag is refused on a build, which stages what it compiled', async () => {
  // A read may ask about any commit; a build cannot stage bytes it did not
  // produce, and the checkout is what it produced them from.
  await assert.rejects(
    () => drive(happy(), ['--stage', 'dev', '--tag', 'b'.repeat(40)]),
    /--tag asks about a commit/,
  )
})

test('--check on a commit nothing staged says so rather than staging it', async () => {
  const calls: string[][] = []
  const log: string[] = []
  assert.equal(await drive(happy(calls), ['--stage', 'dev', '--check'], log), 0)
  assert.ok(log.includes('staged=absent'))
  assert.ok(!calls.some((call) => call[0] === 'docker'))
})

test('--check still proves the bucket, because "absent" would otherwise mean "unreachable"', async () => {
  // A caller that read `absent` from an unreachable bucket would spend the
  // build and fail on the upload at the end of it.
  const log: string[] = []
  await assert.rejects(
    () => drive(happy([], { 'head-bucket': failed('Not Found') }), ['--stage', 'dev', '--check'], log),
    RunnerBuildError,
  )
})

test('--check does not demand the clean tree a staging build does', async () => {
  // The rules that keep a staged object honest about its commit protect bytes
  // being written; a read writes none, and refusing to answer from a working
  // copy is refusing the question a person actually has.
  const log: string[] = []
  const dirty = happy([], { 'status --porcelain': ok(' M apps/runner/main.go') })
  assert.equal(await drive(dirty, ['--stage', 'dev', '--check'], log), 0)
  assert.ok(log.includes('staged=absent'))

  // And a staging build still refuses it.
  await assert.rejects(() => drive(dirty), /uncommitted changes/)
})

for (const stage of ['dev', 'prod', 'stage', 'preview']) test(`GCP ${stage} stages pinned agents independently of the commit Runner`, async (t: TestContext) => {
  const directory = mkdtempSync(join(tmpdir(), 'runner-build-opencode-'))
  t.after(() => rmSync(directory, { force: true, recursive: true }))
  const configFile = join(directory, 'stage.json')
  const config = JSON.parse(readFileSync(EXAMPLE, 'utf8'))
  config.stages = { [stage]: config.stages.dev2 }
  writeFileSync(configFile, JSON.stringify(config))

  const root = `gs://boxlite-app-${stage}-artifacts-your-gcp-project-id`
  const address = `${root}/${OPEN_CODE_ARTIFACT.prefix}/${OPEN_CODE_ARTIFACT.name}`
  const binary = `${root}/runner/${REF}/${STAGED_ARCHIVE}`
  const calls: string[][] = []
  const logs: string[] = []
  const run = ({ checksum = openCode.archiveSha256, codexChecksum = codex.archiveSha256, staged = false, checking = false, openCodeOnly = false } = {}) => buildRunner({
    argv: ['--stage', stage, ...(checking ? ['--check', '--tag', REF] : [])],
    environment: { MSTAGE_CONFIG: configFile },
    cwd: new URL('../..', import.meta.url).pathname,
    log: (line) => logs.push(line),
    checkLogin: async () => 0,
    resolveHomeWith: (async () => ({
      identity: { home: 'gcp', childEnvironment: async () => ({ env: {}, expiresAt: null }) },
      backend: {},
    })) as never,
    run: happy(calls, {
      [`storage ls ${root}/runner/${REF}/`]: ok(`${binary}\n${binary}.sha256\n`),
      [`storage ls ${root}/${OPEN_CODE_ARTIFACT.prefix}/`]: staged || openCodeOnly ? ok(address) : failed('matched no objects'),
      [`storage ls ${root}/${CODEX_ARTIFACT.prefix}/`]: staged ? ok(`${root}/${CODEX_ARTIFACT.prefix}/${CODEX_ARTIFACT.name}`) : failed('matched no objects'),
      [join(directory, CODEX_ARTIFACT.name)]: ok(`${codexChecksum}  ${CODEX_ARTIFACT.name}\n`),
      [join(directory, OPEN_CODE_ARTIFACT.name)]: ok(`${checksum}  ${OPEN_CODE_ARTIFACT.name}\n`),
      ...Object.fromEntries(guestTools.flatMap(({ manifest, artifact }) => [
        [`storage ls ${root}/${artifact.prefix}/`, staged ? ok(`${root}/${artifact.prefix}/${artifact.name}`) : failed('matched no objects')],
        [join(directory, artifact.name), ok(manifest.archiveSha256)],
      ])),
    }),
    makeWorkDirectory: () => directory,
    removeWorkDirectory: () => {},
  })

  assert.equal(await run({ checking: true }), 0)
  assert.ok(logs.includes('staged=absent'))
  assert.ok(!calls.some(([file]) => file === 'timeout' || file === 'docker'))

  calls.length = 0
  assert.equal(await run(), 0)
  assert.ok(calls.some((call) => call.includes(openCode.url)))
  assert.ok(calls.some((call) => call.includes(codex.url)))
  assert.ok(calls.some((call) => call.includes('cp') && call.includes(`${root}/${CODEX_ARTIFACT.prefix}/${CODEX_ARTIFACT.name}`)))
  assert.ok(!calls.some(([file]) => file === 'docker'))
  assert.deepEqual(calls.find(([file, , verb]) => file === 'gcloud' && verb === 'cp'), [
    'gcloud', 'storage', 'cp', join(directory, OPEN_CODE_ARTIFACT.name), address, '--if-generation-match=0',
  ])

  calls.length = 0
  await assert.rejects(() => run({ codexChecksum: '0'.repeat(64) }), /Codex archive SHA-256 mismatch/)
  assert.ok(!calls.some((call) => call.includes('cp') && call.includes(join(directory, CODEX_ARTIFACT.name))))
  calls.length = 0
  await assert.rejects(() => run({ checksum: '0'.repeat(64) }), /OpenCode archive SHA-256 mismatch/)
  assert.ok(!calls.some((call) => call.includes('cp')))

  calls.length = 0
  assert.equal(await run({ openCodeOnly: true }), 0)
  assert.ok(!calls.some(call => call.includes(openCode.url) || call[0] === 'docker'))
  assert.ok(calls.some(call => call.includes(codex.url)))
  calls.length = 0
  assert.equal(await run({ staged: true, checking: true }), 0)
  assert.ok(logs.includes('staged=complete'))
  await assert.rejects(() => run({ staged: true, checking: true, codexChecksum: '0'.repeat(64) }), /Codex archive SHA-256 mismatch/)
  assert.ok(!calls.some(([file]) => file === 'timeout' || file === 'docker'))
})
