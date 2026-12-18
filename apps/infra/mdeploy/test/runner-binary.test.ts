/*
 * Which binary a deploy installs, and what it refuses to guess.
 *
 * The version is the checkout's, so most of what is worth pinning here is the
 * refusals: a resolver that answered *something* for a malformed selector would
 * compose an address nothing published, and the failure would land on a host's
 * first boot — and a host never gets a boot script other than the one it was created with.
 */

import assert from 'node:assert/strict'
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import test from 'node:test'
import {
  RunnerBinaryError,
  artifactFetchCommand,
  pinRunnerArchive,
  readWorkspaceVersion,
  resolveRunnerBinary,
  runnerArtifactFor,
  selectRunnerBinary,
  verifyAgainstManifest,
} from '../stack/runner-binary.ts'

const REF = 'b'.repeat(40)
const BUCKET = 'boxlite-app-dev-artifacts-123456789012'

const GCS_BUCKET = 'boxlite-app-dev-artifacts-your-first-project'

const readVersion = () => '0.10.0'
const staged = (bucket: string | null, cloud: 'aws' | 'gcp' = 'aws') => (bucket ? { cloud, bucket } : null)
const resolve = (environment: NodeJS.ProcessEnv, bucket: string | null = null, cloud: 'aws' | 'gcp' = 'aws') =>
  resolveRunnerBinary({ environment, configRoot: '/repo/apps/infra', staging: staged(bucket, cloud), readVersion })

test('the version is the checkout’s, and VERSION names a different published release', () => {
  // The incumbent path's own rule: the workspace version is what every published
  // asset is published under, and VERSION selects a different one. Nothing about
  // it is a stage's setting — a store value would pin a fleet to whatever was
  // current the day someone seeded it.
  assert.deepEqual(selectRunnerBinary({ environment: {}, workspaceVersion: '0.10.0' }), {
    kind: 'release',
    version: '0.10.0',
  })
  assert.deepEqual(selectRunnerBinary({ environment: { VERSION: '0.9.5' }, workspaceVersion: '0.10.0' }), {
    kind: 'release',
    version: '0.9.5',
  })
  assert.deepEqual(selectRunnerBinary({ environment: { VERSION: 'v0.9.5' }, workspaceVersion: '0.10.0' }), {
    kind: 'release',
    version: '0.9.5',
  })
})

test('RUNNER_VERSION is not read, because a stage does not choose the commit’s version', () => {
  // It was a store key for exactly one commit's worth of history. On the
  // incumbent path it is the out-of-band override `runner/update.ts` reads when
  // a person rolls the fleet by hand, and a deploy has never read it.
  const resolved = resolve({ RUNNER_VERSION: '0.1.0' })
  assert.equal(resolved.version, '0.10.0', 'the checkout answered, not the environment')
})

test('a version that is not a stable release names which side was wrong', () => {
  // The distinction matters to whoever has to fix it: an operator edits VERSION,
  // a release engineer edits Cargo.toml.
  assert.throws(
    () => selectRunnerBinary({ environment: { VERSION: '0.10.0-rc.1' }, workspaceVersion: '0.10.0' }),
    /VERSION must be a stable semantic version/,
  )
  assert.throws(
    () => selectRunnerBinary({ environment: {}, workspaceVersion: '0.10.0-alpha' }),
    /the workspace version "0.10.0-alpha" is not a stable semantic version/,
  )
})

test('workspace lookup skips a non-directory but surfaces an unreadable manifest before its parent', t => {
  const root = mkdtempSync(join(tmpdir(), 'mdeploy-workspace-'))
  t.after(() => rmSync(root, { recursive: true, force: true }))
  writeFileSync(join(root, 'Cargo.toml'), "[workspace.package]\nversion = '2.3.4'\n")
  const file = join(root, 'config-file')
  writeFileSync(file, '')
  assert.equal(readWorkspaceVersion({ from: file }), '2.3.4')

  const nested = join(root, 'nested')
  const manifest = join(nested, 'Cargo.toml')
  mkdirSync(manifest, { recursive: true })
  assert.throws(() => readWorkspaceVersion({ from: nested }), error =>
    error instanceof RunnerBinaryError && error.message.includes(`could not read workspace Cargo.toml at ${manifest}`))
})

