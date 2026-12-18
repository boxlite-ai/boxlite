import assert from 'node:assert/strict'
import test, { type TestContext } from 'node:test'
import { execFileSync } from 'node:child_process'
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { actionSteps } from './workflow-source.ts'
import { fileURLToPath } from 'node:url'
import * as commandSdk from '@pulumi/command'
import * as gcpSdk from '@pulumi/gcp'
import { loadBuildConfig } from 'mbuild/config'
import { loadConfig } from 'mstage/config'
import { resolveScope } from 'mstage/scope'
import { componentTargets, deploymentComponents, type DeployedResource } from '../src/components.ts'
import { runnerFleetFrom } from '../src/stack-env.ts'
import { legacyFleetZoneFromState, runnerZonesFromState } from '../stack/providers/gcp/runner-zones.ts'
import { gcpRunnerProvider } from '../stack/providers/gcp/runners.ts'
import { resolveRunnerBinary } from '../stack/runner-binary.ts'
import { awsImages, gcpImages } from '../stack/image.ts'
import { waitForPolicyCompliance } from '../src/upgrade-runners.ts'
import { gcpTarget, pulumiDeploy as deployWithPulumi, type PulumiDeployInput } from '../src/pulumi.ts'
import { gcpProgram, type ProgramInput } from '../pulumi/program.ts'
import type { StackOutputs } from '../stack/index.ts'
import type { RunnerBinary as StackRunnerBinary } from '../stack/runners.ts'
import { awsTarget } from '../src/sst.ts'
import { run } from '../src/run.ts'
import { mockRunnerStack } from './support/gcp-runner-stack.ts'

const pulumiDeploy = (input: PulumiDeployInput) => deployWithPulumi({ stageAgents: () => true, ...input })

const environment = { MSTAGE_CONFIG: fileURLToPath(new URL('../../.mstage.config.example.json', import.meta.url)) }
const cwd = fileURLToPath(new URL('../..', import.meta.url))
const config = loadConfig({ cwd, environment })
const scope = resolveScope({ options: { stage: 'dev2' }, config, environment })
const app = scope.app ?? assert.fail('Missing dev2 app')
const stage = scope.stage ?? assert.fail('Missing dev2 stage')
const project = scope.project ?? assert.fail('Missing dev2 project')
const region = scope.region ?? assert.fail('Missing dev2 region')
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
const runnerState = (count: number, build = false, {
  runnerZones, prior = [], targetStage = stage, installed, manualPolicy, manualBoot, runnerEnv, preserveStartup, phase = 'full',
}: { runnerZones?: Map<string, string>; prior?: DeployedResource[]; targetStage?: string; installed?: StackRunnerBinary; manualPolicy?: ProgramInput['manualPolicy']; manualBoot?: ProgramInput['manualBoot']; runnerEnv?: string; preserveStartup?: ReadonlySet<string>; phase?: ProgramInput['phase'] } = {}) => {
  const prefix = `urn:pulumi:${targetStage}::${app}::`
  const resources: (DeployedResource & { name: string; options: any })[] = []
  const namespace = (sdk: object, path: string[] = []): any =>
    new Proxy(function () {}, {
      get: (_target, key) => namespace(sdk, [...path, String(key)]),
      construct: (_target, [name, args, options]) => {
        const type = path.reduce((value: any, key) => value[key], sdk).__pulumiType as string
        const resource = { name, type, urn: `${prefix}${type}::${name}`, inputs: unwrap(args), options,
          ...(type === 'gcp:compute/instance:Instance' && {
            outputs: { name: args.name, attachedDisks: unwrap(args.attachedDisks) },
          }),
          ...(type === 'gcp:osconfig/osPolicyAssignment:OsPolicyAssignment' && {
            outputs: { name: args.name, location: args.location, revisionId: 'fixture-revision' },
          }),
          dependencies: (options?.dependsOn ?? []).map((dep: any) => dep.urn),
        }
        resources.push(resource)
        return {
          urn: resource.urn,
          id: output(type === 'gcp:compute/disk:Disk' ? `projects/${args.project}/zones/${args.zone}/disks/${args.name}` : name),
          name: output(args.name ?? name),
          ...(name === 'SecretServerRunnerRegistry' && { stdout: output('{"gcp_iit":{"12345":"runner-uuid"}}') }),
        }
      },
    })
  Object.assign(globalThis, {
    $app: { name: app, stage: targetStage },
    $util: { output, secret: output },
    $resolve: (items: any) => output(unwrap(items)),
    $jsonStringify: (input: any) => output(JSON.stringify(unwrap(input))),
    gcp: namespace(gcpSdk),
    command: namespace(commandSdk),
  })
  const values = { RUNNERS: String(count) }
  const binary = installed ?? resolveRunnerBinary({
    environment: { VERSION: '1.2.3', ...(build && { RUNNER_ARTIFACT_SOURCE: 'build', RUNNER_ARTIFACT_REF: 'a'.repeat(40) }) },
    configRoot: config.root,
    staging: { cloud: 'gcp', bucket: 'test-artifacts' },
  })
  gcpRunnerProvider({
    project,
    ...{ startup: { phase, resources: prior, manualPolicy, manualBoot, preserveStartup } },
    runnerZones,
    legacyFleetZone: legacyFleetZoneFromState(app, targetStage, prior),
    zone: scope.zone ?? `${region}-a`,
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
    binary,
    fleet: runnerFleetFrom({ environment: values, app, stage: targetStage }).map((slot) => ({ slot, token: 'synthetic-token' })),
    apiUrl: 'https://api.example.test',
    deploySecretFetch: () => ({ url: $util.output('https://fetch.example.test'), enrolledInstanceIds: $util.output(['12345']) }),
    otlpUrl: 'https://otel.example.test',
    registryProxyHost: null,
    checkpointBucket: null,
    environment: runnerEnv ? { BOXLITE_RUNNER_ENV: runnerEnv } : {},
    secrets: {},
  })
  return resources
}
type Checkpoint = ReturnType<typeof runnerState>

function resourceNamed(resources: Checkpoint, name: string) {
  const resource = resources.find(r => r.name === name)
  assert.ok(resource, `Missing checkpoint resource ${name}`)
  return resource
}

function dataAttachment(vm: Checkpoint[number], field: 'inputs' | 'outputs' = 'inputs') {
  const record = vm[field]
  assert.ok(record && 'attachedDisks' in record)
  const disks = record.attachedDisks
  assert.ok(Array.isArray(disks) && disks.length === 1 && typeof disks[0].source === 'string')
  return disks[0] as { source: string; deviceName: string }
}

