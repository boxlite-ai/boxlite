import assert from 'node:assert/strict'
import test from 'node:test'
import { execFileSync } from 'node:child_process'
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { hasRecordedBootGuard } from '../src/gcp-runner-boot.ts'
import { selectBuilds, verifyApplyVersion } from '../src/apply-builds.ts'
import { actionSteps } from './workflow-source.ts'
import { fileURLToPath } from 'node:url'
import * as commandSdk from '@pulumi/command'
import * as gcpSdk from '@pulumi/gcp'
import { loadBuildConfig } from 'mbuild/config'
import { loadConfig } from 'mstage/config'
import { resolveScope } from 'mstage/scope'
import { componentTargets, deploymentComponents, type DeployedResource } from '../src/components.ts'
import { runnerFleetFrom } from '../src/stack-env.ts'
import { verifyPreviousRollout } from '../src/gcp-runner-preflight.ts'
import { legacyFleetZoneFromState, runnerZonesFromState } from '../stack/providers/gcp/runner-zones.ts'
import { gcpRunnerProvider } from '../stack/providers/gcp/runners.ts'
import { resolveRunnerBinary } from '../stack/runner-binary.ts'
import { awsImages, gcpImages, pinApiImage } from '../stack/image.ts'
import { gcpTarget, pulumiDeploy } from '../src/pulumi.ts'
import { gcpProgram, type ProgramInput } from '../pulumi/program.ts'
import type { StackOutputs } from '../stack/index.ts'
import { awsTarget } from '../src/sst.ts'
import { run } from '../src/run.ts'
import { mockRunnerStack } from './support/gcp-runner-stack.ts'

const environment = { MSTAGE_CONFIG: fileURLToPath(new URL('../../.mstage.config.example.json', import.meta.url)) }
const cwd = fileURLToPath(new URL('../..', import.meta.url))
const config = loadConfig({ cwd, environment })
const scope = resolveScope({ options: { stage: 'dev2' }, config, environment })
const app = scope.app!
const stage = scope.stage!
const prefix = `urn:pulumi:${stage}::${app}::`
const identity = { assertUsableFor: async () => {}, childEnvironment: async () => ({ env: {}, expiresAt: null }) }

const pin = (digit: string) => 'sha256:' + digit.repeat(64)
const oldImages = { api: pin('1'), proxy: pin('2'), 'otel-collector': pin('3'), 'registry-proxy': pin('4') }
const allImages = { ...oldImages, 'secret-server': pin('5') }
const runnerPins = { manifest: pin('6'), archive: pin('7') }

class Value {
  constructor(readonly value: any) {}
  apply(fn: (input: any) => any): Value {
    return output(fn(this.value))
  }
}
const output = (input: any): Value => (input instanceof Value ? input : new Value(input))
const unwrap = (input: any): any =>
  input instanceof Value
    ? unwrap(input.value)
    : Array.isArray(input)
      ? input.map(unwrap)
      : input && typeof input === 'object'
        ? Object.fromEntries(Object.entries(input).map(([key, value]) => [key, unwrap(value)]))
        : input

/** Capture real provider constructor calls, taking resource types from the installed SDK. */
const runnerState = (count: number, build = false, runnerZones?: Map<string, string>, prior: DeployedResource[] = [], verifyBoot = false, archiveSha?: string, proxyApplyRun?: string) => {
  const resources: (DeployedResource & { name: string; options: any })[] = []
  const namespace = (sdk: object, path: string[] = []): any =>
    new Proxy(function () {}, {
      get: (_target, key) => namespace(sdk, [...path, String(key)]),
      construct: (_target, [name, args, options]) => {
        const type = path.reduce((value: any, key) => value[key], sdk).__pulumiType as string
        const resource = { name, type, urn: `${prefix}${type}::${name}`, inputs: unwrap(args), options }
        resources.push(resource)
        return {
          id: output(name),
          name: output(args.name ?? name),
          instanceId: output(String(resources.length)),
          revisionId: output('rev1'),
          revisionCreateTime: output('2026-12-12T01:02:03Z'),
          osPolicies: output(unwrap(args.osPolicies)),
          ...(name === 'SecretServerRunnerRegistry' && { stdout: output('{"gcp_iit":{"12345":"runner-uuid"}}') }),
        }
      },
    })
  Object.assign(globalThis, {
    $app: { name: app, stage },
    $util: { output, secret: output },
    $resolve: (items: any) => output(unwrap(items)),
    $jsonStringify: (input: any) => output(JSON.stringify(unwrap(input))),
    gcp: namespace(gcpSdk),
    command: namespace(commandSdk),
  })
  const values = { RUNNERS: String(count) }
  const binary = resolveRunnerBinary({
    environment: build ? { RUNNER_ARTIFACT_SOURCE: 'build', RUNNER_ARTIFACT_REF: 'a'.repeat(40) } : {},
    configRoot: config.root,
    staging: { cloud: 'gcp', bucket: 'test-artifacts' },
  })
  if (archiveSha) binary.archiveSha = archiveSha
  gcpRunnerProvider({
    project: scope.project!,
    runnerZones,
    legacyFleetZone: legacyFleetZoneFromState(app, stage, prior),
    zone: scope.zone ?? `${scope.region}-a`,
    artifactsBucket: 'test-artifacts',
    volumePrefix: 'test-volume',
    adminApiKey: 'synthetic-admin',
    regionId: 'test-region',
    dependsOn: [],
    placement: { cloud: 'gcp', serviceAccount: output('runner@example.test'), subnetwork: output('subnet') } as any,
  })({
    size: 'small',
    rootDiskGb: 100,
    nestedVirtualization: true,
    verifyBoot,
    proxyApplyRun,
    binary,
    fleet: runnerFleetFrom({ environment: values, app, stage }).map((slot) => ({ slot, token: 'synthetic-token' })),
    apiUrl: 'https://api.example.test',
    deploySecretFetch: () => ({ url: $util.output('https://fetch.example.test'), enrolledInstanceIds: $util.output(['12345']) }),
    otlpUrl: 'https://otel.example.test',
    registryProxyHost: null,
    checkpointBucket: null,
    environment: {},
    secrets: {},
  })
  return resources
}
const apiState = (): DeployedResource[] => [
  { type: (gcpSdk.cloudrunv2.Service as any).__pulumiType, urn: `${prefix}gcp:cloudrunv2/service:Service::Api` },
  {
    type: (gcpSdk.cloudrunv2.Service as any).__pulumiType,
    urn: `${prefix}gcp:cloudrunv2/service:Service::CloudAppWorker`,
  },
  {
    type: (gcpSdk.cloudrunv2.Service as any).__pulumiType,
    urn: `${prefix}gcp:cloudrunv2/service:Service::OtelCollector`,
  },
]