test('the workspace version is read from the Cargo.toml above the config', () => {
  // Found by walking up from where `mdeploy.config.json` was, not from where
  // this package happens to be installed.
  const root = mkdtempSync(join(tmpdir(), 'mdeploy-workspace-'))
  writeFileSync(join(root, 'Cargo.toml'), '[workspace.package]\nversion = "1.2.3"\nedition = "2021"\n')
  assert.equal(readWorkspaceVersion({ from: root }), '1.2.3')
  assert.equal(readWorkspaceVersion({ from: join(root, 'apps', 'infra') }), '1.2.3', 'walks up')
})

test('dev resolves an explicit Runner release before reading the checkout', t => {
  const root = mkdtempSync(join(tmpdir(), 'mdeploy-release-'))
  t.after(() => rmSync(root, { recursive: true, force: true }))
  writeFileSync(join(root, 'Cargo.toml'), "[workspace.package]\nversion = '0.16.3'\n")
  const runner = { manifest: 'sha256:' + '1'.repeat(64), archive: 'sha256:' + '2'.repeat(64) }
  const environment = {
    VERSION: 'v0.16.3',
    BOXLITE_RELEASE_DIGESTS: JSON.stringify({ tag: 'v0.16.3', sha: REF, runner }),
  }
  const resolveRelease = () => resolveRunnerBinary({ configRoot: root, environment })
  assert.deepEqual(resolveRelease().release, { tag: 'v0.16.3', pins: { sha: REF, ...runner } })
  rmSync(join(root, 'Cargo.toml'))
  assert.equal(resolveRelease().identity, '0.16.3')
  assert.throws(() => resolveRunnerBinary({ configRoot: root, environment: { VERSION: 'latest' } }), /VERSION must be a stable/)
})

test('Runner defaults to the TOML workspace package version', t => {
  const root = mkdtempSync(join(tmpdir(), 'mdeploy-workspace-'))
  t.after(() => rmSync(root, { recursive: true, force: true }))
  const manifest = join(root, 'Cargo.toml')
  const resolveDefault = () => resolveRunnerBinary({ configRoot: root, environment: {} })
  for (const entry of ["version = '0.16.3'", 'version="0.16.3"']) {
    writeFileSync(manifest, `[workspace.metadata.tool]\nversion = "9.9.9"\n[workspace.package]\n${entry}\n`)
    assert.equal(resolveDefault().identity, '0.16.3')
  }
  for (const entry of ['[workspace.metadata]\nversion = "9.9.9"', '[workspace.package]\nversion = 1', '[workspace.package']) {
    writeFileSync(manifest, entry)
    assert.throws(resolveDefault, RunnerBinaryError)
  }
})

test('a checkout with no workspace version says so, and says what to set instead', () => {
  const root = mkdtempSync(join(tmpdir(), 'mdeploy-bare-'))
  assert.throws(
    () => readWorkspaceVersion({ from: join(root, 'apps', 'infra') }),
    /could not find a workspace Cargo\.toml above .*Set VERSION to name a published release explicitly/s,
  )
})

test('a release resolves to the assets the publisher actually uploads', () => {
  // The names are the release workflow's, not this module's choice: a deploy
  // that composed a different one would resolve an address nothing published.
  const { tarballName, tarballUrl, checksumUrl, transport } = runnerArtifactFor({
    selector: { kind: 'release', version: '0.10.0' },
  })
  assert.equal(tarballName, 'boxlite-runner-v0.10.0-linux-amd64.tar.gz')
  assert.equal(tarballUrl, 'https://ghcr.io/v2/boxlite-ai/boxlite/runner/blobs/$RUNNER_ARCHIVE')
  assert.equal(checksumUrl, 'https://ghcr.io/v2/boxlite-ai/boxlite/runner/manifests/$RUNNER_MANIFEST')
  assert.equal(transport, 'https')
})

