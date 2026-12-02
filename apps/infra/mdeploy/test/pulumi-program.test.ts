/*
 * The plain Pulumi entrypoint must install every provider namespace before it
 * imports the shared stack. A missing namespace otherwise surfaces only when a
 * real apply reaches that provider, after earlier resources may already exist.
 */

import assert from 'node:assert/strict'
import { copyFileSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import test from 'node:test'
import type { TestContext } from 'node:test'
import { gcpProgram, installGlobals, type PulumiModules } from '../pulumi/program.ts'
import { pulumiDeploy, type PulumiDeployInput } from '../src/pulumi.ts'

const stubModules = (isDryRun: () => boolean): PulumiModules => ({
  pulumi: {
    interpolate: Symbol('interpolate'),
    output: Symbol('output'),
    jsonStringify: Symbol('jsonStringify'),
    all: Symbol('all'),
    secret: Symbol('secret'),
    runtime: { isDryRun },
  },
  gcp: {},
  random: {},
  cloudflare: {},
  command: {},
  kubernetes: { core: {}, apps: {}, policy: {}, apiextensions: {} },
})

test('the GCP Pulumi program installs the Kubernetes provider namespace', () => {
  const modules = stubModules(() => false)
  const target: Record<string, unknown> = {}

  installGlobals({ modules, app: 'boxlite', stage: 'gcp-dev', target })

  assert.equal(target.kubernetes, modules.kubernetes)
  assert.deepEqual(target.$app, { name: 'boxlite', stage: 'gcp-dev' })
})

function fixtureStage(t: TestContext) {
  const cwd = mkdtempSync(join(tmpdir(), 'mdeploy-apply-'))
  t.after(() => rmSync(cwd, { recursive: true, force: true }))
  copyFileSync(new URL('../../.mstage.config.example.json', import.meta.url), join(cwd, '.mstage.config.json'))
  writeFileSync(join(cwd, 'Cargo.toml'), 'version = "1.2.3"\n')
  const catalog = JSON.parse(readFileSync(new URL('../../mstage.env.json', import.meta.url), 'utf8'))
  writeFileSync(
    join(cwd, 'mstage.env.json'),
    JSON.stringify({
      ...catalog,
      env: { selectGroup: { deploy: [], api: ['OIDC_CLIENT_ID'], proxy: [], 'otel-collector': [], runner: [] } },
    }),
  )
  const environment = {
    BOXLITE_IMAGE_TAG: 'a'.repeat(40),
    STACK_DOMAIN: 'dev.example.com',
    PROXY_DOMAIN: 'box.dev.example.com',
    CLOUDFLARE_ZONE_ID: 'zone',
    OIDC_ISSUER_BASE_URL: 'https://auth.dev.example.com',
    OIDC_CLIENT_ID: 'client',
    ADMIN_API_KEY: 'fixture-admin',
    DEFAULT_REGION_ID: 'dev-region',
  }
  return { cwd, environment }
}

test('the inline Pulumi program rechecks admission before Apply resources and skips it in Preview', async (t) => {
  const { cwd, environment } = fixtureStage(t)
  const calls: string[] = []
  let dryRun = true
  const run = gcpProgram({
    app: 'boxlite-app',
    stage: 'dev2',
    region: 'us-east5',
    project: 'fixture-project',
    cwd,
    environment,
    proxyReleaseMarker: 'r101-201-501-1-closed',
    prepareRelease: async ({ apiImage, runner, preview }) => {
      assert.equal(preview, dryRun)
      assert.match(apiImage, new RegExp(`${environment.BOXLITE_IMAGE_TAG}$`))
      calls.push('artifacts')
      return { apiImage, runner: { ...runner, digest: 'a'.repeat(64) } }
    },
    beforeApply: async () => {
      calls.push('verify')
    },
    loadModules: async () => stubModules(() => dryRun),
    deployStackWith: ({ inputs }) => {
      assert.equal(inputs.runnerBinary.digest, 'a'.repeat(64))
      calls.push('resources')
      return {
        proxyRevision: 'revision-1',
        proxyFleet: '[["policy-1","policy-revision",["Runner"]]]',
      } as unknown as ReturnType<typeof import('../stack/index.ts').deployStack>
    },
  })
  await run()
  assert.deepEqual(calls, ['artifacts', 'resources'])
  calls.length = 0
  dryRun = false
  const outputs = await run()
  assert.deepEqual(calls, ['artifacts', 'verify', 'resources'])
  const release = outputs.proxyRelease as {
    marker: string
    apiImage: string
    runner: string
    revision: string
    fleet: string
  }
  assert.equal(release.marker, 'r101-201-501-1-closed')
  assert.ok(release.apiImage.endsWith(environment.BOXLITE_IMAGE_TAG))
  assert.equal(JSON.parse(release.runner)[1], 'a'.repeat(64))
  assert.equal(release.revision, 'revision-1')
  assert.deepEqual(JSON.parse(release.fleet), [['policy-1', 'policy-revision', ['Runner']]])
})

test('GCP deployment gates a legacy Runner on the closed API under Apply, with read-only Preview', async (t) => {
  const { cwd, environment } = fixtureStage(t)
  const stoppedRunnerSlots = new Set(['Runner-runner-2'])
  const payload = { held: true, legacy: true }
  const checksum = 'c'.repeat(64)
  const scenarios = [
    {
      name: 'legacy Apply transfers the exact hold',
      preview: false,
      unsettled: false,
      effects: ['artifacts', 'readiness', 'retirement', 'power', 'readiness', 'runners', 'hold', 'resources'],
    },
    {
      name: 'retained ownership blocks the switch',
      preview: false,
      unsettled: true,
      effects: ['artifacts', 'readiness'],
    },
    {
      name: 'legacy Preview leaves the stage unchanged',
      preview: true,
      unsettled: false,
      effects: ['artifacts', 'resources'],
    },
  ]
  for (const { name, preview, unsettled, effects } of scenarios) {
    await t.test(name, async (t) => {
      const observed: string[] = []
      const logs: string[] = []
      let ownsApply = false
      const holdIds = preview ? {} : { 'runner-2': 'secondary' }
      t.mock.method(globalThis, 'fetch', async (url: string, options?: RequestInit) => {
        assert.ok(ownsApply, 'stage API access must happen inside the engine Apply')
        const { pathname, searchParams } = new URL(url)
        assert.equal(new Headers(options?.headers).get('authorization'), `Bearer ${environment.ADMIN_API_KEY}`)
        if (pathname.endsWith('/proxy-downgrade-readiness')) {
          observed.push('readiness')
          return new Response(null, {
            status: unsettled ? 409 : 204,
            headers: { 'x-boxlite-proxy-downgrade-contract': 'v1' },
          })
        }
        if (pathname.endsWith('/proxy-rollout-hold')) {
          observed.push('hold')
          assert.equal(pathname, '/api/admin/runners/secondary/proxy-rollout-hold')
          assert.equal(options?.method, 'PATCH')
          assert.deepEqual(JSON.parse(String(options?.body)), payload)
          return Response.json({ changed: true })
        }
        observed.push('runners')
        assert.equal(pathname, '/api/admin/runners')
        assert.equal(searchParams.get('regionId'), 'dev-region')
        return Response.json([{ id: 'secondary', name: 'runner-2', unschedulable: false }])
      })
      const input: PulumiDeployInput = {
        intent: preview ? 'diff' : 'deploy',
        config: { root: cwd },
        scope: {
          app: 'boxlite-app',
          stage: 'dev2',
          region: 'us-east5',
          project: 'fixture-project',
          zone: null,
        } as PulumiDeployInput['scope'],
        identity: { assertUsableFor: async () => {}, childEnvironment: async () => ({ env: {}, expiresAt: null }) },
        state: { bucket: 'fixture-state' },
        stageEnvironment: {
          ...environment,
          DEFAULT_REGION_ID: ' dev-region ',
          RUNNERS: '2',
          PULUMI_CONFIG_PASSPHRASE: 'fixture',
          OUTBOUND_PROXY_REGISTRY_KEYS: 'fixture-keyring',
          OUTBOUND_PROXY_REGISTRY_ENABLED: 'false',
        },
        stoppedRunnerSlots,
        legacyRollbackRequested: true,
        log: (line) => logs.push(line),
        lookupAuthorizations: () => ({ ok: true, held: [] }),
        verifyArtifactsWith: ({ apiImage, runner }) => {
          observed.push('artifacts')
          return { apiImage, runner: { ...runner, digest: checksum }, legacy: true }
        },
        runWith: (file, args) => {
          assert.equal(file, 'gcloud')
          assert.deepEqual(args.slice(0, 3), ['compute', 'instances', 'list'])
          assert.ok(ownsApply)
          observed.push('power')
          return {
            ok: true,
            status: 0,
            stderr: '',
            stdout: JSON.stringify([{ name: 'boxlite-app-dev2-runner-2', status: 'TERMINATED' }]),
          }
        },
        verifyRolloutWith: async ({ apiOnly }) => {
          assert.ok(ownsApply && apiOnly)
          observed.push('retirement')
          return { runners: [], deployment: 'retired' }
        },
        programWith: (program) =>
          gcpProgram({
            ...program,
            loadModules: async () => stubModules(() => preview),
            prepareRelease: async (selection) => {
              const verified = await program.prepareRelease!(selection)
              assert.deepEqual(verified.legacyHoldIds, holdIds)
              return verified
            },
            deployStackWith: ({ inputs }) => {
              assert.equal(inputs.runnerBinary.digest, checksum)
              observed.push('resources')
              return {} as ReturnType<typeof import('../stack/index.ts').deployStack>
            },
          }),
        createStackWith: async ({ program }) => ({
          setAllConfig: async () => {},
          up: async () => {
            ownsApply = true
            try {
              await program()
            } finally {
              ownsApply = false
            }
          },
          preview: program,
          destroy: async () => {},
          refresh: async () => {},
        }),
      }
      assert.equal(await pulumiDeploy(input), unsettled ? 1 : 0, logs.join('\n'))
      assert.deepEqual(observed, effects)
      if (unsettled) assert.match(logs.join('\n'), /settled V2 ownership \(HTTP 409\)/)
    })
  }
})
