import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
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
        assert.doesNotMatch(instance.args.metadataStartupScript.value, /^SECRET_SERVER_URL=/m)
      }
      if (count === 2) assert.ok(lookup.options.dependsOn.includes(resources.get('RegisterExtraRunners')!.resource))
      const policy = resources.get('RunnerBinary')!.args.osPolicies.find((p: any) => p.id === 'runner-binary')
      const steps = policy.resourceGroups[0].resources
      assert.deepEqual(steps.map((step: any) => step.id), ['converge-unit-environment', 'swap-binary'])
      assert.equal(steps[0].exec.enforce.script.value.match(/'SECRET_SERVER_URL=([^']+)'/)?.[1], url)
    }
  })
  await t.test('a new VM can start serving jobs only after its live identity and fetch URL converge', (t) => {
    resources.clear()
    const url = 'https://fetch.example.test'
    provider({ ...requestFor(1), deploySecretFetch: () => output(url) })
    const boot: string = resources.get('Runner')!.args.metadataStartupScript.value
    const start = /^ExecStart=(.+)$/m.exec(boot)![1]!
    const wrapper = start === '/usr/local/bin/boxlite-runner'
      ? 'exec /usr/local/bin/boxlite-runner'
      : boot.split("<< 'STARTWRAP'\n")[1]!.split('\nSTARTWRAP\n')[0]!
    const dir = mkdtempSync(join(tmpdir(), 'runner-admission-'))
    t.after(() => rmSync(dir, { recursive: true, force: true }))
    const envFile = join(dir, 'runner.env')
    writeFileSync(envFile, boot.split("<< 'RUNNERENV'\n")[1]!.split('\nRUNNERENV\n')[0]! + '\n')
    writeFileSync(join(dir, 'runner'), '#!/bin/sh\nprintf "%s" "$SECRET_SERVER_URL" > "$SERVED"\n', { mode: 0o700 })
    writeFileSync(join(dir, 'start'), wrapper.replace('exec /usr/local/bin/boxlite-runner', 'exec runner'))
    writeFileSync(join(dir, 'curl'), '#!/bin/sh\nprintf "%s" "$VM_ID"\n', { mode: 0o700 })
    const launch = 'set -a; . ./runner.env; exec bash ./start'
    writeFileSync(join(dir, 'systemctl'), `#!/bin/sh\nif [ "$1" = restart ]; then ${launch}; fi\n`, { mode: 0o700 })
    const served = join(dir, 'served')
    const execute = (script: string, id: string) => spawnSync('bash', ['-c', script], {
      cwd: dir,
      encoding: 'utf8',
      env: {
        PATH: dir + ':' + process.env.PATH,
        VM_ID: id,
        BOXLITE_RUNNER_HOST_NAME: 'boxlite-app-dev-runner',
        BOXLITE_RUNNER_ENV_FILE: envFile,
        SERVED: served,
      },
    })
    assert.notEqual(execute(launch, '12345').status, 0, 'unenrolled Runner started at boot')
    const policy = resources.get('RunnerBinary')!.args.osPolicies.find((p: any) => p.id === 'runner-binary')
    const { validate, enforce } = policy.resourceGroups[0].resources[0].exec
    assert.notEqual(execute(enforce.script.value, '67890').status, 100, 'old registry admitted a replacement VM')
    assert.equal(existsSync(served), false)
    const activated = execute(enforce.script.value, '12345')
    assert.equal(activated.status, 100, activated.stderr)
    assert.equal(readFileSync(served, 'utf8'), url)
    assert.equal(execute(validate.script.value, '12345').status, 100)
    assert.notEqual(execute(launch, '67890').status, 0, 'stale enrollment accepted another VM')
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