test('the rendered GCP Runner policy retains startup checks after key and grant removal', () => {
  const grant = 'gcp:secretmanager/secretIamMember:SecretIamMember'
  const provisioned = [{ type: grant, urn: prefix + grant + '::ApiSecretAccess-OUTBOUND_PROXY_REGISTRY_KEYS' }]
  assert.equal(hasRecordedBootGuard(provisioned), true)
  const previous = runnerState(2, true, undefined, [], hasRecordedBootGuard(provisioned))
  assert.equal(hasRecordedBootGuard(previous), true)
  assert.equal(hasRecordedBootGuard(runnerState(2, true)), false)
})

test('component selection defaults to the full graph and rejects invalid or unsupported scopes', () => {
  assert.equal(deploymentComponents({ home: 'aws' }), 'api+runner')
  for (const value of ['', 'all', 'proxy', true, []])
    assert.throws(() => deploymentComponents({ home: 'gcp', value }), /--components must/)
  for (const value of ['api', 'runner']) {
    assert.throws(() => deploymentComponents({ home: 'aws', value }), /AWS\/SST does not support/)
    for (const intent of ['remove', 'refresh'] as const)
      assert.throws(() => deploymentComponents({ home: 'gcp', value, intent }), /deploy and --diff only/)
  }
})

test('an unhandled scoped component cannot select Runner targets', () => {
  assert.throws(
    () =>
      componentTargets({
        components: 'collector' as never,
        app,
        stage,
        resources: runnerState(1),
        environment: {},
      }),
    /Unsupported deployment component: collector/,
  )
})

test('API-only updates target both the API and App worker without other services', () => {
  const targets = componentTargets({ components: 'api', app, stage, resources: apiState(), environment: {} })
  assert.deepEqual(targets, [
    `${prefix}gcp:cloudrunv2/service:Service::Api`,
    `${prefix}gcp:cloudrunv2/service:Service::CloudAppWorker`,
    `${prefix}gcp:secretmanager/secretIamMember:SecretIamMember::ApiSecretAccess-*`,
  ])
  const guarded = componentTargets({ components: 'api', app, stage, resources: apiState(), environment: { BOXLITE_APPLY_RUN: '12' } })
  assert.deepEqual(guarded, [...targets, `${prefix}command:local:Command::ActivateProxyKey*`])
})

for (const count of [1, 2])
  test(`Runner targets come from actual provider identities (${count} hosts)`, () => {
    const resources = runnerState(count)
    const targets = componentTargets({
      components: 'runner',
      app,
      stage,
      resources,
      environment: { RUNNERS: String(count) },
    })
    assert.deepEqual(
      targets.slice(0, -1),
      resources.filter((r) => r.type === 'gcp:osconfig/osPolicyAssignment:OsPolicyAssignment').map((r) => r.urn),
    )
    assert.ok(
      targets.at(-1)?.endsWith('::RunnerArtifactsRead*'),
      'the initially absent artifact grant must be targeted too',
    )
    assert.ok(targets.every((urn) => !urn.includes('compute/instance')))
  })

test('GCP proxy rollout waits for the targeted canary report before updating the fleet', () => {
  const start = Date.now()
  const resources = runnerState(2, true, undefined, [], true, 'a'.repeat(64), '123')
  const checks = resources.filter(r => r.name.startsWith('VerifyRunnerBatch-'))
  const policies = resources.filter(r => r.type === 'gcp:osconfig/osPolicyAssignment:OsPolicyAssignment')
  assert.equal(checks.length, 2)
  const ids = new Set<string>()
  for (const [index, check] of checks.entries()) {
    const policy = policies[index]
    assert.ok(policy)
    const batch = JSON.parse((check.inputs as any).stdin)
    assert.equal(batch.assignment, (policy.inputs as any).name)
    assert.equal(batch.revision, 'rev1')
    assert.ok(Date.parse(batch.started) >= start, 'a replay must reject reports predating this batch')
    assert.equal(batch.targets.length, 1)
    ids.add(batch.targets[0])
    assert.deepEqual(batch.osPolicies, (policy.inputs as any).osPolicies.map(({ id }: any) => ({ id })))
    assert.ok(check.options.dependsOn.some((d: any) => unwrap(d.id) === policy.name))
    assert.match(JSON.stringify(policy.inputs), /pending-123-a{64}/)
  }
  assert.equal(ids.size, 2)
  const [first] = checks
  assert.ok(first && policies[1])
  assert.ok(policies[1].options.dependsOn.some((d: any) => unwrap(d.id) === first.name))
})

