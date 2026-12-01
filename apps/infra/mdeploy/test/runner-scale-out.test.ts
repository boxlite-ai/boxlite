import assert from 'node:assert/strict'
import test from 'node:test'
import type { RunnerRequest } from '../stack/runners.ts'
import { gcpRunnerProvider } from '../stack/providers/gcp/runners.ts'
import { resolveRunnerBinary } from '../stack/runner-binary.ts'

test('GCP rollout batches observe one host before updating the fleet', async (t) => {
  const output = (value: any): any => ({ value, apply: (fn: (value: any) => any) => output(fn(value)) })
  const resources = new Map<string, { args: any; options: any; resource: any }>()
  class Resource {
    [key: string]: any
    constructor(name: string, args: any, options: any = {}) {
      resources.set(name, { args, options, resource: this })
      Object.assign(this, args, {
        id: output(name),
        name: output(name),
        networkInterfaces: output([{ networkIp: '10.0.0.10' }]),
        instanceId: output('1001'),
        diskId: output('2001'),
        revisionId: output('revision-1'),
        stdout: output('e554bb10-9af5-4dd6-b7f0-c811a7f01d9b'),
      })
    }
  }
  const constructors = new Proxy({}, { get: () => Resource })
  const globals = {
    gcp: new Proxy({}, { get: () => constructors }),
    command: { local: constructors },
    $app: { name: 'boxlite-app', stage: 'dev' },
    $util: { output, secret: output },
    $resolve: (values: any[]) => output(values.map((value) => value?.value ?? value)),
  }
  for (const [key, value] of Object.entries(globals)) {
    const previous = Object.getOwnPropertyDescriptor(globalThis, key)
    Object.defineProperty(globalThis, key, { configurable: true, value })
    t.after(() =>
      previous ? Object.defineProperty(globalThis, key, previous) : Reflect.deleteProperty(globalThis, key),
    )
  }
  const options = {
    project: 'project',
    zone: 'us-east5-a',
    volumePrefix: 'boxlite-volume',
    artifactsBucket: 'artifacts',
    adminApiKey: 'admin',
    regionId: 'region',
    dependsOn: [],
    placement: {
      cloud: 'gcp',
      subnetwork: output('subnet'),
      serviceAccount: output('runner@example.test'),
      cloudScope: output('e30'),
    } as any,
  }
  const provider = gcpRunnerProvider(options)
  const requestFor = (count: number): RunnerRequest => ({
    size: 'small',
    rootDiskGb: 100,
    nestedVirtualization: true,
    fleet: Array.from({ length: count }, (_, index) => ({
      slot: {
        resourceName: index ? `Runner-runner-${index + 1}` : 'Runner',
        nameTag: `boxlite-app-dev-runner${index ? `-${index + 1}` : ''}`,
        controlPlaneRunnerName: index ? `runner-${index + 1}` : 'default',
      },
      token: 'test-token',
    })),
    binary: resolveRunnerBinary({ environment: {}, configRoot: '.', readVersion: () => '0.10.8' }),
    apiUrl: 'https://api.dev.example.com',
    otlpUrl: 'http://otel:4317',
    registryProxyHost: null,
    checkpointBucket: null,
    environment: {},
    secrets: {},
  })
  await t.test('stopped slots keep their instances and skip the rollout and qualification', () => {
    resources.clear()
    gcpRunnerProvider({
      ...options,
      stoppedRunnerSlots: new Set(['Runner-runner-3', 'Runner-runner-4']),
    })(requestFor(4))
    for (const name of ['Runner-runner-3', 'Runner-runner-4']) {
      assert.equal(resources.get(name)?.options.protect, true)
      assert.equal(resources.has(`${name}QualifyOutbound`), false)
    }
    const paused = resources.get('PauseStoppedRunnerScheduling')!
    assert.deepEqual(JSON.parse(paused.args.environment.RUNNER_SLOTS), [{ name: 'runner-3' }, { name: 'runner-4' }])
    const fleet = resources.get('RunnerBinaryFleet')!
    assert.deepEqual(fleet.args.instanceFilter.inclusionLabels, [
      { labels: { 'boxlite-runner': 'runner-2', 'boxlite-stage': 'dev' } },
    ])
    assert.ok(resources.get('RunnerBinaryFenceOutbound')!.options.dependsOn.includes(paused.resource))
    assert.deepEqual(JSON.parse(resources.get('VerifyCompleteOutboundReady')!.args.environment.RUNNER_SLOTS), [
      { name: 'default' }, { name: 'runner-2' },
    ])
  })
  await t.test('a retry marker changes only the affected batch OS policies', () => {
    const policies = (batch: string) => JSON.parse(JSON.stringify(resources.get(batch)!.args.osPolicies))
    provider(requestFor(2))
    const baselineCanary = policies('RunnerBinary')
    const baselineFleet = policies('RunnerBinaryFleet')
    const retryOptions = { ...options, runnerPolicyRetries: new Map([['RunnerBinaryFleet', '27:2']]) }
    gcpRunnerProvider(retryOptions)(requestFor(2))
    assert.deepEqual(policies('RunnerBinary'), baselineCanary)
    const fleet = policies('RunnerBinaryFleet')
    assert.notDeepEqual(fleet, baselineFleet, 'GCP needs a policy change to produce a fresh rollout')
    assert.equal(fleet[0].description, 'BoxLite installation recheck 27:2')
    assert.deepEqual(fleet[0].resourceGroups, baselineFleet[0].resourceGroups)
    assert.deepEqual(fleet[1], baselineFleet[1])
  })
  await t.test('GCP observes the first runner then updates every other runner in parallel', () => {
    for (const count of [4, 1, 12]) {
      resources.clear()
      provider(requestFor(count))
      const canary = resources.get('RunnerBinary')!
      assert.deepEqual(canary.options.customTimeouts, { create: '40m', update: '40m' })
      assert.deepEqual(canary.args.instanceFilter.inclusionLabels, [
        { labels: { 'boxlite-runner': 'default', 'boxlite-stage': 'dev' } },
      ])
      assert.equal(canary.args.name, 'boxlite-app-dev-runner-binary')
      const binaryPolicy = canary.args.osPolicies.find((policy: any) => policy.id === 'runner-binary')
      const resourcesInOrder = binaryPolicy.resourceGroups[0].resources
      assert.deepEqual(
        resourcesInOrder.map((resource: any) => resource.id),
        ['converge-unit-environment', 'swap-binary'],
      )
      assert.match(resourcesInOrder[0].exec.enforce.script.value, /BOXLITE_CLOUD_SCOPE=e30/)
      const runner = resources.get('Runner')!
      assert.match(runner.args.metadataStartupScript.value, /BOXLITE_CLOUD_SCOPE=e30/)
      assert.ok(
        canary.args.osPolicies.some((policy: any) =>
          policy.resourceGroups.some((group: any) =>
            group.resources.some((resource: any) => resource.pkg?.apt?.name === 'nfs-common'),
          ),
        ),
        'existing hosts need the NFS client even when the runner binary is current',
      )
      assert.deepEqual(canary.args.rollout, { disruptionBudget: { fixed: 1 }, minWaitDuration: '300s' })
      assert.equal(canary.args.skipAwaitRollout, false)
      const fence = resources.get('RunnerBinaryFenceOutbound')!
      const rolloutId = resources.get('RunnerBinaryOutboundRolloutId')!
      const qualify = resources.get('RunnerQualifyOutbound')!
      assert.equal(fence.args.environment.RUNNER_FENCE, rolloutId.resource.stdout)
      assert.ok(canary.options.dependsOn.includes(fence.resource))
      assert.ok(qualify.options.dependsOn.includes(canary.resource))
      assert.equal(qualify.args.environment.RUNNER_FENCE, fence.resource.stdout)
      assert.equal(JSON.parse(qualify.args.environment.RUNNER_SLOTS.value)[0].instanceId, '1001')
      const fleet = resources.get('RunnerBinaryFleet')
      if (count === 1) {
        assert.equal(fleet, undefined)
        continue
      }
      assert.ok(fleet)
      assert.deepEqual(fleet.options.customTimeouts, { create: '40m', update: '40m' })
      assert.equal(fleet.args.name, 'boxlite-app-dev-runner-binary-fleet')
      assert.deepEqual(
        fleet.args.instanceFilter.inclusionLabels,
        Array.from({ length: count - 1 }, (_, index) => ({
          labels: { 'boxlite-runner': `runner-${index + 2}`, 'boxlite-stage': 'dev' },
        })),
      )
      assert.deepEqual(fleet.args.rollout, { disruptionBudget: { percent: 100 }, minWaitDuration: '0s' })
      assert.equal(fleet.args.skipAwaitRollout, false)
      assert.ok(fleet.options.dependsOn.includes(canary.resource))
      assert.deepEqual(fleet.args.osPolicies, canary.args.osPolicies)
    }
  })
  await t.test('GCP policies select only their own stage in a shared project', () => {
    const matches = (policy: any, labels: Record<string, string>) =>
      policy.instanceFilter.inclusionLabels.some(({ labels: required }: any) =>
        Object.entries(required).every(([key, value]) => labels[key] === value),
      )
    for (const count of [1, 2]) {
      const stages = new Map<string, { hosts: any[]; policies: any[] }>()
      for (const stage of ['dev', 'stage']) {
        globals.$app.stage = stage
        resources.clear()
        const request = requestFor(count)
        for (const host of request.fleet) host.slot.nameTag = host.slot.nameTag.replace('-dev-', '-' + stage + '-')
        provider(request)
        stages.set(stage, {
          hosts: [...resources.entries()]
            .filter(([name]) => /^Runner(?:-runner-\d+)?$/.test(name))
            .map(([, entry]) => entry.args),
          policies: ['RunnerBinary', 'RunnerBinaryFleet'].flatMap((name) =>
            resources.has(name) ? [resources.get(name)!.args] : [],
          ),
        })
      }
      for (const [stage, { hosts, policies }] of stages) {
        const others = stages.get(stage === 'dev' ? 'stage' : 'dev')!.hosts
        assert.equal(hosts.length, count)
        assert.equal(policies.length, count)
        for (const policy of policies) {
          assert.ok(
            hosts.some((host) => matches(policy, host.labels)),
            'each batch selects an own-stage host',
          )
          assert.ok(
            others.every((host) => !matches(policy, host.labels)),
            stage + ' policy selected another stage',
          )
          for (const host of hosts) {
            const { 'boxlite-stage': _stage, ...legacy } = host.labels
            assert.equal(matches(policy, legacy), false, 'unscoped hosts must not match')
          }
        }
      }
    }
    globals.$app.stage = 'dev'
  })
  await t.test('GCP refuses normalized labels that would overlap the two batches', () => {
    const request = requestFor(4)
    request.fleet[0]!.slot.controlPlaneRunnerName = 'RUNNER.2'
    resources.clear()
    assert.throws(() => provider(request), /runner labels.*unique/)
    assert.equal(resources.size, 0)
  })
})