test('a build is addressed by the commit it was produced from, under the staging prefix', () => {
  const artifact = runnerArtifactFor({
    selector: { kind: 'build', version: '0.10.0', ref: REF },
    staging: { cloud: 'aws', bucket: BUCKET },
  })
  assert.equal(artifact.tarballName, `boxlite-runner-v0.10.0-${REF}-linux-amd64.tar.gz`)
  assert.equal(artifact.tarballUrl, `s3://${BUCKET}/runner/${REF}/${artifact.tarballName}`)
  assert.equal(artifact.checksumUrl, `${artifact.tarballUrl}.sha256`)
  assert.equal(artifact.transport, 's3')
})

test('release is what an unconfigured deploy installs, and a build is opt-in', () => {
  // A rule derived from the stage would silently change which binary a plain
  // deploy puts onto a state-holding host.
  assert.equal(resolve({}).source, 'release')
  assert.throws(() => resolve({ RUNNER_ARTIFACT_SOURCE: 'staging' }), /must be "release" or "build"/)
})

test('a build with no commit, or an abbreviated one, is refused rather than composed', () => {
  // An abbreviation addresses a different object even when it names the same
  // commit, so it is refused rather than expanded.
  assert.throws(() => resolve({ BOXLITE_ARTIFACT_SOURCE: 'build' }, BUCKET), /set BOXLITE_ARTIFACT_REF to a full git commit sha/)
  assert.throws(
    () => resolve({ RUNNER_ARTIFACT_SOURCE: 'build', RUNNER_ARTIFACT_REF: REF.slice(0, 7) }, BUCKET),
    /set RUNNER_ARTIFACT_REF to a full git commit sha/,
  )
  // The component key wins over the global, and the failure names whichever one
  // was actually set — an operator edits the variable they touched.
  assert.throws(
    () => resolve({ BOXLITE_ARTIFACT_SOURCE: 'build', RUNNER_ARTIFACT_REF: 'nope' }, BUCKET),
    /set RUNNER_ARTIFACT_REF to/,
  )
})

test('the same commit is staged under one key on either cloud, read by that cloud’s CLI', () => {
  /*
   * One key, two schemes. `runner:build` composes the destination from the same
   * rule, so a stage that moved clouds would otherwise stage under one name and
   * read under another — and the host would 404 at first boot, permanently,
   * because a host never gets a boot script other than the one it was created with.
   */
  const google = runnerArtifactFor({
    selector: { kind: 'build', version: '0.10.0', ref: REF },
    staging: { cloud: 'gcp', bucket: GCS_BUCKET },
  })
  assert.equal(google.tarballUrl, `gs://${GCS_BUCKET}/runner/${REF}/${google.tarballName}`)
  assert.equal(google.checksumUrl, `${google.tarballUrl}.sha256`)
  assert.equal(google.transport, 'gcs')

  const amazon = runnerArtifactFor({
    selector: { kind: 'build', version: '0.10.0', ref: REF },
    staging: { cloud: 'aws', bucket: BUCKET },
  })
  assert.equal(
    amazon.tarballUrl.replace(`s3://${BUCKET}`, ''),
    google.tarballUrl.replace(`gs://${GCS_BUCKET}`, ''),
    'the two clouds disagree about where one commit lives',
  )
})

test('a build with nowhere staged is refused before a host is created', () => {
  // Composing an address anyway would fail on the host at first boot, from a
  // boot script that is never rewritten.
  assert.throws(
    () => resolve({ RUNNER_ARTIFACT_SOURCE: 'build', RUNNER_ARTIFACT_REF: REF }, null),
    /staged in this stage’s artifacts bucket, and this deploy was handed none/,
  )
  assert.throws(
    () => resolve({ RUNNER_ARTIFACT_SOURCE: 'build', RUNNER_ARTIFACT_REF: REF }, 'Not_A_Bucket', 'gcp'),
    /is not a valid bucket name/,
  )
})