test('proxy Apply checks existing assignment versions and held-back Runners before mutation', () => {
  const resources = runnerState(2, true, undefined, [], true, 'a'.repeat(64), '123')
  const fleet = runnerFleetFrom({ environment: { RUNNERS: '2' }, app, stage })
  const current = { baseline: true, rolloutState: 'SUCCEEDED', revisionId: 'rev1', revisionCreateTime: '2026-12-12T01:02:03Z' }
  for (const [i, resource] of resources.entries()) resource.outputs = { instanceId: String(i+1), revisionId: 'rev1' }
  const check = (version: string, change = {}, components: 'api' | 'api+runner' = 'api+runner', rollback = false) => {
    const queries: string[] = []
    const selected = resolveRunnerBinary({ environment: {}, configRoot: config.root })
    assert.ok(scope.project)
    verifyPreviousRollout({
      rollback, sleep: () => {},
      app, stage, project: scope.project, components, resources, fleet, selected: { ...selected, identity: version },
      run: (file, args) => {
        assert.equal(file, 'gcloud')
        assert.equal(args[3], 'describe')
        const assignment = args[4]
        const host = args.find(a => a.startsWith('--instance='))?.split('=')[1]
        const policy = resources.find(r => r.inputs?.name === assignment)
        assert.ok(policy?.inputs?.osPolicies)
        const place = `projects/123/locations/${policy.inputs?.location}`
        queries.push(args[2])
        const payload = host ? {
          name: `${place}/instances/${host}/osPolicyAssignments/${assignment}/report`,
          osPolicyAssignment: `${place}/osPolicyAssignments/${assignment}@rev1`,
          updateTime: '2026-12-12T02:00:00Z',
          osPolicyCompliances: policy.inputs.osPolicies.map(p => ({ osPolicyId: p.id, complianceState: 'COMPLIANT' })),
        } : current
        return { status: 0, ok: true, stdout: JSON.stringify({ ...payload, ...change }), stderr: '' }
      },
    })
    return queries
  }
  assert.throws(() => check('0.0.0'), /downgrade/)
  assert.equal(check('99.0.0').length, 2)
  for (const change of [{ baseline: false }, { revisionId: 'next' }, { reconciling: true }, { rolloutState: 'CANCELLED' }])
    assert.throws(() => check('99.0.0', change), /pending or changed/)
  assert.equal(check('0.0.0', {}, 'api').filter(q => q.endsWith('-reports')).length, 2)
  assert.throws(() => check('99.0.0', { osPolicyCompliances: [] }, 'api'), /did not report compliant/)
  for (const components of ['api', 'api+runner'] as const) {
    assert.throws(() => check('99.0.0', {}, components, true), /did not report compliant/)
    const recent = { updateTime: new Date(Date.now() + 1000).toISOString() }
    assert.equal(check('99.0.0', recent, components, true).filter(q => q.endsWith('-reports')).length, 2)
  }
})

test('build-mode policies wait directly for artifact access, then canary before fleet', () => {
  const resources = runnerState(2, true)
  const grant = resources.find((r) => r.name === 'RunnerArtifactsRead')!
  const policies = resources.filter((r) => r.type === 'gcp:osconfig/osPolicyAssignment:OsPolicyAssignment')
  assert.ok(grant, 'the production provider must create artifact access')
  const targets = componentTargets({ components: 'runner', app, stage, resources, environment: { RUNNERS: '2' } })
  assert.ok(grant.urn.startsWith(targets.at(-1)!.slice(0, -1)), 'the target must match the real grant resource type')
  for (const policy of policies) {
    assert.ok(policy.options.dependsOn.some((dependency: any) => unwrap(dependency.id) === grant.name))
    assert.equal((policy.inputs as any).skipAwaitRollout, false)
  }
  assert.ok(policies[1]!.options.dependsOn.some((dependency: any) => unwrap(dependency.id) === policies[0]!.name))
})

test('Runner-only updates refuse fleet expansion, contraction and renamed membership', () => {
  for (const [deployed, requested] of [
    [1, 2],
    [2, 1],
  ])
    assert.throws(
      () =>
        componentTargets({
          components: 'runner',
          app,
          stage,
          resources: runnerState(deployed!),
          environment: { RUNNERS: String(requested) },
        }),
      /full --components api\+runner/,
    )
  assert.throws(
    () =>
      componentTargets({
        components: 'runner',
        app,
        stage,
        resources: runnerState(1),
        environment: { DEFAULT_RUNNER_NAME: 'renamed' },
      }),
    /full --components api\+runner/,
  )
  const resources = runnerState(1)
  resources.find((r) => r.name === 'RunnerBinary')!.inputs!.instanceFilter!.inclusionLabels = []
  assert.throws(
    () => componentTargets({ components: 'runner', app, stage, resources, environment: {} }),
    /full --components api\+runner/,
  )
})

test('missing, deleted and foreign-stack workloads never become empty or full target sets', () => {
  for (const resources of [
    [],
    apiState().filter((resource) => !resource.urn.endsWith('::CloudAppWorker')),
    apiState().map((resource) =>
      resource.urn.endsWith('::CloudAppWorker') ? { ...resource, delete: true } : resource,
    ),
    apiState().map((resource) =>
      resource.urn.endsWith('::CloudAppWorker')
        ? { ...resource, urn: resource.urn.replace(`:${stage}::`, ':foreign::') }
        : resource,
    ),
    apiState().map((r) => ({ ...r, delete: true })),
    apiState().map((r) => ({ ...r, urn: r.urn.replace(`:${stage}::`, ':foreign::') })),
  ])
    assert.throws(
      () => componentTargets({ components: 'api', app, stage, resources, environment: {} }),
      /full --components api\+runner/,
    )
})