function startupMetadata(vm: Checkpoint[number]) {
  const metadata = vm.inputs?.metadata
  assert.ok(metadata && typeof metadata === 'object' && 'startup-script' in metadata &&
    typeof metadata['startup-script'] === 'string', `Missing startup script for ${vm.name}`)
  return metadata as { 'startup-script': string }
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

test('build-mode policies wait directly for artifact access, then canary before fleet', () => {
  const resources = runnerState(2, true)
  const grant = resources.find((r) => r.name === 'RunnerArtifactsRead')
  const policies = resources.filter((r) => r.type === 'gcp:osconfig/osPolicyAssignment:OsPolicyAssignment')
  assert.ok(grant, 'the production provider must create artifact access')
  const targets = componentTargets({ components: 'runner', app, stage, resources, environment: { RUNNERS: '2' } })
  const grantTarget = targets.at(-1)
  assert.ok(grantTarget)
  assert.ok(grant.urn.startsWith(grantTarget.slice(0, -1)), 'the target must match the real grant resource type')
  for (const policy of policies) {
    assert.ok(policy.options.dependsOn.some((dependency: any) => unwrap(dependency.id) === grant.name))
    assert.equal((policy.inputs as any).skipAwaitRollout, false)
  }
  const [canary, fleet] = policies
  assert.ok(canary && fleet)
  assert.ok(fleet.options.dependsOn.some((dependency: any) => unwrap(dependency.id) === canary.name))
})

test('Runner-only updates refuse fleet expansion, contraction and renamed membership', () => {
  for (const [deployed, requested] of [
    [1, 2],
    [2, 1],
  ] as const)
    assert.throws(
      () =>
        componentTargets({
          components: 'runner',
          app,
          stage,
          resources: runnerState(deployed),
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
  const filter = resourceNamed(resources, 'RunnerBinary').inputs?.instanceFilter
  assert.ok(filter)
  filter.inclusionLabels = []
  assert.throws(
    () => componentTargets({ components: 'runner', app, stage, resources, environment: {} }),
    /full --components api\+runner/,
  )
})

for (const intent of ['diff', 'deploy'] as const) {
  test('Runner-only ' + intent + ' rejects an extra policy zone before writing stack configuration', async () => {
    const zone = region + '-b'
    const zones = new Map([['Runner', region + '-a'], ['Runner-runner-2', zone]])
    const orphan = resourceNamed(runnerState(2, false, { runnerZones: zones }), 'RunnerBinaryFleet-' + zone)
    const current = runnerState(1, false, { runnerZones: zones })
    const resources = [...current, orphan]
    const calls: string[] = []
    const record = async () => { calls.push('operation') }
    await assert.rejects(pulumiDeploy({
      components: 'runner', intent, config, scope, identity, state: { bucket: 'test-state' },
      stageEnvironment: { RUNNERS: '1', PULUMI_CONFIG_PASSPHRASE: 'fixture' }, log: () => {},
      createStackWith: async () => ({
        exportStack: async () => ({ deployment: { resources } }), info: async () => undefined,
        setAllConfig: record, up: record, preview: record, refresh: record, destroy: record,
      }),
    }), /full --components api\+runner/)
    assert.deepEqual(calls, [])
    const targets = componentTargets({ components: 'runner', app, stage, environment: { RUNNERS: '1' },
      resources: [...current, { ...orphan, delete: true }] })
    assert.equal(targets.length, 2)
  })
}

function protectedValue(value: unknown) {
  return {
    '4dabf18193072939515e22adb298388d': '1b47061264138c4ac30d75fd1eb44270',
    plaintext: JSON.stringify(value),
  }
}

for (const [components, field] of [
  ['runner', 'inputs'], ['runner', 'outputs'],
  ['api+runner', 'inputs'], ['api+runner', 'outputs'],
] as const) {
  for (const intent of ['diff', 'deploy'] as const) {
    for (const problem of ['malformed list', 'wrong device', 'replacement', 'other project', 'other zone',
      'other host', 'missing source', 'duplicate device', 'untrusted URL', 'invalid secret', 'missing peer'] as const) {
      test(`${components} ${intent} rejects unsafe ${field}.attachedDisks before any write: ${problem}`, async () => {
        const resources = runnerState(2)
        const vm = resourceNamed(resources, 'Runner-runner-2')
        const properties = vm[field]
        assert.ok(properties)
        const disk = dataAttachment(vm, field)
        switch (problem) {
          case 'malformed list': Object.assign(properties, { attachedDisks: null }); break
          case 'missing peer': {
            const peer = field === 'inputs' ? vm.outputs : vm.inputs
            assert.ok(peer?.attachedDisks)
            delete peer.attachedDisks
            disk.source += '-replacement'
            break
          }
          case 'invalid secret':
            Object.assign(properties, { attachedDisks: { ...protectedValue([disk]), plaintext: 'invalid-private-value' } })
            break
          case 'wrong device': disk.deviceName = 'other'; break
          case 'replacement': disk.source += '-replacement'; break
          case 'other project': disk.source = disk.source.replace(`projects/${project}/`, 'projects/foreign/'); break
          case 'other zone': disk.source = disk.source.replace(/\/zones\/[^/]+\//, '/zones/us-west1-f/'); break
          case 'other host': disk.source = dataAttachment(resourceNamed(resources, 'Runner')).source; break
          case 'missing source': Reflect.deleteProperty(disk, 'source'); break
          case 'duplicate device': Object.assign(properties, { attachedDisks: [disk, { ...disk, source: disk.source + '-copy' }] }); break
          case 'untrusted URL': disk.source = 'https://example.test/compute/v1/' + disk.source; break
        }
        const writes: string[] = []
        const record = async () => { writes.push('operation') }
        await assert.rejects(pulumiDeploy({
          components, intent, config, scope, identity, state: { bucket: 'test-state' },
          stageEnvironment: { RUNNERS: '2', PULUMI_CONFIG_PASSPHRASE: 'fixture' }, log: () => {},
          createStackWith: async () => ({
            exportStack: async () => ({ deployment: { resources } }), info: async () => undefined,
            setAllConfig: record, up: record, preview: record, refresh: record, destroy: record,
          }),
        }), (error: Error) => {
          assert.match(error.message, /Runner-runner-2/)
          assert.ok(error.message.includes(field + '.attachedDisks'))
          assert.doesNotMatch(error.message, /invalid-private-value/)
          if (problem !== 'invalid secret') assert.match(error.message, /boxlite-data.*migrat/i)
          return true
        })
        assert.deepEqual(writes, [])
      })
    }
  }

  for (const [change, managed] of [['removed', true], ['removed', false], ['replaced', true]] as const) {
    test(`${components} rechecks a ${change} disk in ${field} under the stack lock (managed agents: ${managed})`, async () => {
      const before = runnerState(2, true)
      const published = runnerState(2, false, { phase: 'policy', prior: before })
      const current = managed ? published : legacyRelease(published, true)
      const vm = resourceNamed(current, 'Runner-runner-2')
      const properties = vm[field]
      assert.ok(properties)
      if (change === 'removed') Object.assign(properties, { attachedDisks: [] })
      else dataAttachment(vm, field).source += '-replacement'
      const logs: string[] = []
      let reads = 0
      const rendered: Checkpoint[] = []
      let message: string | undefined
      const result = await pulumiDeploy({
        components, intent: 'deploy', config, scope, identity, state: { bucket: 'test-state' },
        stageEnvironment: { RUNNERS: '2', PULUMI_CONFIG_PASSPHRASE: 'fixture' }, log: line => logs.push(line),
        lookupPolicyRevision: () => 'fixture-revision',
        programWith: input => async () => {
          rendered.push(runnerState(2, false, { ...input, prior: current }))
          return {}
        },
        createStackWith: async ({ program }) => ({
          exportStack: async () => ({ deployment: { resources: reads++ ? current : before } }),
          up: async options => { await program(); message = options.message },
          setAllConfig: async () => {}, info: async () => ({ message, result: 'succeeded' }),
          preview: async () => assert.fail(), refresh: async () => assert.fail(), destroy: async () => assert.fail(),
        }),
      })
      if (change === 'removed') {
        assert.equal(result, 0, logs.join('\n'))
        const boot = rendered.at(-1)
        assert.ok(boot, 'Expected a rendered boot checkpoint')
        const kept = resourceNamed(boot, vm.name)
        assert.equal(startupMetadata(kept)['startup-script'], startupMetadata(vm)['startup-script'])
        assert.ok(kept.dependencies?.includes(resourceNamed(boot, 'RunnerArtifactsRead').urn))
        assert.match(startupMetadata(resourceNamed(boot, 'Runner'))['startup-script'], /RUNNER_TAG=/)
        assert.match(logs.join('\n'), /warning.*Runner-runner-2/i)
      } else {
        assert.equal(rendered.length, 0)
        assert.equal(result, 1)
      }
      assert.match(logs.join('\n'), /Runner-runner-2.*boxlite-data/)
      assert.ok(logs.join('\n').includes(field + '.attachedDisks'))
    })
  }
}

test('a combined preview retains the root disk boot script when both attachment lists are missing', async () => {
  const resources = runnerState(1, true)
  const vm = resourceNamed(resources, 'Runner')
  const metadata = startupMetadata(vm)
  const original = metadata['startup-script']
  Reflect.deleteProperty(metadata, 'startup-script')
  assert.ok(vm.inputs && vm.outputs)
  vm.inputs.metadataStartupScript = protectedValue(original)
  delete vm.inputs.attachedDisks
  vm.outputs.attachedDisks = []
  const logs: string[] = []
  let planned: Checkpoint = []
  const code = await pulumiDeploy({
    components: 'api+runner', intent: 'diff', config, scope, identity, state: { bucket: 'fixture' },
    stageEnvironment: { PULUMI_CONFIG_PASSPHRASE: 'fixture' }, log: line => logs.push(line),
    programWith: input => async () => {
      planned = runnerState(1, false, { ...input, prior: resources })
      return {}
    },
    createStackWith: async ({ program }) => ({
      exportStack: async () => ({ deployment: { resources } }), setAllConfig: async () => {}, info: async () => undefined,
      preview: async () => { await program() },
      up: async () => assert.fail(), refresh: async () => assert.fail(), destroy: async () => assert.fail(),
    }),
  })
  assert.equal(code, 0, logs.join('\n'))
  assert.match(logs.join('\n'), /warning.*Runner.*boxlite-data/i)
  assert.doesNotMatch(logs.join('\n'), /publish the candidate startup script/)
  assert.equal(startupMetadata(resourceNamed(planned, vm.name))['startup-script'], original)
  assert.ok(resourceNamed(planned, vm.name).dependencies?.includes(resourceNamed(planned, 'RunnerArtifactsRead').urn))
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
      const runners = runnerState(1)
      const vm = resourceNamed(runners, 'Runner')
      const disk = dataAttachment(vm, intent === 'diff' ? 'inputs' : 'outputs')
      if (components === 'api') disk.source += '-replacement'
      else disk.source = `https://${intent === 'diff' ? 'www' : 'compute'}.googleapis.com/compute/v1/${disk.source}`
      const field = intent === 'diff' ? 'inputs' : 'outputs'
      const record = vm[field]
      assert.ok(record)
      Object.assign(record, { attachedDisks: protectedValue([dataAttachment(vm, field)]) })
      const resources = [...apiState(), ...runners]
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
            ...(intent === 'deploy' && components !== 'api' ? { stageAgents: () => true } : {}),
            createStackWith: async (input) => {
              assert.equal(input.selectOnly, components === 'api+runner' ? undefined : true)
              return {
                info: async () => undefined,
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
      assert.equal(calls.length, components === 'runner' || (components === 'api+runner' && intent === 'deploy') ? 2 : 1)
      const [first, second] = calls
      assert.ok(first)
      if (components === 'runner') {
        assert.ok(second)
        const expected = intent === 'diff' ? componentTargets({ components, app, stage, resources, environment: {} }) : []
        assert.deepEqual(new Set(second.options.target), new Set([
          ...expected,
          ...resources.filter(r => r.type.endsWith(':Instance')).map(r => r.urn).sort(),
          prefix + 'gcp:storage/bucketIAMMember:BucketIAMMember::RunnerArtifactsRead*',
        ]))
        assert.equal(second.method, intent)
        assert.equal(second.options.targetDependents, false)
      }
      assert.equal(first.method, intent)
      const actual = first.options
      if (components === 'api+runner') assert.equal(actual.target, undefined)
      else {
        assert.deepEqual(actual.target, componentTargets({ components, app, stage, resources, environment: {} }))
        assert.equal(actual.targetDependents, false)
        const discovery = resources.find((r) => r.urn.endsWith('::SecretServerRunnerRegistry'))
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

test('API updates require a consistent installed Runner across all fleet zones', async () => {
  const a = region + '-a'
  const b = region + '-b'
  const runnerZones = new Map([['Runner', a], ['Runner-runner-2', a], ['Runner-runner-3', b]])
  const previous = runnerState(3, true, { runnerZones })
  const released = runnerState(3, false, { runnerZones })
  const fleet = (resource: DeployedResource) => resource.urn.endsWith('::RunnerBinaryFleet-' + b)
  const grant = (resource: DeployedResource) => resource.urn.endsWith('::RunnerArtifactsRead')
  const conflicts = [
    previous.filter(resource => !fleet(resource)),
    [...previous.filter(resource => !fleet(resource)), ...released.filter(fleet)],
    previous.map(resource => fleet(resource) ? { ...resource, inputs: { ...resource.inputs, description: 'unknown' } } : resource),
    previous.filter(resource => !grant(resource)),
  ]
  for (const records of [previous, released, ...conflicts]) {
    let selected: ProgramInput['installedRunner']
    let reads = 0
    const logs: string[] = []
    const result = await pulumiDeploy({
      components: 'api', intent: 'deploy', config, scope, identity, state: { bucket: 'test-state' },
      stageEnvironment: { RUNNERS: '3', PULUMI_CONFIG_PASSPHRASE: 'test' },
      log: line => logs.push(line),
      programWith: ({ installedRunner }) => async () => {
        assert.ok(records === previous || records === released, 'workload program ran with ambiguous Runner state')
        selected = installedRunner
        return {}
      },
      createStackWith: async ({ program }) => ({
        exportStack: async () => ({ deployment: { resources: [...apiState(), ...(reads++ ? records : previous)] } }),
        info: async () => undefined,
        setAllConfig: async () => {}, up: program, preview: program, destroy: program, refresh: program,
      }),
    })
    if (records === previous || records === released) {
      assert.equal(result, 0, logs.join('\n'))
      assert.deepEqual(selected, records === previous ? { kind: 'build', version: '1.2.3', ref: 'a'.repeat(40) } : { kind: 'release', version: '1.2.3' })
    } else {
      assert.equal(result, 1)
      assert.match(logs.join('\n'), /--components api\+runner/)
    }
  }
})

function checkpointOutputs(resources: Checkpoint, name: string) {
  const { outputs } = resourceNamed(resources, name)
  assert.ok(outputs, `Missing checkpoint outputs for ${name}`)
  return outputs
}

function apiPromotion() {
  const runner = { ...runnerPins, tag: 'v1.2.3', sha: 'a'.repeat(40) }
  const pins = { tag: 'v1.2.4', sha: 'b'.repeat(40), images: allImages, runner }
  const stageEnvironment = { RUNNERS: '2', PULUMI_CONFIG_PASSPHRASE: 'test', BOXLITE_RELEASE_DIGESTS: JSON.stringify(pins) }
  const installed = resolveRunnerBinary({ environment: { ...stageEnvironment, VERSION: runner.tag }, configRoot: config.root })
  const a = region + '-a', b = region + '-b'
  const runnerZones = new Map([['Runner', a], ['Runner-runner-2', b]])
  const resources = runnerState(2, false, { installed, runnerZones })
  const hosts = resources.filter(r => r.type.endsWith('/instance:Instance')).map(({ inputs, outputs }, index) => {
    assert.ok(outputs?.name && inputs?.zone && inputs.labels, 'Expected a named Runner with a zone and labels')
    const id = String(100 + index)
    outputs.instanceId = id
    return { id, name: outputs.name, labels: { ...inputs.labels }, zone: inputs.zone, status: 'RUNNING' }
  })
  const assignments = resources.filter(r => r.type.endsWith('/osPolicyAssignment:OsPolicyAssignment')).map(({ inputs, outputs }) => {
    assert.ok(outputs?.name && outputs.revisionId && inputs?.instanceFilter, 'Expected a scoped Runner policy revision')
    return { ...structuredClone(inputs), name: outputs.name, revisionId: outputs.revisionId }
  })
  const [canary, peer] = hosts
  const [canaryPolicy, fleetPolicy] = assignments
  assert.ok(canary && peer && canaryPolicy && fleetPolicy, 'Expected two Runner hosts and two policies')
  const events: string[] = []
  const logs: string[] = []
  const state = { resources, hosts, assignments, events, logs, pins, afterConfig() {}, afterFleetReport() {},
    canaryTime: Date.now(), canaryState: 'COMPLIANT' }
  const runGcloud = (command: string, args: string[]) => {
    assert.equal(command, 'gcloud')
    const ok = (value: unknown) => ({ ok: true, status: 0, stderr: '', stdout: typeof value === 'string' ? value : JSON.stringify(value) })
    if (args[1] === 'instances') return ok(hosts)
    if (args[1] === 'regions') return ok({ zones: [a, b] })
    const zone = args.find(arg => arg.startsWith('--location='))?.slice('--location='.length)
    assert.ok(zone, 'Missing policy location')
    const local = assignments.filter(policy => policy.location === zone)
    if (args[3] === 'list') return ok(local.map(({ name }) => ({ name })))
    const policy = local.find(p => p.name === args[4])
    assert.ok(policy, `Missing policy ${args[4]} in ${zone}`)
    if (args[2] === 'os-policy-assignments') return ok(args.includes('--format=json') ? policy : policy.revisionId)
    assert.equal(args[2], 'os-policy-assignment-reports')
    const isCanary = zone === a
    if (!isCanary) state.afterFleetReport()
    return ok({ osPolicyAssignment: '/' + policy.name + '@' + policy.revisionId,
      updateTime: new Date(isCanary ? state.canaryTime : Date.now()).toISOString(),
      osPolicyCompliances: [{ osPolicyId: 'runner-enrolled-binary', complianceState: isCanary ? state.canaryState : 'COMPLIANT' }] })
  }
  const deploy = () => pulumiDeploy({
    components: 'api', intent: 'deploy', config, scope, identity, state: { bucket: 'test-state' },
    stageEnvironment: { ...stageEnvironment, BOXLITE_RELEASE_DIGESTS: JSON.stringify(pins) },
    log: line => logs.push(line), runGcloud,
    lookupPolicyRevision: (name, location) => assignments.find(p => p.name === name && p.location === location)?.revisionId ?? '',
    waitForCompliance: request => {
      assert.deepEqual(request.release, { tag: runner.tag, pins: { ...runnerPins, sha: runner.sha } })
      assert.equal(request.targets.length, 1)
      const result = waitForPolicyCompliance({ ...request, run: runGcloud, sleep() {}, deadlineSeconds: 30 })
      events.push('verified')
      return result
    },
    programWith: ({ installedRunner }) => async () => {
      events.push('apply')
      assert.deepEqual(installedRunner, { kind: 'release', version: '1.2.3' })
      return {}
    },
    createStackWith: async ({ program }) => ({
      exportStack: async () => ({ deployment: { resources: [...apiState(), ...state.resources] } }),
      info: async () => undefined,
      setAllConfig: async () => { events.push('config'); state.afterConfig() },
      up: program, preview: program, destroy: program, refresh: program,
    }),
  })
  return { state, deploy, canary, peer, canaryPolicy, fleetPolicy }
}

test('scoped API promotion verifies the released fleet before Pulumi writes', async () => {
  const { state, deploy } = apiPromotion()
  state.pins.runner.tag = 'v1.2.4'
  await assert.rejects(deploy(), /Invalid release candidate pins/)
  state.pins.runner.tag = 'v1.2.3'
  assert.equal(await deploy(), 0, state.logs.join('\n'))
  assert.deepEqual(state.events, ['verified', 'verified', 'config', 'apply'])
})

test('promotion reconciles live GCE hosts and assignments with the checkpoint before configuration', async t => {
  for (const change of ['extra host', 'missing host', 'new instance', 'wrong label', 'wrong zone', 'missing policy', 'orphan policy', 'filter', 'live revision']) {
    await t.test(change, async () => {
      const { state, deploy, canary, peer, canaryPolicy, fleetPolicy } = apiPromotion()
      const { hosts, assignments, events } = state
      switch (change) {
        case 'extra host': hosts.push({ ...canary, name: canary.name + '-extra' }); break
        case 'missing host': hosts.pop(); break
        case 'new instance': canary.id = '999'; break
        case 'wrong label': canary.labels['boxlite-runner'] = 'other'; break
        case 'wrong zone': peer.zone = canary.zone; break
        case 'missing policy': assignments.pop(); break
        case 'orphan policy': assignments.push({ ...fleetPolicy, location: canary.zone }); break
        case 'filter': canaryPolicy.instanceFilter = { ...canaryPolicy.instanceFilter, all: true }; break
        case 'live revision': canaryPolicy.revisionId = 'outside'; break
      }
      await assert.rejects(deploy(), /fleet|assignments?|revision|policy|digests/i)
      assert.deepEqual(events, [])
    })
  }
})

test('the last batch cannot mask a changed canary report', async t => {
  for (const change of ['stale', 'noncompliant']) await t.test(change, async () => {
    const { state, deploy } = apiPromotion()
    state.afterFleetReport = () => {
      if (change === 'stale') state.canaryTime -= 91 * 60_000
      else state.canaryState = 'NON_COMPLIANT'
    }
    await assert.rejects(deploy(), /compliant|stale|expired/i)
    assert.ok(!state.events.includes('config'))
  })
})

test('the API program checks the same release, hosts and policy revisions again', async t => {
  for (const change of ['different release', 'changed checkpoint and live revision', 'live revision', 'extra host', 'replaced host', 'new zone']) {
    await t.test(change, async () => {
      const { state, deploy, canary, peer, canaryPolicy, fleetPolicy } = apiPromotion()
      state.afterConfig = () => {
        const { hosts, resources } = state
        if (change === 'different release') {
          for (const policy of resources.filter(r => r.name.startsWith('RunnerBinary'))) {
            assert.ok(policy.inputs)
            policy.inputs.description = 'BoxLite runner binary 1.2.4'
          }
        } else if (change === 'extra host') hosts.push({ ...canary, name: canary.name + '-extra' })
        else if (change === 'replaced host') {
          canary.id = '999'
          checkpointOutputs(resources, 'Runner').instanceId = canary.id
        } else if (change === 'new zone') {
          const next = canary.zone
          peer.zone = next
          fleetPolicy.location = next
          state.resources = runnerState(2, false, { runnerZones: new Map([['Runner', next], ['Runner-runner-2', next]]) })
          checkpointOutputs(state.resources, 'Runner').instanceId = canary.id
          checkpointOutputs(state.resources, 'Runner-runner-2').instanceId = peer.id
        } else {
          canaryPolicy.revisionId = 'changed'
          if (change !== 'live revision') checkpointOutputs(resources, 'RunnerBinary').revisionId = 'changed'
        }
      }
      assert.equal(await deploy(), 1, state.logs.join('\n'))
      assert.deepEqual(state.events, ['verified', 'verified', 'config'])
      assert.match(state.logs.join('\n'), /revision|fleet|changed|Invalid release candidate pins/i)
    })
  }
})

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
  ['API preview after a GCS build', 'api', oldImages, runnerPins, undefined],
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
    const targetStage = components === 'runner' ? stage : 'stage'
    const stageScope = { ...scope, stage: targetStage }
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
            ? JSON.stringify({ address: `projects/${project}/secrets/${key}/versions/1` })
            : 'fixture',
        ]),
      ),
      BOXLITE_IMAGE_TAG: `${tag}-${sha}`,
      VERSION: tag,
      RUNNERS: '1',
      DEFAULT_RUNNER_NAME: 'default',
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
      const [api] = imported
      assert.ok(api)
      assert.match(api, /^api=/)
      const copied = readFileSync(join(directory, 'copy-args'), 'utf8').trimEnd().split('\n')
      assert.equal(copied.at(-1), 'ghcr.io/boxlite-ai/boxlite/api@' + pins.images.api)
      assert.equal(copied[copied.indexOf('--tag') + 1], api.slice(4))
      importedAddress = api.slice(4).replace(':' + pins.images.api.replace(':', '-'), '@' + pins.images.api)
    }
    const apiResources = apiState().map(r => ({ ...r, urn: r.urn.replace(prefix, `urn:pulumi:${stageScope.stage}::${app}::`) }))
    const initial = [...runnerState(1, false, { targetStage }), ...apiResources]
    const buildInstalled = label === 'API preview after a GCS build' || intent === 'deploy'
    const resources = [...runnerState(1, buildInstalled, { targetStage }), ...apiResources]
    let reads = 0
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
          if (components === 'api') {
            assert.equal(inputs.runnerBinary.transport, buildInstalled ? 'gcs' : 'https', 'use the installed Runner transport')
            assert.equal(inputs.runnerBinary.identity, buildInstalled ? '1.2.3+' + 'a'.repeat(40) : '1.2.3')
            assert.equal(inputs.runnerBinary.release?.pins, undefined, 'API candidate pins belong to its images')
            const evaluated = runnerState(1, false, { targetStage, installed: inputs.runnerBinary })
            const vm = resourceNamed(evaluated, 'Runner')
            assert.equal(vm.options.dependsOn.some((resource: any) => unwrap(resource.id) === 'RunnerArtifactsRead'), buildInstalled)
            assert.equal(addresses.api, importedAddress)
            assert.ok(addresses['secret-server'], 'the inline program still declares untargeted services')
          } else if (components === 'api+runner') {
            for (const [artifact, digest] of Object.entries(allImages))
              assert.ok(addresses[artifact].endsWith('@' + digest))
          }
          if (components !== 'api') assert.deepEqual(inputs.runnerBinary.release?.pins, { ...pins.runner, sha })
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
        let operation = 0
        const execute = async (options: { target?: string[]; targetDependents?: boolean }) => {
          if (components === 'runner') {
            const policies = resources.filter((r) => r.type === 'gcp:osconfig/osPolicyAssignment:OsPolicyAssignment')
            const first = operation++ === 0
            const hosts = resources.filter(r => r.type.endsWith(':Instance'))
            assert.deepEqual(new Set(options.target), new Set([
              ...(first || intent === 'diff' ? policies.map(r => r.urn) : []),
              ...(first ? [] : hosts.map(r => r.urn)),
              prefix + 'gcp:storage/bucketIAMMember:BucketIAMMember::RunnerArtifactsRead*',
            ]))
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
            resources: reads++ === 0 ? initial : resources,
            pending_operations: pendingDisk ? [{ resource: resources.find(r => r.urn.endsWith('::gcp:compute/disk:Disk::RunnerData')) ?? assert.fail('missing RunnerData disk') }] : [],
          } }),
          info: async () => undefined,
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
  const dev2 = build.stages.dev2 ?? assert.fail('Missing dev2 build configuration')
  for (const stage of ['dev', 'stage', 'prod']) {
    const resolve = (images: Record<string, string>) => gcpImages({
      stage,
      region,
      project,
      config: { ...build, stages: { [stage]: dev2 } },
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
        info: async () => undefined,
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

test('B2000 refuses to silently reuse a different stage runner or shrink a live fleet', () => {
  const stage = 'stage'
  const fleet = runnerFleetFrom({ environment: { RUNNERS: '7' }, app, stage })
  const defaultZone = 'us-east1-b'
  const instance = (name: string, machineType: string) => ({
    type: 'gcp:compute/instance:Instance',
    urn: `urn:pulumi:${stage}::${app}::gcp:compute/instance:Instance::${name}`,
    inputs: { zone: defaultZone, machineType },
  })
  const plan = (resources: DeployedResource[]) =>
    runnerZonesFromState({ app, stage, region: 'us-east1', defaultZone, resources, fleet })
  const correct = instance('Runner', 'n4d-standard-96')
  assert.equal(plan([]).get('Runner'), defaultZone)
  assert.equal(plan([correct]).get('Runner'), defaultZone)
  assert.throws(() => plan([instance('Runner', 'n4-standard-16')]), /n4d-standard-96/)
  assert.throws(() => plan([correct, instance('Runner-runner-2', 'n4d-standard-96')]), /single runner/)
})

test('scale-out pins recorded VM and disk zones across subsequent defaults and policy updates', () => {
  const original = scope.zone
  assert.ok(original)
  const next = region + '-c'
  const last = region + '-a'
  function plan(count: number, defaultZone: string, resources: DeployedResource[]) {
    const fleet = runnerFleetFrom({ environment: { RUNNERS: String(count) }, app, stage })
    const zones = runnerZonesFromState({ app, stage, region, defaultZone, resources, fleet })
    return runnerState(count, false, { runnerZones: zones })
  }
  const before = plan(2, original, [])
  const added = plan(3, next, before)
  const retry = added.filter(r => r.name !== 'Runner-runner-3')
  const final = plan(4, last, retry)
  const inputs = (name: string) => resourceNamed(final, name).inputs as any
  for (const [suffix, zone] of [['', original], ['-runner-2', original], ['-runner-3', next], ['-runner-4', last]]) {
    assert.equal(inputs('Runner' + suffix).zone, zone)
    assert.equal(inputs('RunnerData' + suffix).zone, zone)
    assert.match(inputs('Runner' + suffix).metadata['startup-script'], new RegExp('GCP_ZONE=' + zone))
  }
  const targets = componentTargets({ components: 'runner', app, stage, resources: final, environment: { RUNNERS: '4' } })
  for (const policy of final.filter(r => r.type.includes('OsPolicyAssignment'))) {
    assert.ok(targets.includes(policy.urn))
    const members = policy.inputs?.instanceFilter?.inclusionLabels
    assert.ok(members)
    for (const { labels } of members) {
      const vm = final.find(r => r.type.endsWith(':Instance') && r.inputs?.labels?.['boxlite-runner'] === labels['boxlite-runner'])
      assert.ok(vm?.inputs?.zone)
      assert.equal(policy.inputs?.location, vm.inputs.zone)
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
    resources, pending_operations: [{ resource: resourceNamed(resources, name) }],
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
        assert.ok(readResources)
        observed = await readResources()
        return {}
      },
      createStackWith: async ({ program }) => ({
        info: async () => undefined,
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
  const policies = (secondZone: string) => runnerState(3, false, { runnerZones: new Map([
    ['Runner', b], ['Runner-runner-2', secondZone], ['Runner-runner-3', b],
  ]) }).filter(resource => resource.type.endsWith(':OsPolicyAssignment') && resource.inputs?.location === b)
  const before = policies(a).find(resource => resource.name !== 'RunnerBinary')
  const after = policies(b).find(resource => resource.name !== 'RunnerBinary')
  assert.ok(before && after)
  assert.equal(after.urn, before.urn)
  assert.equal(after.name, 'RunnerBinaryFleet-' + b)
  assert.deepEqual(after.inputs?.instanceFilter?.inclusionLabels?.map(entry => entry.labels['boxlite-runner']), [
    'runner-2', 'runner-3',
  ])
})

test('the legacy fleet name follows its recorded location for one full migration', () => {
  const a = 'us-east5-a'
  const b = 'us-east5-b'
  const zones = new Map([['Runner', a], ['Runner-runner-2', b], ['Runner-runner-3', a]])
  const policy = (resources: Checkpoint, zone: string) => resourceNamed(resources, 'RunnerBinaryFleet-' + zone)
  const fresh = runnerState(3, false, { runnerZones: zones })
  const original = policy(fresh, a)
  const old = { ...original, urn: original.urn.slice(0, -('-' + a).length) }
  const checkpoint = fresh.map(resource => resource === original ? old : resource)
  const migrated = runnerState(3, false, { runnerZones: zones, prior: checkpoint })
  assert.deepEqual(policy(migrated, a).options.aliases, [{ name: 'RunnerBinaryFleet' }])
  assert.deepEqual(policy(migrated, b).options.aliases, [])
  assert.deepEqual(resourceNamed(migrated, 'RunnerBinary').options.aliases, [])
  assert.deepEqual(policy(migrated, a).inputs, original.inputs)
  assert.equal(policy(migrated, a).inputs?.location, a)

  const repeated = runnerState(3, false, { runnerZones: zones, prior: migrated })
  assert.deepEqual(policy(repeated, a).options.aliases, [])
  const withoutA = runnerState(2, false, { runnerZones: zones, prior: checkpoint })
  assert.ok(!withoutA.some(r => r.name === 'RunnerBinaryFleet-' + a))
  assert.deepEqual(policy(withoutA, b).options.aliases, [])
  assert.equal(policy(withoutA, b).urn, policy(fresh, b).urn)
  assert.throws(() => legacyFleetZoneFromState(app, stage, [...fresh, old]), /Conflicting fleet assignment/)
  assert.throws(() => legacyFleetZoneFromState(app, stage, [{ ...old, inputs: {} }]), /Missing recorded location/)
  assert.equal(legacyFleetZoneFromState(app, stage, [{ ...old, delete: true }]), undefined)
})

test('new Runner VMs publish their host-specific build in mutable startup metadata', () => {
  const records = runnerState(2, true)
  for (const vm of records.filter(r => r.type.endsWith(':Instance'))) {
    const inputs = vm.inputs as any
    const script = inputs.metadata?.['startup-script']
    assert.equal(typeof script, 'string', 'new Runner needs mutable startup metadata')
    assert.ok(script.includes('a'.repeat(40)))
    assert.ok(script.includes('BOXLITE_RUNNER_NAME=' + inputs.labels['boxlite-runner']))
    assert.equal(inputs.metadataStartupScript, undefined)
    assert.equal(vm.options.protect, true)
    assert.equal(inputs.deletionProtection, true)
  }
})

test('adoption preserves each old boot script and keeps the grant through boot publication', () => {
  const build = runnerState(2, true)
  const legacy = build.map(r => {
    if (!r.type.endsWith(':Instance')) return r
    const inputs = r.inputs as any
    const { ['startup-script']: boot, ...metadata } = inputs.metadata
    return { ...r, inputs: { ...inputs, metadata, metadataStartupScript: protectedValue(boot) } }
  })
  const policy = runnerState(2, false, { prior: legacy, phase: 'policy' })
  assert.ok(policy.some(r => r.name === 'RunnerArtifactsRead'), 'old VM scripts still require their read grant')
  for (const vm of policy.filter(r => r.type.endsWith(':Instance'))) {
    const old = (resourceNamed(legacy, vm.name).inputs as any).metadataStartupScript
    assert.equal((vm.inputs as any).metadata['startup-script'], JSON.parse(old.plaintext))
    assert.ok(vm.options.ignoreChanges.includes('advancedMachineFeatures'))
    assert.ok(vm.options.dependsOn.some((dep: any) => dep.urn.endsWith('::RunnerArtifactsRead')))
  }
  const released = runnerState(2, false, { prior: policy, phase: 'boot' })
  assert.ok(released.some(r => r.name === 'RunnerArtifactsRead'), 'boot publication cannot retire the grant before confirmation')
  for (const vm of released.filter(r => r.type.endsWith(':Instance'))) {
    assert.ok(!(vm.inputs as any).metadata['startup-script'].includes('a'.repeat(40)))
  }
})

test('API-only retains the grant edges of VMs awaiting new boot metadata', () => {
  const old = runnerState(2, true)
  const release = runnerState(2)
  const mixed = release.map(r => r.name === 'Runner' ? resourceNamed(old, r.name) : r)
  const api = runnerState(2, false, { prior: mixed, phase: 'api' })
  assert.ok(api.some(r => r.name === 'RunnerArtifactsRead'), 'API evaluation dropped an existing VM prerequisite')
  for (const r of api.filter(r => r.type.endsWith(':Instance') || r.type.endsWith(':OsPolicyAssignment'))) {
    assert.equal(r.options.dependsOn.some((dep: any) => dep.urn.endsWith('::RunnerArtifactsRead')), r.name === 'Runner' || r.type.endsWith(':OsPolicyAssignment'))
  }
})

// Model a checkpoint from a release without agent policies for the grant retirement tests.
function legacyRelease(resources: Checkpoint, keepGrant: boolean) {
  for (const policy of resources.filter(r => r.type.endsWith(':OsPolicyAssignment'))) {
    const inputs = policy.inputs as any
    inputs.osPolicies = inputs.osPolicies.filter((p: { id: string }) => !['runner-opencode', 'runner-codex'].includes(p.id))
    policy.dependencies = policy.dependencies?.filter(urn => !urn.endsWith('::RunnerArtifactsRead'))
  }
  return keepGrant ? resources : resources.filter(r => r.name !== 'RunnerArtifactsRead')
}

function reportStartup(checkpoint: () => Checkpoint, hosts: string[], blocked = false) {
  return {
    waitForCompliance: (request: Parameters<typeof waitForPolicyCompliance>[0]) => {
      assert.ok(checkpoint().some(r => r.name === 'RunnerArtifactsRead'))
      const policy = checkpoint().find(p => p.outputs?.name === request.assignment)
      assert.ok(policy)
      const binary = (policy.inputs as any).osPolicies[0]
      const { validate, enforce } = binary.resourceGroups[0].resources.find((r: { id: string }) => r.id === 'swap-binary').exec
      for (const script of [validate.script, enforce.script]) {
        assert.match(script, /google-startup-scripts\.service/)
        assert.match(script, /ALLOW_DOWNGRADE=""/)
      }
      assert.equal(request.revision, 'post-boot')
      return waitForPolicyCompliance({
        ...request, deadlineSeconds: 30, sleep: () => {},
        run: (_command, args) => {
          hosts.push(args.find(arg => arg.startsWith('--instance=')) ?? assert.fail('missing instance'))
          const revision = blocked ? 'fixture-revision' : request.revision
          const report = { osPolicyAssignment: 'assignments/' + request.assignment + '@' + revision,
            osPolicyCompliances: [{ osPolicyId: binary.id, complianceState: 'COMPLIANT' }] }
          return { ok: true, status: 0, stdout: JSON.stringify(report), stderr: '' }
        },
      })
    },
  }
}

test('Runner publication retries failures from recorded state and refuses an intervening writer', async () => {
  const grant = 'RunnerArtifactsRead'
  for (const failure of ['confirmation', 'reuse', 'policy', 'boot', 'intervening'] as const) {
    const previous = runnerState(2, true)
    // The previous release stored these per-host bytes under the creation-time field.
    let checkpoint = previous.map(r => {
      if (!r.type.endsWith(':Instance')) return r
      const input = r.inputs as any
      const { ['startup-script']: boot, ...metadata } = input.metadata
      return { ...r, inputs: { ...input, metadata, metadataStartupScript: boot } }
    })
    let error: string | undefined = failure
    let message: string | undefined
    let desired = checkpoint
    const calls: string[] = []
    const hosts: string[] = []
    const publish = () => pulumiDeploy({
      ...reportStartup(() => checkpoint, hosts, error === 'confirmation'),
      lookupPolicyRevision: name => checkpoint.find(r => r.outputs?.name === name)?.outputs?.revisionId ?? assert.fail('missing revision'),
      components: 'runner', intent: 'deploy', config, scope, identity, state: { bucket: 'fixture' },
      stageEnvironment: { RUNNERS: '2', PULUMI_CONFIG_PASSPHRASE: 'fixture' }, log: () => {},
      programWith: ({ phase, readResources }) => async () => {
        assert.ok(readResources)
        desired = legacyRelease(runnerState(2, false, { prior: await readResources(), phase }), phase !== 'retire-grant')
        if (phase === 'confirm-startup' && error !== 'reuse') {
          for (const policy of desired) if (policy.outputs) policy.outputs.revisionId = 'post-boot'
        }
        return {}
      },
      createStackWith: async ({ program }) => ({
        setAllConfig: async () => {}, exportStack: async () => ({ deployment: { resources: checkpoint } }),
        info: async () => ({ message: error === 'intervening' ? 'another rollout' : message, result: 'succeeded' }),
        up: async (options) => {
          const targets = options.target
          assert.ok(targets)
          const policy = targets.some(urn => urn.endsWith('::RunnerBinary'))
          calls.push(policy ? 'policy' : 'boot')
          await program()
          if (policy && error === 'policy') throw new Error('fixture assignment failure')
          for (const target of targets) {
            const urn = target.replace(/\*$/, '')
            const selected = desired.find(r => r.urn === urn)
            if (!policy && error === 'boot' && urn.endsWith('::Runner-runner-2')) throw new Error('fixture metadata failure')
            checkpoint = checkpoint.filter(r => r.urn !== urn)
            if (selected) checkpoint.push(selected)
          }
          message = options.message
        },
        preview: async () => assert.fail(), refresh: async () => assert.fail(), destroy: async () => assert.fail(),
      }),
    })
    assert.equal(await publish(), 1, 'a failed rollout must not report success')
    assert.ok(checkpoint.some(r => r.name === grant), 'keep access while old boot scripts remain')
    assert.deepEqual(calls, failure === 'policy' ? ['policy'] :
      failure === 'confirmation' || failure === 'reuse' ? ['policy', 'boot', 'policy'] : ['policy', 'boot'])
    hosts.length = 0
    error = undefined
    assert.equal(await publish(), 0, 'retry must finish from the last checkpoint')
    assert.ok(!checkpoint.some(r => r.name === grant))
    assert.deepEqual(hosts, runnerFleetFrom({ environment: { RUNNERS: '2' }, app, stage }).map(slot => '--instance=' + slot.nameTag))
    for (const vm of checkpoint.filter(r => r.type.endsWith(':Instance'))) {
      const script = (vm.inputs as any).metadata['startup-script']
      assert.ok(typeof script === 'string' && script.includes('RUNNER_TAG='), 'retry must publish the release boot script')
      assert.equal(vm.inputs?.metadataStartupScript, undefined)
    }
  }
})

test('a combined preview adopts only existing legacy VMs before planning scale-out', async () => {
  const existing = runnerState(1, true)
  const vm = resourceNamed(existing, 'Runner')
  const input = vm.inputs as any
  const { ['startup-script']: script, ...metadata } = input.metadata
  vm.inputs = { ...input, metadata, metadataStartupScript: script }
  const calls: (string[] | undefined)[] = []
  const logs: string[] = []
  const code = await pulumiDeploy({
    components: 'api+runner', intent: 'diff', config, scope, identity, state: { bucket: 'fixture' },
    stageEnvironment: { RUNNERS: '2', PULUMI_CONFIG_PASSPHRASE: 'fixture' }, log: line => logs.push(line),
    programWith: () => async () => ({}),
    createStackWith: async ({ program }) => ({
      info: async () => undefined, setAllConfig: async () => {}, exportStack: async () => ({ deployment: { resources: existing } }),
      preview: async options => { calls.push(options.target); await program() },
      up: async () => assert.fail(), destroy: async () => assert.fail(), refresh: async () => assert.fail(),
    }),
  })
  assert.equal(code, 0, logs.join('\n'))
  assert.deepEqual(calls, [[vm.urn], undefined])
  assert.ok(logs.some(line => line.includes('After adoption') && line.includes(vm.urn)))
})

test('build-to-release preview includes all checkpoint consumers needed to retire the read grant', async () => {
  const resources = runnerState(1, true)
  const grant = resourceNamed(resources, 'RunnerArtifactsRead').urn
  const consumers = resources.filter(r => r.dependencies?.includes(grant)).map(r => r.urn)
  const previews: string[][] = []
  assert.equal(await pulumiDeploy({ components: 'runner', intent: 'diff', config, scope, identity,
    state: { bucket: 'fixture' }, stageEnvironment: { PULUMI_CONFIG_PASSPHRASE: 'fixture' }, log: () => {},
    createStackWith: async () => ({
      exportStack: async () => ({ deployment: { resources } }), setAllConfig: async () => {}, info: async () => undefined,
      preview: async ({ target }) => {
        assert.ok(target)
        previews.push(target)
      },
      up: async () => assert.fail(),
      refresh: async () => assert.fail(), destroy: async () => assert.fail(),
    }),
  }), 0)
  assert.ok(consumers.length >= 2)
  assert.ok(previews.some(targets => targets.includes(grant + '*') && consumers.every(urn => targets.includes(urn))),
    'Pulumi cannot preview grant removal while an old policy or VM still holds an untargeted edge')
})

test('an out-of-band OS Config revision change stops boot publication', async () => {
  const resources = runnerState(1)
  const policy = resourceNamed(resources, 'RunnerBinary')
  Object.assign(policy, { outputs: { name: (policy.inputs as any).name,
    location: policy.inputs?.location, revisionId: 'revision-A' } })
  let last = ''
  let bootPublished = false
  const reads: string[][] = []
  const result = await pulumiDeploy({ components: 'runner', intent: 'deploy', config, scope, identity,
    state: { bucket: 'fixture' }, stageEnvironment: { PULUMI_CONFIG_PASSPHRASE: 'fixture' }, log: () => {},
    lookupPolicyRevision: (name, zone) => { reads.push([name, zone]); return 'revision-B' },
    programWith: () => async () => ({}),
    createStackWith: async ({ program }) => ({
      exportStack: async () => ({ deployment: { resources } }), setAllConfig: async () => {},
      info: async () => ({ message: last, result: 'succeeded' }),
      up: async ({ message }) => {
        await program()
        if (last) bootPublished = true
        assert.ok(message)
        last = message
      },
      preview: async () => assert.fail(), refresh: async () => assert.fail(), destroy: async () => assert.fail(),
    }),
  })
  assert.deepEqual(reads, [[(policy.inputs as any).name, policy.inputs?.location]])
  assert.equal(bootPublished, false, 'stale boot metadata published after an out-of-band policy update')
  assert.equal(result, 1)
})

for (const managed of [true, false]) test(`combined rollout preserves boot inputs across a failed canary (managed agents: ${managed})`, async () => {
  const initial = runnerState(2, true)
  const boot = (resources: Checkpoint, name: string) => startupMetadata(resourceNamed(resources, name))['startup-script']
  let checkpoint = initial
  let attempted: typeof initial = []
  let failCanary = true
  let blocked = true
  const hosts: string[] = []
  let last = ''
  const phases: string[] = []
  const deploy = () => pulumiDeploy({ components: 'api+runner', intent: 'deploy', config, scope, identity,
    state: { bucket: 'fixture' }, stageEnvironment: { RUNNERS: '3', PULUMI_CONFIG_PASSPHRASE: 'fixture' },
    log: () => {}, ...reportStartup(() => checkpoint, hosts, blocked),
    lookupPolicyRevision: name => checkpoint.find(r => r.outputs?.name === name)?.outputs?.revisionId ?? assert.fail('missing revision'),
    programWith: ({ phase }) => async () => {
      assert.ok(phase)
      phases.push(phase)
      attempted = runnerState(3, false, { phase, prior: checkpoint })
      if (!managed) attempted = legacyRelease(attempted, phase !== 'retire-grant')
      if (phase === 'confirm-startup') {
        for (const policy of attempted) if (policy.outputs) policy.outputs.revisionId = 'post-boot'
      }
      return {}
    },
    createStackWith: async ({ program }) => ({
      exportStack: async () => ({ deployment: { resources: checkpoint } }), setAllConfig: async () => {},
      info: async () => ({ message: last, result: 'succeeded' }),
      up: async options => {
        await program()
        if (failCanary) throw new Error('injected canary failure')
        checkpoint = attempted
        assert.ok(options.message)
        last = options.message
      },
      preview: async () => assert.fail(), refresh: async () => assert.fail(), destroy: async () => assert.fail(),
    }),
  })
  assert.equal(await deploy(), 1)
  assert.ok(boot(attempted, 'Runner-runner-2') === boot(initial, 'Runner-runner-2'),
    'reboot during canary would install the candidate on an existing fleet VM')
  assert.match(boot(attempted, 'Runner-runner-3'), /RUNNER_TAG=/)
  assert.ok(attempted.some(r => r.name === 'RunnerArtifactsRead'))

  failCanary = false
  if (managed) {
    assert.equal(await deploy(), 0)
    assert.deepEqual(phases, ['full-policy', 'full-policy', 'boot'])
    const grant = resourceNamed(checkpoint, 'RunnerArtifactsRead').urn
    for (const policy of checkpoint.filter(r => r.type.endsWith(':OsPolicyAssignment'))) {
      assert.ok(policy.dependencies?.includes(grant))
    }
    for (const name of ['Runner', 'Runner-runner-2', 'Runner-runner-3']) assert.match(boot(checkpoint, name), /RUNNER_TAG=/)
    return
  }
  assert.equal(await deploy(), 1, 'a stale startup report must block grant retirement')
  assert.ok(checkpoint.some(r => r.name === 'RunnerArtifactsRead'))
  assert.deepEqual(phases, ['full-policy', 'full-policy', 'boot', 'confirm-startup'])
  blocked = false
  hosts.length = 0
  assert.equal(await deploy(), 0)
  assert.deepEqual(hosts, runnerFleetFrom({ environment: { RUNNERS: '3' }, app, stage }).map(slot => '--instance=' + slot.nameTag))
  assert.deepEqual(phases.slice(-4), ['full-policy', 'boot', 'confirm-startup', 'retire-grant'])
  for (const name of ['Runner', 'Runner-runner-2', 'Runner-runner-3']) assert.match(boot(checkpoint, name), /RUNNER_TAG=/)
  assert.ok(!checkpoint.some(r => r.name === 'RunnerArtifactsRead'))
})


function manualStage(t: TestContext) {
  const originalConfig = process.env.MSTAGE_CONFIG
  process.env.MSTAGE_CONFIG = environment.MSTAGE_CONFIG
  t.after(() => {
    if (originalConfig === undefined) delete process.env.MSTAGE_CONFIG
    else process.env.MSTAGE_CONFIG = originalConfig
  })
  const stageEnvironment: Record<string, string> = {
    RUNNERS: '2', VERSION: '1.2.3', BOXLITE_IMAGE_TAG: 'b'.repeat(40), DEFAULT_RUNNER_NAME: 'default', STACK_DOMAIN: 'dev.example.test',
    PROXY_DOMAIN: 'proxy.dev.example.test', PULUMI_CONFIG_PASSPHRASE: 'fixture',
  }
  for (const [group, keys] of Object.entries(config.envSelectGroup)) {
    for (const key of keys.filter(k => !config.envOptional[group]?.includes(k))) {
      stageEnvironment[key] ??= config.envSelectGroup.secret?.includes(key)
        ? JSON.stringify({ address: `projects/${project}/secrets/${key}/versions/1` }) : 'fixture'
    }
  }
  stageEnvironment.BOXLITE_RUNNER_ENV = JSON.stringify({ KRUN_USE_THP: '1' })
  return stageEnvironment
}

function manualStack(initial: Checkpoint, reuseRevision = false) {
  let checkpoint = initial
  let desired = initial
  let last = ''
  const writes: string[] = []
  const updates: string[][] = []
  let changedPolicy = false
  const adapter: Pick<PulumiDeployInput, 'programWith' | 'createStackWith' | 'lookupPolicyRevision'> = {
    lookupPolicyRevision: (name, location) => {
      const policy = checkpoint.find(r => r.outputs?.name === name && r.outputs?.location === location)
      const revision = policy?.outputs?.revisionId
      assert.ok(revision, `Missing revision for ${name} in ${location}`)
      return changedPolicy ? 'external-revision' : revision
    },
    programWith: options => async () => {
      assert.ok(options.readResources)
      const prior = await options.readResources()
      return gcpProgram({
        ...options,
        loadModules: async () => ({
          pulumi: { output, interpolate: undefined, jsonStringify: JSON.stringify, all: undefined, secret: output },
          gcp: {}, random: {}, cloudflare: {}, command: {}, kubernetes: {},
        }),
        deployStackWith: ({ inputs }) => {
          desired = runnerState(2, false, { prior, phase: options.phase, manualPolicy: options.manualPolicy,
            manualBoot: options.manualBoot, runnerEnv: unwrap(inputs.runnerEnvironment.BOXLITE_RUNNER_ENV), installed: inputs.runnerBinary })
          return {} as StackOutputs
        },
      })()
    },
    createStackWith: async ({ backendUrl, projectName, stackName, selectOnly, program }) => {
      assert.deepEqual([backendUrl, projectName, stackName, selectOnly], ['gs://test-state', app, stage, true])
      return {
        info: async () => ({ message: last, result: 'succeeded' }), setAllConfig: async () => {},
        exportStack: async () => ({ deployment: { resources: checkpoint } }),
        up: async ({ target, message }) => {
          await program()
          assert.ok(target && message)
          updates.push(target)
          for (const urn of target) {
            if (urn.endsWith('*') || urn.endsWith('::RunnerArtifactsRead')) {
              const grant = desired.find(r => r.name === 'RunnerArtifactsRead')
              checkpoint = checkpoint.filter(r => r.name !== 'RunnerArtifactsRead')
              if (grant) checkpoint.unshift(grant)
              continue
            }
            const entry = desired.find(r => r.urn === urn)
            assert.ok(entry, `Missing target ${urn}`)
            const { name } = entry
            if (entry.outputs) {
              entry.outputs.revisionId = (writes.includes('Runner') && !reuseRevision ? 'confirmed-' : 'published-') + name
            }
            checkpoint = checkpoint.map(r => r.urn === urn ? entry : r)
            writes.push(name)
          }
          last = message
        },
        preview: async () => assert.fail(), destroy: async () => assert.fail(), refresh: async () => assert.fail(),
      }
    },
  }
  return {
    adapter, writes, updates,
    get checkpoint() { return checkpoint },
    intervene() { last = 'competing mdeploy update' },
    changeLivePolicy() { changedPolicy = true },
  }
}

function canaryRecovery(identity: string, recover: boolean) {
  let canaryVersion = identity
  return {
    version: () => canaryVersion,
    reboot(script: string) {
      const version = script.match(/RUNNER_TAG='v([^']+)'/)?.[1] ?? script.match(/^installed_identity='([0-9.]+)\+/m)?.[1]
      assert.ok(version)
      canaryVersion = version
      assert.equal(canaryVersion, '1.2.3')
    },
    confirm(policy: Checkpoint[number], revision: string, logs: string[]) {
      let polls = 0
      const zone = policy.outputs?.location
      assert.ok(zone)
      waitForPolicyCompliance({
        targets: ['Runner'], assignment: policy.name, project, zone,
        identity, revision, osPolicies: [{ id: 'manual-policy' }], deadlineSeconds: 90,
        run: () => {
          const cached = ++polls === 1
          if (polls === 3 && recover) canaryVersion = identity
          const report = {
            osPolicyAssignment: 'assignments/' + policy.name + '@' + (cached ? 'published-' + policy.name : revision),
            osPolicyCompliances: [{ osPolicyId: 'manual-policy', complianceState: cached || canaryVersion === identity ? 'COMPLIANT' : 'NON_COMPLIANT' }],
          }
          return { ok: true, status: 0, stdout: JSON.stringify(report), stderr: '' }
        },
        sleep: () => {}, log: line => logs.push(line),
      })
    },
  }
}

type RolloutOptions = {
  extraPolicies?: NonNullable<ProgramInput['manualPolicy']>['osPolicies']
  from?: 'build' | 'release' | 'pinned'
  rollback?: 'recover' | 'reboot' | 'reuse'
  fault?: 'unknown boot script' | 'modified installer' | 'intervening writer' | 'stale preflight' | 'canary failure'
    | 'fleet confirmation' | 'writer before cleanup' | 'policy drift before cleanup'
}

async function manualRollout(t: TestContext, { from = 'build', rollback, fault, extraPolicies = [] }: RolloutOptions) {
  const stageEnvironment = manualStage(t)
  const publishedEnv = JSON.stringify({ KRUN_USE_THP: '0' })
  const publishedSuffix = (name: string) => `\n# local settings for ${name}\n`
  const pinned = from === 'pinned' ? resolveRunnerBinary({ configRoot: config.root, environment: {
    VERSION: '1.2.3', BOXLITE_RELEASE_DIGESTS: JSON.stringify({ tag: 'v1.2.3', sha: 'c'.repeat(40), runner: runnerPins }),
  } }) : undefined
  const deployed = runnerState(2, from === 'build', { installed: pinned, runnerEnv: publishedEnv })
  const initial = from === 'build' ? deployed : legacyRelease(deployed, false)
  const initialVMs = initial.filter(r => r.type.endsWith(':Instance'))
  for (const vm of initialVMs) {
    const metadata = startupMetadata(vm)
    metadata['startup-script'] += publishedSuffix(vm.name)
    if (vm.name === 'Runner-runner-2') {
      if (fault === 'unknown boot script') metadata['startup-script'] = '#!/bin/bash\ncustom script\n'
      if (fault === 'modified installer') {
        metadata['startup-script'] = metadata['startup-script'].replace('tar -xzf', 'export HOST_SETTING=1\ntar -xzf')
      }
    }
  }
  const originalBoots = initialVMs.map(vm => startupMetadata(vm)['startup-script'])
  const binary = resolveRunnerBinary({ configRoot: config.root, environment: { VERSION: '1.2.1' } })
  const stack = manualStack(initial, rollback === 'reuse')
  const canary = canaryRecovery(binary.identity, rollback === 'recover')
  const assignments = initial.filter(r => r.type.endsWith(':OsPolicyAssignment'))
  const logs: string[] = []
  const reports: string[] = []
  const grantAtConfirmation: boolean[] = []
  const batches = assignments.map((policy, i) => {
    const { name, location, revisionId } = policy.outputs ?? {}
    assert.ok(name && location && revisionId, `Incomplete assignment ${policy.name}`)
    return {
      resourceName: policy.name, name, zone: location,
      revision: fault === 'stale preflight' && i === 1 ? 'another-revision' : revisionId,
      osPolicies: [{ id: 'manual-policy', mode: 'ENFORCEMENT', resourceGroups: [] }, ...extraPolicies],
      rolloutPolicies: rollback ? [{ id: 'manual-policy', mode: 'ENFORCEMENT', description: 'first revision', resourceGroups: [] }, ...extraPolicies] : undefined,
      waitForCompliance: (revision: string) => {
        const afterBoot = stack.writes.includes('Runner')
        assert.equal(revision, (afterBoot ? 'confirmed-' : 'published-') + policy.name)
        if (rollback && !afterBoot && i === 1) {
          const vm = resourceNamed(stack.checkpoint, 'Runner')
          canary.reboot(startupMetadata(vm)['startup-script'])
        }
        if (afterBoot) {
          grantAtConfirmation.push(stack.checkpoint.some(r => r.name === 'RunnerArtifactsRead'))
          if (i === 0) canary.confirm(policy, revision, logs)
          if (i === 1 && fault === 'fleet confirmation') throw new Error('fleet still starting')
          if (i === 1 && fault === 'writer before cleanup') stack.intervene()
          if (i === 1 && fault === 'policy drift before cleanup') stack.changeLivePolicy()
        }
        reports.push(policy.name)
        if (fault === 'intervening writer') stack.intervene()
        if (fault === 'canary failure') throw new Error('canary non-compliant')
      },
    }
  })
  const batchesWithGrant = batches.map(batch => ({
    ...batch, rolloutPolicies: batch.osPolicies.map(policy => ({ ...policy, description: 'first revision' })),
  }))
  const manual = { binary, batches, batchesWithGrant }
  const result = await pulumiDeploy({
    components: 'runner', config, scope, identity, state: { bucket: 'test-state' },
    stageEnvironment, log: line => logs.push(line), manual, ...stack.adapter,
  })
  const { checkpoint, writes } = stack
  const vms = checkpoint.filter(r => r.type.endsWith(':Instance'))
  return { result, logs, reports, canary, checkpoint, writes, vms, batches, binary, originalBoots,
    updates: stack.updates, grantAtConfirmation, publishedEnv, publishedSuffix, policyNames: assignments.map(r => r.name) }
}

test('ordinary release keeps GCS access for in-flight startup scripts through both fresh host reports', async t => {
  const { result, logs, grantAtConfirmation, updates, policyNames, reports } = await manualRollout(t, { from: 'build' })
  assert.equal(result, 0, logs.join('\n'))
  assert.deepEqual(grantAtConfirmation, [true, true])
  assert.deepEqual(reports, [...policyNames, ...policyNames])
  assert.deepEqual(updates.at(-1), [prefix + 'gcp:storage/bucketIAMMember:BucketIAMMember::RunnerArtifactsRead'])
})

for (const from of ['build', 'release'] as const) {
  test(`manual Runner update from ${from} ensures artifact access for the deployed OpenCode policy`, async t => {
    const build = resourceNamed(runnerState(1, true, { targetStage: 'dev' }), 'RunnerBinary')
    const openCode = (build.inputs as any).osPolicies.find((policy: { id: string }) => policy.id === 'runner-opencode')
    assert.match(openCode.resourceGroups[0].resources[0].exec.enforce.script, /gs:\/\/test-artifacts\/runner\/opencode\//)

    const { result, logs, checkpoint, policyNames, vms, reports, grantAtConfirmation } =
      await manualRollout(t, { from, extraPolicies: [openCode] })
    assert.equal(result, 0, logs.join('\n'))
    assert.deepEqual(reports, [...policyNames, ...policyNames])
    assert.deepEqual(grantAtConfirmation, [true, true])
    const grant = resourceNamed(checkpoint, 'RunnerArtifactsRead')
    const consumers = checkpoint.filter(r => r.dependencies?.includes(grant.urn))
    assert.deepEqual(consumers.map(r => r.name), policyNames)
    for (const vm of vms) assert.doesNotMatch(startupMetadata(vm)['startup-script'], /gcloud storage cp "gs:\/\//)
  })
}

test('ordinary release retains the grant when a fleet startup has not finished', async t => {
  const { result, logs, checkpoint } = await manualRollout(t, { from: 'build', fault: 'fleet confirmation' })
  assert.equal(result, 1)
  assert.match(logs.join('\n'), /fleet still starting/)
  assert.ok(checkpoint.some(r => r.name === 'RunnerArtifactsRead'))
})

test('rollback from a GCS build retires the read grant only after every host confirms', async t => {
  const { result, logs, originalBoots, grantAtConfirmation, updates, checkpoint, policyNames, reports } =
    await manualRollout(t, { from: 'build', rollback: 'recover' })
  assert.equal(result, 0, logs.join('\n'))
  assert.match(originalBoots[0], /gcloud storage cp "gs:\/\//)
  assert.deepEqual(reports, [...policyNames, ...policyNames])
  assert.deepEqual(grantAtConfirmation, [true, true], 'an in-flight GCS boot may still be waiting for APT')
  assert.equal(updates.length, 2 * policyNames.length + 2)
  const vms = checkpoint.filter(r => r.type.endsWith(':Instance'))
  assert.deepEqual(updates[policyNames.length], vms.map(vm => vm.urn).sort())
  assert.deepEqual(updates.at(-1), [prefix + 'gcp:storage/bucketIAMMember:BucketIAMMember::RunnerArtifactsRead'])
  assert.ok(!checkpoint.some(r => r.name === 'RunnerArtifactsRead'))
})

for (const [fault, reason] of [
  ['fleet confirmation', /fleet still starting/],
  ['writer before cleanup', /Another stack update intervened/],
  ['policy drift before cleanup', /Cannot confirm the live OS Config revision/],
] as const) {
  test('rollback retains the GCS read grant on ' + fault, async t => {
    const { result, logs, checkpoint, vms } = await manualRollout(t, { from: 'build', rollback: 'recover', fault })
    assert.equal(result, 1)
    assert.match(logs.join('\n'), reason)
    for (const vm of vms) assert.match(startupMetadata(vm)['startup-script'], /RUNNER_TAG='v1\.2\.1'/)
    assert.ok(checkpoint.some(r => r.name === 'RunnerArtifactsRead'), 'grant removed before safe cleanup')
  })
}

test('manual rollback requires new observations after a canary reboot', async t => {
  const { result, logs, reports, canary, writes, policyNames, vms, updates } = await manualRollout(t, { from: 'release', rollback: 'recover' })
  assert.equal(result, 0, logs.join('\n'))
  assert.equal(canary.version(), '1.2.1')
  assert.equal(updates.length, 2 * policyNames.length + 1, 'no grant cleanup for a release-only rollback')
  assert.deepEqual(reports, [...policyNames, ...policyNames])
  assert.deepEqual(writes, [...policyNames, ...vms.map(vm => vm.name).sort(), ...policyNames])
})

for (const rollback of ['reboot', 'reuse'] as const) {
  test('manual rollback rejects stale confirmation after ' + rollback, async t => {
    const { result, logs } = await manualRollout(t, { from: 'release', rollback })
    assert.equal(result, 1, 'a cached report cannot confirm the post-boot host')
    assert.match(logs.join('\n'), rollback === 'reuse' ? /new.*revision/i : /Runner did not report compliant with/)
  })
}

for (const from of ['build', 'release', 'pinned'] as const) {
  test('manual GCP update preserves the published VM configuration from ' + from, async t => {
    const { result, logs, batches, binary, checkpoint, policyNames, reports, writes, updates, vms, publishedEnv, publishedSuffix } =
      await manualRollout(t, { from })
    assert.equal(result, 0, logs.join('\n'))
    for (const batch of batches) {
      const policy = resourceNamed(checkpoint, batch.resourceName)
      assert.deepEqual((policy.inputs as any).osPolicies, batch.osPolicies)
      assert.equal(policy.inputs?.description, 'BoxLite runner binary 1.2.1')
    }
    const confirmations = from === 'build' ? policyNames : []
    assert.deepEqual(reports, [...policyNames, ...confirmations])
    assert.equal(updates.length, reports.length + (from === 'build' ? 2 : 1))
    assert.deepEqual(writes, [...policyNames, ...vms.map(r => r.name).sort(), ...confirmations])
    const expected = runnerState(2, false, { installed: binary, runnerEnv: publishedEnv })
    for (const vm of vms) {
      const script = startupMetadata(vm)['startup-script']
      assert.match(script, /RUNNER_TAG='v1\.2\.1'/)
      const sameHost = expected.find(r => r.urn === vm.urn)
      assert.ok(sameHost, `Missing VM ${vm.urn}`)
      assert.equal(script, startupMetadata(sameHost)['startup-script'] + publishedSuffix(vm.name), 'only the artifact may change on ' + vm.name)
    }
    assert.ok(!checkpoint.some(r => r.name === 'RunnerArtifactsRead'))
  })
}

for (const [fault, reason, written] of [
  ['stale preflight', /Preflight revision differs/, 0],
  ['intervening writer', /Another stack update intervened/, 1],
  ['canary failure', /canary non-compliant/, 1],
  ['unknown boot script', /startup.*Runner-runner-2/i, 0],
  ['modified installer', /startup.*Runner-runner-2/i, 0],
] as const) {
  test('manual GCP update preserves the original boot scripts on ' + fault, async t => {
    const { result, logs, checkpoint, writes, vms, policyNames, originalBoots } = await manualRollout(t, { fault })
    assert.equal(result, 1, logs.join('\n'))
    assert.match(logs.join('\n'), reason)
    assert.deepEqual(writes, policyNames.slice(0, written))
    assert.deepEqual(vms.map(vm => startupMetadata(vm)['startup-script']), originalBoots)
    assert.ok(checkpoint.some(r => r.name === 'RunnerArtifactsRead'))
  })
}

test('manual HTTPS retirement follows retained policies even on managed stages', () => {
  for (const targetStage of ['dev', 'prod', 'stage', 'preview']) {
    const prior = runnerState(1, true, { targetStage })
    for (const needsAgentGrant of [false, true]) {
      const manualBoot = { scripts: new Map<string, string>(), needsAgentGrant }
      const desired = runnerState(1, false, { prior, targetStage, manualBoot, phase: 'retire-grant' })
      assert.equal(desired.some(r => r.name === 'RunnerArtifactsRead'), needsAgentGrant)
    }
  }
})

test('API rollout checks the public Agents switch even when release E2E is skipped', async (t) => {
  let deployed = false
  let served = false
  const urls: string[] = []
  t.mock.method(globalThis, 'setTimeout', (resolve: () => void) => resolve())
  t.mock.method(globalThis, 'fetch', async (url: string) => {
    assert.ok(deployed)
    urls.push(url)
    return Response.json({ agentsConsoleEnabled: served })
  })
  const deploy = (flag: string | undefined, args: string[] = [], code = 0) =>
    run({
      argv: ['--stage', stage, ...args],
      environment,
      cwd,
      checkLogin: async () => 0,
      log: () => {},
      fetchEnv: async () => ({
        source: 'fixture',
        values: { STACK_DOMAIN: 'example.org', ...(flag && { AGENTS_CONSOLE_ENABLED: flag }) },
      }),
      targetWith: async () => ({
        cloud: 'gcp',
        engine: 'pulumi',
        backend: {} as any,
        environmentGroups: () => ['api'],
        run: async () => {
          deployed = true
          return code
        },
      }),
    })
  await assert.rejects(deploy('true'), /agentsConsoleEnabled.*true.*false/)
  assert.ok(urls.length > 0)
  assert.ok(urls.every((url) => url === 'https://api.example.org/api/config'))
  urls.length = 0
  assert.equal(await deploy(undefined), 0)
  assert.equal(await deploy('true', ['--diff']), 0)
  assert.equal(await deploy('true', ['--components', 'runner']), 0)
  assert.equal(await deploy('true', [], 1), 1)
  assert.equal(urls.length, 0)
  assert.equal(await deploy('false'), 0)
  served = true
  assert.equal(await deploy('true', ['--components', 'api']), 0)
  assert.equal(urls.length, 2)
})