test('a build reports the commit as build metadata, or two builds are indistinguishable', () => {
  // Without it the upgrade's "already serving the target" guard would skip every
  // dev deploy after the first, which is what makes a dev host untestable.
  const built = resolve({ RUNNER_ARTIFACT_SOURCE: 'build', RUNNER_ARTIFACT_REF: REF }, BUCKET)
  assert.equal(built.identity, `0.10.0+${REF}`)
  assert.equal(built.version, '0.10.0')
  assert.equal(built.source, 'build')
  assert.equal(resolve({}).identity, '0.10.0', 'a release is its own identity')
})

test('the fetch is bounded, and an s3 address needs the region it lives in', () => {
  // A transport that can hang forever may continue after the deploy supervising
  // it already failed, and swap a binary nobody is watching for.
  const published = artifactFetchCommand({
    artifact: { transport: 'https' },
    url: 'https://example.invalid/r.tar.gz',
    destination: '/tmp/r',
  })
  assert.match(published, /--max-time 300/)
  assert.match(published, /--proto '=https' --proto-redir '=https'/, 'no downgrade to plain http on a redirect')

  const staged = { artifact: { transport: 's3' as const }, url: 's3://b/k', destination: '/tmp/r' }
  assert.match(artifactFetchCommand({ ...staged, region: 'ap-southeast-1' }), /s3 cp --region ap-southeast-1/)
  assert.throws(() => artifactFetchCommand(staged), /needs the region that bucket lives in/)
  assert.throws(() => artifactFetchCommand({ ...staged, region: 'ap southeast 1' }), /needs the region/)

  /*
   * Google's own CLI, which the host already reads its secrets with, and which
   * authenticates as the instance rather than from a credential this script
   * would have to carry. No region: a bucket is global there, and demanding one
   * would refuse an address that is perfectly readable.
   */
  const object = artifactFetchCommand({ artifact: { transport: 'gcs' }, url: 'gs://b/k', destination: '/tmp/r' })
  assert.equal(object, 'gcloud storage cp "gs://b/k" "/tmp/r"')
})

test('the manifest is verified before the bytes are trusted', () => {
  /*
   * Ordering only. What the fragment *does* — refusing a manifest that names
   * another file, an uppercase digest, a wrong length, a mismatch — is proved
   * by running it, in `runner-payload.test.ts`.
   */
  const script = verifyAgainstManifest({
    tarballName: 'boxlite-runner-v0.10.0-linux-amd64.tar.gz',
    tarball: '$WORK/runner.tar.gz',
    manifest: '$WORK/runner.sha256',
  })
  const reads = script.indexOf('EXPECTED=$(awk')
  const hashes = script.indexOf('sha256sum')
  const compares = script.indexOf('[ "$EXPECTED" = "$ACTUAL" ]')
  assert.ok(reads !== -1 && reads < hashes && hashes < compares, 'read the manifest, hash the bytes, then compare')
})

test('RunnerBinaryError is the single failure type callers can catch', () => {
  assert.throws(() => resolve({ VERSION: 'latest' }), (error) => error instanceof RunnerBinaryError)
})

test('a release uses its pinned manifest and archive without re-resolving at host startup', () => {
  const release = resolve({ VERSION: '1.2.3' })
  const runner = { manifest: 'sha256:' + 'a'.repeat(64), archive: 'sha256:' + 'c'.repeat(64) }
  const receipt = (tag: string) => ({ ok: true, status: 0, stderr: '', stdout: JSON.stringify({ sha: REF, tag, runner }) })
  assert.throws(() => pinRunnerArchive(release, () => receipt('v1.2.4')), /Invalid release/)
  const pinned = pinRunnerArchive(release, () => receipt('v1.2.3'))
  assert.deepEqual(pinned.release?.pins, { sha: REF, ...runner })
  assert.equal(pinRunnerArchive(pinned, () => assert.fail('already pinned')), pinned)
})