for (const components of ['api', 'runner', 'api+runner'] as const) {
  for (const intent of ['diff', 'deploy'] as const)
    test(`CLI forwards ${components} through the GCP adapter to ${intent}`, async () => {
      const calls: { method: string; options: any }[] = []
      const logs: string[] = []
      const resources = [...apiState(), ...runnerState(1)]
      const result = await run({
        argv: ['--stage', stage, '--components', components, ...(intent === 'diff' ? ['--diff'] : [])],
        environment,
        cwd,
        checkLogin: async () => 0,
        log: (line) => logs.push(line),
        fetchEnv: async () => ({ source: 'fixture', values: { PULUMI_CONFIG_PASSPHRASE: 'synthetic-passphrase' } }),
        targetWith: async ({ config, scope }) =>
          gcpTarget({
            config,
            scope,
            identity,
            backend: {} as any,
            stateBucket: async () => 'test-state',
            createStackWith: async (input) => {
              assert.equal(input.selectOnly, components === 'api+runner' ? undefined : true)
              return {
                setAllConfig: async () => {},
                exportStack: async () => ({ deployment: { resources } }),
                preview: async (options) => {
                  calls.push({ method: 'diff', options })
                },
                up: async (options) => {
                  calls.push({ method: 'deploy', options })
                },
                destroy: async () => assert.fail('destroy'),
                refresh: async () => assert.fail('refresh'),
              }
            },
          }),
      })
      assert.equal(result, 0)
      assert.equal(calls.length, 1)
      assert.equal(calls[0]!.method, intent)
      const actual = calls[0]!.options
      if (components === 'api+runner') assert.equal(actual.target, undefined)
      else {
        assert.deepEqual(actual.target, componentTargets({ components, app, stage, resources, environment: {} }))
        assert.equal(actual.targetDependents, false)
        const discovery = resources.find((r) => r.urn.endsWith('::SecretServerRunnerRegistry'))!
        assert.ok(discovery)
        assert.ok(
          actual.target.every((target: string) =>
            target.endsWith('*') ? !discovery.urn.startsWith(target.slice(0, -1)) : target !== discovery.urn,
          ),
        )
        if (components === 'api')
          assert.ok(
            actual.target.some((urn: string) => urn.endsWith('::ApiSecretAccess-*')),
            'new API secret grants need not exist in old state',
          )
      }
      assert.ok(logs.every((line) => !line.includes('synthetic-passphrase')))
    })
}

test('AWS adapter refuses a scoped request before identity resolution or SST spawn', async () => {
  const target = awsTarget({
    config,
    scope,
    backend: {} as any,
    identity: {
      assertUsableFor: async () => assert.fail('identity used'),
      credentials: async () => assert.fail('credentials used'),
    },
    spawnProcess: (() => assert.fail('SST spawned')) as any,
  })
  await assert.rejects(target.run({ components: 'api', log: () => {} }), /AWS\/SST does not support/)
})

