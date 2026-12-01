import assert from 'node:assert/strict'
import { execFileSync } from 'node:child_process'
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import test from 'node:test'
import { releaseSupportsProxy, verifyGcpReleaseArtifacts } from '../src/gcp-release-artifacts.ts'
import { spawnWith, type RunCommand } from '../src/upgrade-runners.ts'
import type { ResolvedRunnerBinary } from '../stack/runner-binary.ts'

const apiCommit = 'a'.repeat(40)
const runnerCommit = 'b'.repeat(40)
const apiDigest = `sha256:${'c'.repeat(64)}`
const runnerDigest = 'd'.repeat(64)
const registry = 'us-east5-docker.pkg.dev/fixture/deploy/api'
const runner: ResolvedRunnerBinary = {
  source: 'release',
  identity: '1.2.3',
  version: '1.2.3',
  tarballName: 'runner.tar.gz',
  tarballUrl: 'https://fixture.example/runner.tar.gz',
  checksumUrl: 'https://fixture.example/runner.tar.gz.sha256',
  transport: 'https',
}

test('release compatibility reads both tracked markers from the deployment configuration directory', (t) => {
  const cwd = mkdtempSync(join(tmpdir(), 'mdeploy-artifacts-'))
  t.after(() => rmSync(cwd, { recursive: true, force: true }))
  const env = Object.fromEntries(Object.entries(process.env).filter(([key]) => !key.startsWith('GIT_')))
  const git = (...args: string[]) => execFileSync('git', args, { cwd, env, encoding: 'utf8' }).trim()
  git('init', '--quiet', '--template=')
  for (const artifact of ['api', 'runner']) {
    const directory = join(cwd, 'apps', artifact)
    mkdirSync(directory, { recursive: true })
    writeFileSync(join(directory, 'proxy-rollout-protocol'), 'v1\n')
  }
  const configRoot = join(cwd, 'apps', 'infra')
  mkdirSync(configRoot)
  git('add', '--', 'apps')
  const tree = git('write-tree')
  const revision = git(
    '-c',
    'user.name=Fixture',
    '-c',
    'user.email=fixture@example.invalid',
    'commit-tree',
    tree,
    '-m',
    'fixture',
  )
  const run = spawnWith(env)
  assert.equal(releaseSupportsProxy(run, configRoot, revision, 'api'), true)
  assert.equal(releaseSupportsProxy(run, configRoot, revision, 'runner'), true)
})

test('a compatible API paired with an older Runner uses exact pinned legacy artifacts', () => {
  const calls: string[][] = []
  const run: RunCommand = (file, args) => {
    calls.push([file, ...args])
    let stdout = ''
    if (file === 'git' && args[2] === 'rev-parse') stdout = args.at(-1)!.startsWith('refs/') ? runnerCommit : apiCommit
    if (file === 'git' && args[2] === 'ls-tree' && args.includes(apiCommit)) stdout = 'apps/api/proxy-rollout-protocol'
    if (file === 'git' && args[2] === 'show') stdout = 'v1'
    if (file === 'gcloud') stdout = apiDigest
    if (file === 'curl') stdout = `${runnerDigest}  runner.tar.gz`
    return { ok: true, status: 0, stdout, stderr: '' }
  }
  const plan = verifyGcpReleaseArtifacts({ run, root: '/fixture', apiImage: `${registry}:${apiCommit}`, runner })
  assert.deepEqual(plan, {
    legacy: true,
    apiImage: `${registry}@${apiDigest}`,
    runner: { ...runner, digest: runnerDigest },
  })
  assert.ok(calls.some((entry) => entry.includes('refs/tags/v1.2.3^{commit}')))
  assert.ok(calls.some((entry) => entry.includes(`${apiCommit}:apps/api/proxy-rollout-protocol`)))
  assert.ok(calls.some((entry) => entry.includes(`${registry}:${apiCommit}`)))
})

test('missing commit provenance stops before reading either artifact', () => {
  const calls: string[] = []
  const run: RunCommand = (file) => {
    calls.push(file)
    return { ok: false, stdout: '', stderr: '', status: 1 }
  }
  assert.throws(
    () => verifyGcpReleaseArtifacts({ run, root: '/fixture', apiImage: `${registry}:${apiCommit}`, runner }),
    /Cannot verify the selected api source commit/,
  )
  assert.deepEqual(calls, ['git'])
})
