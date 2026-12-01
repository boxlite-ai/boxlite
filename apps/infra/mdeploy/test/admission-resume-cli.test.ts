import assert from 'node:assert/strict'
import { mkdtemp, readFile, rm, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { test } from 'node:test'
import type { DeployTarget } from '../src/deploy.ts'
import { run, type RunInput } from '../src/run.ts'

test('the admission job rejects a changed stage declaration even when its encrypted generation matches', async (t) => {
  const fixture = await mkdtemp(join(tmpdir(), 'mdeploy-admission-'))
  t.after(() => rm(fixture, { recursive: true, force: true }))
  const base = join(fixture, 'mstage.env.json')
  const declaration = join(fixture, '.mstage.config.json')
  const output = join(fixture, 'step-output')
  await writeFile(base, JSON.stringify({ app: 'boxlite-test' }))
  const writeStage = (cpu: number) =>
    writeFile(
      declaration,
      JSON.stringify({
        stages: { dev: { home: 'gcp', project: 'boxlite-test', region: 'us-east1', deploy: { api: { cpu } } } },
      }),
    )
  await writeStage(1)

  const stageValues = {
    STACK_DOMAIN: 'example.com',
    OUTBOUND_PROXY_REGISTRY_KEYS: 'projects/local/secrets/keyring/versions/1',
  }
  const versions: (string | undefined)[] = []
  const target = {
    cloud: 'gcp',
    backend: { home: 'gcp', currentVersion: async () => '501' },
    environmentGroups: () => [],
    verifyProxyRollout: async () => {},
    readProxyRelease: async () => {
      throw new Error('reached live admission checks')
    },
    run: async (request) => {
      await request.proxyRelease?.record?.({
        apiImage: 'registry.example.com/api@sha256:fixed',
        runner: 'runner-checksum',
        revision: 'closed-revision',
        fleet: 'runner-policy',
        marker: request.proxyRelease.marker,
      })
      return 0
    },
  } satisfies Omit<DeployTarget, 'backend' | 'engine'> & { backend: object }
  t.mock.method(globalThis, 'fetch', async () => Response.json({ capabilities: {} }))

  const common: Omit<RunInput, 'environment'> = {
    argv: ['--stage', 'dev'],
    cwd: fixture,
    checkLogin: async () => 0,
    targetWith: async () => target as unknown as DeployTarget,
    fetchEnv: async ({ versionId }) => {
      versions.push(versionId)
      return { values: stageValues, source: 'fixture' }
    },
    log: () => {},
  }
  const environment = {
    MSTAGE_ENV_CONFIG: base,
    MSTAGE_CONFIG: declaration,
    GITHUB_REPOSITORY_ID: '101',
    GITHUB_RUN_ID: '201',
    GITHUB_RUN_ATTEMPT: '1',
    GITHUB_OUTPUT: output,
  }
  assert.equal(await run({ ...common, environment: { ...environment, BOXLITE_PROXY_ADMISSION_PHASE: 'deploy' } }), 0)
  const handoff = (await readFile(output, 'utf8')).trim().slice('proxy_admission='.length)
  const resume = () =>
    run({
      ...common,
      environment: {
        ...environment,
        BOXLITE_PROXY_ADMISSION_PHASE: 'resume',
        BOXLITE_PROXY_ADMISSION_HANDOFF: handoff,
      },
    })
  await assert.rejects(resume(), /reached live admission checks/)
  assert.deepEqual(versions, ['501', '501'])

  await writeStage(2)
  await assert.rejects(resume(), /Stage declaration changed; start a new release/)
  assert.deepEqual(versions, ['501', '501'], 'admission must reject drift before reading the pinned environment')
})