for (const [label, components, images, runner, error, pendingDisk] of [
  ['pending runner disk, API only', 'api', allImages, runnerPins, undefined, true],
  ['pending runner disk, Runner only', 'runner', allImages, runnerPins, /pending runner VM or disk/, true],
  ['pending runner disk, full deployment', 'api+runner', allImages, runnerPins, /pending runner VM or disk/, true],
  ['old manifest, Runner only', 'runner', oldImages, runnerPins, undefined],
  ['old manifest, full deployment', 'api+runner', oldImages, runnerPins, /missing a digest for secret-server/],
  ['old manifest, API only', 'api', oldImages, runnerPins, undefined],
  ['API-only apply with a single image digest', 'api', { api: oldImages.api }, runnerPins, undefined],
  ['missing API digest', 'api', { proxy: oldImages.proxy }, runnerPins, /missing a digest for api/],
  ['complete manifest, full deployment', 'api+runner', allImages, runnerPins, undefined],
  [
    'invalid Runner manifest digest',
    'runner',
    oldImages,
    { ...runnerPins, manifest: 'invalid' },
    /Invalid release candidate pins for Runner/,
  ],
  [
    'invalid Runner archive digest',
    'runner',
    oldImages,
    { ...runnerPins, archive: 'invalid' },
    /Invalid release candidate pins for Runner/,
  ],
] as const) {
  const intent = label === 'API-only apply with a single image digest' ? 'deploy' : 'diff'
  test(`GCP release ${intent}: ${label}`, async (t) => {
    const directory = mkdtempSync(join(tmpdir(), 'gcp-stage-release-'))
    t.after(() => rmSync(directory, { recursive: true, force: true }))
    const stages = JSON.parse(readFileSync(environment.MSTAGE_CONFIG, 'utf8')).stages
    const stageConfig = join(directory, 'stage.json')
    writeFileSync(stageConfig, JSON.stringify({ stages: { dev2: stages.dev2, stage: { ...stages.dev2, scan: { blockOn: 'DISABLED' } } } }))
    const stageScope = components === 'runner' ? scope : { ...scope, stage: 'stage' }
    const tag = 'v0.16.1'
    const sha = '350284f44153084ff7ac10f55f04fe442140ce78'
    const pins = label === 'old manifest, API only' && process.env.MDEPLOY_TEST_RELEASE
      ? JSON.parse(readFileSync(process.env.MDEPLOY_TEST_RELEASE, 'utf8')) : { tag, sha, images, runner }
    assert.equal(pins.tag, tag)
    assert.equal(pins.sha, sha)
    const required = Object.entries(config.envSelectGroup).flatMap(([group, keys]) =>
      keys.filter((key) => !config.envOptional[group]?.includes(key)),
    )
    const stageEnvironment = {
      ...Object.fromEntries(
        required.map((key) => [
          key,
          config.envSelectGroup.secret?.includes(key)
            ? JSON.stringify({ address: `projects/${scope.project}/secrets/${key}/versions/1` })
            : 'fixture',
        ]),
      ),
      BOXLITE_IMAGE_TAG: `${tag}-${sha}`,
      VERSION: tag,
      BOXLITE_RELEASE_DIGESTS: JSON.stringify(pins),
      STACK_DOMAIN: 'dev.example.test',
      PROXY_DOMAIN: 'proxy.dev.example.test',
    }
    // An inline program shares the driver's process. Only the stage manifest selects its images.
    const previous = {
      MSTAGE_CONFIG: process.env.MSTAGE_CONFIG,
      BOXLITE_RELEASE_DIGESTS: process.env.BOXLITE_RELEASE_DIGESTS,
    }
    process.env.MSTAGE_CONFIG = stageConfig
    process.env.BOXLITE_RELEASE_DIGESTS = JSON.stringify({ tag, sha, images: oldImages, runner: runnerPins })
    t.after(() => {
      for (const [key, value] of Object.entries(previous)) {
        if (value === undefined) delete process.env[key]
        else process.env[key] = value
      }
    })

    let importedAddress: string | undefined
    if (components === 'api' && !error) {
      // Exercise the workflow's import shell and real mbuild CLI with fake registry and Docker commands.
      const bin = join(directory, 'bin')
      mkdirSync(bin)
      const result = JSON.stringify([{ version: pins.images.api, tags: [pins.images.api.replace(':', '-')] }])
      writeFileSync(join(bin, 'gcloud'), '#!/bin/bash\ncase "$*" in *"repositories describe"*) echo True;; *"--format=json"*) cat "$RUNNER_TEMP/images";; esac\n', { mode: 0o755 })
      writeFileSync(join(directory, 'images'), '[]')
      writeFileSync(join(bin, 'docker'), '#!/bin/bash\nif [[ "$1" == buildx ]]; then printf "%s\\n" "$@" > "$RUNNER_TEMP/copy-args"; cp "$RUNNER_TEMP/copied" "$RUNNER_TEMP/images"; fi\n', { mode: 0o755 })
      writeFileSync(join(directory, 'copied'), result)
      const importer = actionSteps('mdeploy').find(step => step.name === 'Import release images from GHCR')
      const stdout = execFileSync('bash', ['-c', importer.run], { cwd, encoding: 'utf8', env: {
        ...process.env, PATH: bin + ':' + process.env.PATH, RUNNER_TEMP: directory, SHA: sha, VERSION: tag,
        STAGE: 'stage', COMPONENTS: components, GHCR_REPOSITORY: 'boxlite-ai/boxlite',
        BOXLITE_RELEASE_DIGESTS: JSON.stringify(pins), GHCR_USERNAME: 'test', GHCR_TOKEN: 'fixture',
      } })
      const imported = stdout.split('\n').filter(line => /^\S+=\S+$/.test(line))
      assert.equal(imported.length, 1, stdout)
      assert.match(imported[0]!, /^api=/)
      const copied = readFileSync(join(directory, 'copy-args'), 'utf8').trimEnd().split('\n')
      assert.equal(copied.at(-1), 'ghcr.io/boxlite-ai/boxlite/api@' + pins.images.api)
      assert.equal(copied[copied.indexOf('--tag') + 1], imported[0]!.slice(4))
      importedAddress = imported[0]!.slice(4).replace(':' + pins.images.api.replace(':', '-'), '@' + pins.images.api)
    }
    const resources = [...runnerState(1), ...apiState()].map(r => ({ ...r, urn: r.urn.replace('urn:pulumi:dev2:', 'urn:pulumi:' + stageScope.stage + ':') }))
    const logs: string[] = []
    const programWith = (options: ProgramInput) =>
      gcpProgram({
        ...options,
        loadModules: async () => ({
          pulumi: { output, interpolate: undefined, jsonStringify: JSON.stringify, all: undefined, secret: output },
          gcp: {},
          random: {},
          cloudflare: {},
          command: {},
          kubernetes: {},
        }),
        deployStackWith: ({ providers, inputs }) => {
          const addresses = unwrap(providers.images({ tag: inputs.tag }))
          assert.deepEqual(inputs.runnerBinary.release?.pins, { ...pins.runner, sha })
          if (components === 'api') {
            assert.equal(addresses.api, importedAddress)
            assert.ok(addresses['secret-server'], 'the inline program still declares untargeted services')
          } else if (components === 'api+runner') {
            for (const [artifact, digest] of Object.entries(allImages))
              assert.ok(addresses[artifact].endsWith('@' + digest))
          }
          return {} as StackOutputs
        },
      })
    const result = await pulumiDeploy({
      intent,
      components,
      config,
      scope: stageScope,
      identity,
      stageEnvironment,
      state: { bucket: 'test-state' },
      log: (line) => logs.push(line),
      programWith,
      createStackWith: async ({ program }) => {
        const execute = async (options: { target?: string[]; targetDependents?: boolean }) => {
          if (components === 'runner') {
            const policies = resources.filter((r) => r.type === 'gcp:osconfig/osPolicyAssignment:OsPolicyAssignment')
            assert.deepEqual(options.target, [
              ...policies.map((r) => r.urn),
              prefix + 'gcp:storage/bucketIAMMember:BucketIAMMember::RunnerArtifactsRead*',
            ])
            assert.equal(options.targetDependents, false)
          } else if (components === 'api') {
            assert.deepEqual(options.target, componentTargets({ components, app, stage: 'stage', resources, environment: {} }))
            assert.equal(options.targetDependents, false)
          } else assert.equal(options.target, undefined)
          await program()
        }
        const unexpected = async () => assert.fail('unexpected engine operation')
        return {
          exportStack: async () => ({ deployment: {
            resources,
            pending_operations: pendingDisk ? [{ resource: resources.find(r => r.urn.endsWith('::gcp:compute/disk:Disk::RunnerData'))! }] : [],
          } }),
          setAllConfig: async () => {},
          preview: intent === 'diff' ? execute : unexpected,
          up: intent === 'deploy' ? execute : unexpected,
          destroy: unexpected,
          refresh: unexpected,
        }
      },
    })
    assert.equal(result, error ? 1 : 0, logs.join('\n'))
    if (error) assert.match(logs.join('\n'), error)
  })
}

