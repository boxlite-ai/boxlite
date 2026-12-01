import assert from 'node:assert/strict'
import test from 'node:test'
import { mockRunnerStack } from './support/gcp-runner-stack.ts'

test('GCP rollout batches observe one host before updating the fleet', async (t) => {
  const { output, globals, resources, provider, requestFor, secretInputs } = mockRunnerStack(t)
  await t.test('GCE identity lookup follows registration and feeds only OS Config with the verified fetch URL', () => {
    for (const count of [1, 2]) {
      resources.clear()
      const request = requestFor(count)
      request.fleet = request.fleet.map((host, index) => ({ ...host, token: 'test-token-' + index }))
      const url = 'https://secret-fetch-123.us-east5.run.app'
      provider({
        ...request,
        deploySecretFetch(registry) {
          assert.equal(registry, resources.get('SecretServerRunnerRegistry')!.resource.stdout)
          return output(url)
        },
      })
      const lookup = resources.get('SecretServerRunnerRegistry')!
      assert.ok(secretInputs.has(lookup.args.stdin), 'Pulumi must encrypt the token-bearing command input')
      assert.equal(lookup.args.logging, 'none')
      assert.equal(lookup.args.addPreviousOutputInEnv, false)
      const { stdin, ...publicInputs } = lookup.args
      assert.ok(!JSON.stringify(publicInputs).includes('test-token'))
      assert.deepEqual(JSON.parse(stdin.value), [
        { name: 'default', token: 'test-token-0', vmName: 'boxlite-app-dev-runner' },
        ...(count === 2 ? [{ name: 'runner-2', token: 'test-token-1', vmName: 'boxlite-app-dev-runner-2' }] : []),
      ])
      for (const host of request.fleet) {
        const instance = resources.get(host.slot.resourceName)!
        assert.ok(lookup.options.dependsOn.includes(instance.resource))
        assert.ok(!instance.args.metadataStartupScript.value.includes(url))
      }
      if (count === 2) assert.ok(lookup.options.dependsOn.includes(resources.get('RegisterExtraRunners')!.resource))
      const policy = resources.get('RunnerBinary')!.args.osPolicies.find((p: any) => p.id === 'runner-unit-env')
      assert.ok(policy.resourceGroups[0].resources[0].exec.enforce.script.value.includes('SECRET_SERVER_URL=' + url))
    }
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