test('AWS dev and prod resolve all four release image pins without Secret Server', (t) => {
  const awsDescriptor = Object.getOwnPropertyDescriptor(globalThis, 'aws')
  const saved = process.env.BOXLITE_RELEASE_DIGESTS
  t.after(() => {
    if (awsDescriptor) Object.defineProperty(globalThis, 'aws', awsDescriptor)
    else Reflect.deleteProperty(globalThis, 'aws')
    if (saved === undefined) delete process.env.BOXLITE_RELEASE_DIGESTS
    else process.env.BOXLITE_RELEASE_DIGESTS = saved
  })
  Object.assign(globalThis, { aws: { getCallerIdentityOutput: () => ({ accountId: output('123456789012') }) } })
  const build = loadBuildConfig({ cwd, environment })
  const sha = 'a'.repeat(40)
  process.env.BOXLITE_RELEASE_DIGESTS = JSON.stringify({ tag: 'v0.16.1', sha, images: oldImages })
  for (const stage of ['dev', 'prod']) {
    const addresses = awsImages({ config: build, stage, region: 'us-east-1' })({ tag: 'v0.16.1-' + sha })
    assert.deepEqual(Object.keys(addresses).sort(), Object.keys(oldImages).sort())
    for (const [name, digest] of Object.entries(oldImages)) assert.ok(unwrap(addresses[name]).endsWith('@' + digest))
  }
})

test('GCP environments that deploy Secret Server require its pinned release image', (t) => {
  mockRunnerStack(t)
  const build = loadBuildConfig({ cwd, environment })
  const sha = 'a'.repeat(40)
  const tag = 'v1.2.3'
  for (const stage of ['dev', 'stage', 'prod']) {
    const resolve = (images: Record<string, string>) => gcpImages({
      stage,
      region: scope.region!,
      project: scope.project!,
      config: { ...build, stages: { [stage]: build.stages.dev2! } },
      releaseImageManifest: JSON.stringify({ tag, sha, images, runner: runnerPins }),
    })({ tag: tag + '-' + sha })
    assert.throws(() => resolve(oldImages), /missing.*secret-server/i)
    const addresses = resolve(allImages)
    assert.deepEqual(Object.keys(addresses).sort(), Object.keys(allImages).sort())
    for (const [image, digest] of Object.entries(allImages)) {
      const { value } = addresses[image] as unknown as Value
      assert.ok(value.endsWith('@' + digest))
    }
  }
})

test('the first App deployment requires the full graph before config writes or engine updates', async () => {
  const calls: string[] = []
  await assert.rejects(
    pulumiDeploy({
      intent: 'deploy',
      components: 'api',
      config,
      scope,
      identity,
      state: { bucket: 'test-state' },
      stageEnvironment: { PULUMI_CONFIG_PASSPHRASE: 'synthetic-passphrase', STACK_DOMAIN: 'example.test' },
      lookupAuthorizations: () => assert.fail('unrelated DNS preflight ran'),
      log: () => {},
      createStackWith: async () => ({
        exportStack: async () => ({
          deployment: { resources: apiState().filter((resource) => !resource.urn.endsWith('::CloudAppWorker')) },
        }),
        setAllConfig: async () => {
          calls.push('config')
        },
        up: async () => {
          calls.push('up')
        },
        preview: async () => {
          calls.push('preview')
        },
        destroy: async () => {},
        refresh: async () => {},
      }),
    }),
    /full --components api\+runner/,
  )
  assert.deepEqual(calls, [])
})

test('protected-stage confirmation remains required with the new selection parameter', async () => {
  await assert.rejects(
    run({
      argv: ['--stage', 'prod', '--components', 'api+runner'],
      environment,
      cwd,
      checkLogin: async () => 0,
      targetWith: async () => assert.fail('target resolved before confirmation'),
    }),
    /protected.*--confirm/,
  )
})

test('invalid CLI selections stop before login and stage-store access', async () => {
  for (const argv of [
    ['--stage', 'dev', '--components', 'api'],
    ['--stage', stage, '--components', 'proxy'],
    ['--stage', stage, '--components', 'runner', '--remove', '--confirm'],
    ['--stage', stage, '--components', 'api', '--refresh'],
  ])
    await assert.rejects(
      run({
        argv,
        environment,
        cwd,
        checkLogin: async () => assert.fail('login used'),
        fetchEnv: async () => assert.fail('store used'),
      }),
      /AWS\/SST does not support|--components/,
    )
})

test('scale-out pins recorded VM and disk zones across subsequent defaults and policy updates', () => {
  const region = scope.region!
  const original = scope.zone!
  const next = region + '-c'
  const last = region + '-a'
  function plan(count: number, defaultZone: string, resources: DeployedResource[]) {
    const fleet = runnerFleetFrom({ environment: { RUNNERS: String(count) }, app, stage })
    const zones = runnerZonesFromState({ app, stage, region, defaultZone, resources, fleet })
    return runnerState(count, false, zones)
  }
  const before = plan(2, original, [])
  const added = plan(3, next, before)
  const retry = added.filter(r => r.name !== 'Runner-runner-3')
  const final = plan(4, last, retry)
  const inputs = (name: string) => final.find(r => r.name === name)!.inputs as any
  for (const [suffix, zone] of [['', original], ['-runner-2', original], ['-runner-3', next], ['-runner-4', last]]) {
    assert.equal(inputs('Runner' + suffix).zone, zone)
    assert.equal(inputs('RunnerData' + suffix).zone, zone)
    assert.match(inputs('Runner' + suffix).metadataStartupScript, new RegExp('GCP_ZONE=' + zone))
  }
  const targets = componentTargets({ components: 'runner', app, stage, resources: final, environment: { RUNNERS: '4' } })
  for (const policy of final.filter(r => r.type.includes('OsPolicyAssignment'))) {
    assert.ok(targets.includes(policy.urn))
    for (const { labels } of policy.inputs!.instanceFilter!.inclusionLabels!) {
      const vm = final.find(r => r.type.endsWith(':Instance') && r.inputs?.labels?.['boxlite-runner'] === labels['boxlite-runner'])
      assert.equal(policy.inputs!.location, vm?.inputs?.zone)
    }
  }
  assert.throws(() => plan(4, 'us-west1-a', final), /Expected a runner zone/)
  const conflicting = before.map(r => r.name === 'RunnerData' ? { ...r, inputs: { ...r.inputs, zone: next } } : r)
  assert.throws(() => plan(3, next, conflicting), /Conflicting recorded zones/)
  assert.throws(() => plan(3, next, before.map(r => r.name === 'Runner' ? { ...r, inputs: {} } : r)), /Expected a runner zone/)
})

test('full GCP previews read runner placement from a valid stack export', async () => {
  const resources = runnerState(2)
  const pending = (name: string) => ({
    resources, pending_operations: [{ resource: resources.find(r => r.name === name)! }],
  })
  const cases = [
    { deployment: { manifest: {} }, expected: [] },
    { deployment: pending('RunnerBinary'), expected: resources },
    { deployment: pending('Runner'), error: /pending runner VM or disk/ },
    { deployment: pending('RunnerData-runner-2'), error: /pending runner VM or disk/ },
    { deployment: {}, error: /Cannot read runner placement/ },
  ]
  for (const { deployment, expected, error } of cases) {
    const logs: string[] = []
    let observed: DeployedResource[] | undefined
    const result = await pulumiDeploy({
      intent: 'diff', config, scope, identity, state: { bucket: 'test-state' },
      stageEnvironment: { PULUMI_CONFIG_PASSPHRASE: 'fixture' },
      log: line => logs.push(line),
      programWith: ({ readResources }) => async () => {
        observed = await readResources!()
        return {}
      },
      createStackWith: async ({ program }) => ({
        setAllConfig: async () => {}, exportStack: async () => ({ deployment }),
        preview: program, up: program, refresh: program, destroy: program,
      }),
    })
    assert.equal(result, error ? 1 : 0)
    assert.deepEqual(observed, expected)
    if (error) assert.match(logs.join('\n'), error)
  }
})

test('a surviving fleet zone keeps its policy URN when the first fleet zone disappears', () => {
  const a = 'us-east5-a'
  const b = 'us-east5-b'
  const policies = (secondZone: string) => runnerState(3, false, new Map([
    ['Runner', b], ['Runner-runner-2', secondZone], ['Runner-runner-3', b],
  ])).filter(resource => resource.type.endsWith(':OsPolicyAssignment') && resource.inputs?.location === b)
  const before = policies(a).find(resource => resource.name !== 'RunnerBinary')!
  const after = policies(b).find(resource => resource.name !== 'RunnerBinary')!
  assert.equal(after.urn, before.urn)
  assert.equal(after.name, 'RunnerBinaryFleet-' + b)
  assert.deepEqual(after.inputs!.instanceFilter!.inclusionLabels!.map(entry => entry.labels['boxlite-runner']), [
    'runner-2', 'runner-3',
  ])
})

test('the legacy fleet name follows its recorded location for one full migration', () => {
  const a = 'us-east5-a'
  const b = 'us-east5-b'
  const zones = new Map([['Runner', a], ['Runner-runner-2', b], ['Runner-runner-3', a]])
  const policy = (resources: ReturnType<typeof runnerState>, zone: string) =>
    resources.find(resource => resource.name === 'RunnerBinaryFleet-' + zone)!
  const fresh = runnerState(3, false, zones)
  const original = policy(fresh, a)
  const old = { ...original, urn: original.urn.slice(0, -('-' + a).length) }
  const checkpoint = fresh.map(resource => resource === original ? old : resource)
  const migrated = runnerState(3, false, zones, checkpoint)
  assert.deepEqual(policy(migrated, a).options.aliases, [{ name: 'RunnerBinaryFleet' }])
  assert.deepEqual(policy(migrated, b).options.aliases, [])
  assert.deepEqual(migrated.find(resource => resource.name === 'RunnerBinary')!.options.aliases, [])
  assert.deepEqual(policy(migrated, a).inputs, original.inputs)
  assert.equal(policy(migrated, a).inputs!.location, a)

  const repeated = runnerState(3, false, zones, migrated)
  assert.deepEqual(policy(repeated, a).options.aliases, [])
  const withoutA = runnerState(2, false, zones, checkpoint)
  assert.equal(policy(withoutA, a), undefined)
  assert.deepEqual(policy(withoutA, b).options.aliases, [])
  assert.equal(policy(withoutA, b).urn, policy(fresh, b).urn)
  assert.throws(() => legacyFleetZoneFromState(app, stage, [...fresh, old]), /Conflicting fleet assignment/)
  assert.throws(() => legacyFleetZoneFromState(app, stage, [{ ...old, inputs: {} }]), /Missing recorded location/)
  assert.equal(legacyFleetZoneFromState(app, stage, [{ ...old, delete: true }]), undefined)
})

test('API commit pins use a single exact GCP tag, ignoring longer tag matches', async () => {
  const config = loadBuildConfig({ cwd, environment })
  const tag = 'b'.repeat(40)
  const digest = 'sha256:' + 'a'.repeat(64)
  const other = 'sha256:' + 'b'.repeat(64)
  const { region, project } = scope
  assert.ok(region && project)
  const resolve = (tags: string[]) =>
    pinApiImage({
      config,
      stage: 'dev2',
      region,
      project,
      tag,
      run: (file, args) => {
        assert.equal(file, 'gcloud')
        assert.ok(args.includes('list'))
        return {
          status: 0,
          ok: true,
          stderr: '',
          stdout: JSON.stringify([
            { version: other, tags },
            { version: digest, tags: [tag] },
          ]),
        }
      },
    })
  assert.ok((await resolve([tag + '-extra'])).endsWith('/api@' + digest))
  await assert.rejects(resolve([tag]), /Ambiguous/)
})

test('GCP refuses a different Runner or API digest after selection', async () => {
  const tag = 'c'.repeat(40)
  const region = 'us-east-1'
  const images = { api: 'sha256:' + 'e'.repeat(64) }
  const runner = { archive: 'sha256:' + 'a'.repeat(64), manifest: 'sha256:' + 'd'.repeat(64) }
  const manifest = { tag: 'v1.0.0', sha: tag, images, runner }
  const build = (receipt: typeof manifest, prior?: string) => selectBuilds({
    app: 'bl-app', stage: 'dev', project: 'dev-boxlite', region, tag: manifest.tag + '-' + tag, components: 'api+runner',
    configRoot: cwd,
    environment: { VERSION: '1.0.0', BOXLITE_RELEASE_DIGESTS: JSON.stringify(receipt), BOXLITE_APPLY_BUILDS: prior },
    run: () => assert.fail('immutable releases do not resolve floating tags'),
  })
  const original = await build(manifest)
  const prior = JSON.stringify(original.builds)
  assert.deepEqual(await build(manifest, prior), original)
  await assert.rejects(build({ ...manifest, runner: { ...runner, archive: images.api } }, prior), /changed/)
  await assert.rejects(build({ ...manifest, images: { api: runner.archive } }, prior), /changed/)
  await assert.rejects(build({ ...manifest, sha: '0'.repeat(40) }, prior))
})

test('partial GCP selection verifies the unchanged workload across every batch or writer', async () => {
  const sha = 'a'.repeat(40)
  const manifest = { tag: 'v1.0.0', sha, images: allImages, runner: runnerPins }
  const project = scope.project
  assert.ok(project)
  const select = (components: 'api' | 'runner', existing: DeployedResource[], previous?: string) => selectBuilds({
    app, stage, region: scope.region, project, tag: manifest.tag + '-' + sha, components,
    configRoot: cwd, existing, run: () => assert.fail('unexpected lookup'),
    environment: { VERSION: '1.0.0', RUNNERS: '2', BOXLITE_RELEASE_DIGESTS: JSON.stringify(manifest),
      BOXLITE_APPLY_BUILDS: previous },
  })
  const fleet = (digit: string) => runnerState(2, true, undefined, [], true, digit.repeat(64))
  const original = fleet('9')
  const selected = await select('api', original)
  assert.equal(selected.builds.peer, pin('9'))
  const receipt = JSON.stringify(selected.builds)
  assert.doesNotMatch(receipt, /synthetic|ACTUAL|swap-binary/)
  await select('api', fleet('9'), receipt)
  await assert.rejects(select('api', fleet('8'), receipt), /changed/)
  await assert.rejects(select('api', runnerState(2, true)), /Missing pinned Runner archive/)
  const other = fleet('8')
  const mixed = original.findIndex(resource => resource.type.endsWith(':OsPolicyAssignment'))
  const replacement = other[mixed]
  assert.ok(replacement)
  original[mixed] = replacement
  await assert.rejects(select('api', original), /artifacts differ/)

  const services = apiState()
  const image = (digit: string) => ({ template: { containers: [{ image: 'registry/api@' + pin(digit) }] } })
  const [api, worker] = services
  assert.ok(api && worker)
  api.inputs = image('5')
  worker.inputs = image('5')
  assert.equal((await select('runner', services)).builds.peer, pin('5'))
  worker.inputs = image('6')
  await assert.rejects(select('runner', services), /artifacts differ/)
  worker.inputs = {}
  await assert.rejects(select('runner', services), /Missing pinned API/)
})

test('the stack checks the version again after waiting for the Apply lock', async () => {
  const env = { BOXLITE_APPLY_BUILDS: '{}', BOXLITE_APPLY_VERSION: 'V2' }
  await verifyApplyVersion(config, stage, env, async target => {
    assert.equal(target.project, scope.project)
    assert.equal(target.app, app)
    return 'V2'
  })
  for (const version of ['V3', null]) {
    await assert.rejects(verifyApplyVersion(config, stage, env, async () => version), /configuration changed/)
  }
  await assert.rejects(verifyApplyVersion(config, stage, { BOXLITE_APPLY_BUILDS: '{}' }), /configuration changed/)
  await verifyApplyVersion(config, stage, {}, async () => assert.fail('ordinary preview'))
})
