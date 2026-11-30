/*
 * The out-of-band roll, and the one thing it can do that a deploy cannot.
 *
 * What is worth pinning is the boundary: this tool shares the payload, the
 * transports and the sequencing with the deploy, and differs in exactly two
 * ways — it discovers the fleet itself, and it can pass `allowDowngrade`. A
 * second, laxer implementation of the upgrade is the failure this guards
 * against, so the assertions are mostly about what it does *not* re-decide.
 */

import assert from 'node:assert/strict'
import test from 'node:test'
import { readFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'
import { RunnerUpdateError, compareHostsIn, updateRunners, type Host } from '../src/runner-update.ts'
import type { CommandResult, RunCommand } from '../src/upgrade-runners.ts'

const ok = (stdout = ''): CommandResult => ({ ok: true, status: 0, stdout, stderr: '' })

/**
 * The committed example, not this machine's stage file.
 *
 * These drive the real `--stage` resolution, so the stages they name have to be
 * declared somewhere — and `.mstage.config.json` is not committed, so on a
 * runner there is nothing to declare them. Reading the example also keeps it
 * from going stale: a stage dropped from it fails here.
 */
const EXAMPLE = fileURLToPath(new URL('../../.mstage.config.example.json', import.meta.url))

/** A fleet of two on AWS, and an SSM command that succeeds. */
const awsFleet = (calls: string[][] = []): RunCommand => {
  return (file, args) => {
    calls.push([file, ...args])
    if (args[1] === 'describe-instances') {
      return ok('i-0002\tboxlite-app-dev-runner-2\ni-0001\tboxlite-app-dev-runner')
    }
    if (args[1] === 'send-command') return ok('cmd-1')
    if (args.includes('Status')) return ok('Success')
    return ok('')
  }
}

const gcpFleet = (calls: string[][] = [], fleetMissingScope = false, settledCanary = false): RunCommand => {
  return (file, args) => {
    calls.push([file, ...args])
    if (args[1] === 'instances' && args[2] === 'describe') {
      const project = args.find((arg) => arg.startsWith('--project='))!.slice(10)
      const zone = args.find((arg) => arg.startsWith('--zone='))!.slice(7)
      return ok(
        JSON.stringify({
          id: '1001',
          networkInterfaces: [{ networkIP: '10.0.0.10' }],
          labels: { 'boxlite-stage': 'dev2' },
          disks: [
            {
              deviceName: 'boxlite-data',
              source: `https://www.googleapis.com/compute/v1/projects/${project}/zones/${zone}/disks/runner-disk`,
            },
          ],
        }),
      )
    }
    if (args[1] === 'disks' && args[2] === 'describe') return ok(JSON.stringify({ id: '2001' }))
    if (args[1] === 'instances') {
      return ok(
        JSON.stringify(
          ['default', 'runner-2'].map((label, index) => ({
            name: `boxlite-app-dev2-runner${index ? '-2' : ''}`,
            zone: `projects/test/zones/asia-southeast1-${index ? 'a' : 'b'}`,
            status: 'RUNNING',
            labels: { 'boxlite-runner': label, 'boxlite-stage': 'dev2' },
          })),
        ),
      )
    }
    if (args[1] === 'regions') {
      return ok(JSON.stringify({ zones: ['a', 'b', 'c'].map(z => 'projects/test/zones/asia-southeast1-' + z) }))
    }
    if (args[2] === 'os-policy-assignments' && args[3] === 'list') {
      const zone = args.find(arg => arg.startsWith('--location='))!.slice(11)
      const name = 'boxlite-app-dev2-runner-binary' + (zone.endsWith('-a') ? '-fleet' : '')
      return ok(JSON.stringify(zone.endsWith('-c') ? [] : [{ name: `projects/p/locations/${zone}/osPolicyAssignments/${name}` }]))
    }
    if (args[2] === 'os-policy-assignments') {
      const assignment = args[4]!
      const fleet = assignment.endsWith('-fleet')
      return ok(
        JSON.stringify({
          name: `projects/p/locations/z/osPolicyAssignments/${assignment}`,
          revisionId: args[3] === 'update' || (settledCanary && !fleet) ? 'new-revision' : 'old-revision',
          instanceFilter: {
            inclusionLabels: [
              { labels: { 'boxlite-runner': fleet ? 'runner-2' : 'default', 'boxlite-stage': 'dev2' } },
            ],
          },
          rollout: {
            disruptionBudget: fleet ? { percent: 100 } : { fixed: 1 },
            minWaitDuration: fleet ? '0s' : '300s',
          },
          osPolicies: [
            {
              id: fleet ? 'runner-binary' : 'runner-enrolled-binary',
              mode: 'ENFORCEMENT',
              resourceGroups: [
                {
                  resources: [
                    ...(fleet && fleetMissingScope
                      ? []
                      : [
                          { id: 'converge-unit-environment', exec: { enforce: { script: 'BOXLITE_CLOUD_SCOPE=e30' } } },
                        ]),
                    { id: 'swap-binary' },
                  ],
                },
              ],
            },
            { id: 'runner-nfs-client', mode: 'ENFORCEMENT' },
          ],
        }),
      )
    }
    if (args[2] === 'os-policy-assignment-reports') {
      return ok(
        JSON.stringify({
          osPolicyAssignment: `projects/p/locations/z/osPolicyAssignments/${args[4]}@new-revision`,
          osPolicyCompliances: [
            {
              osPolicyId: args[4]!.endsWith('-fleet') ? 'runner-binary' : 'runner-enrolled-binary',
              complianceState: 'COMPLIANT',
            },
            { osPolicyId: 'runner-nfs-client', complianceState: 'COMPLIANT' },
          ],
        }),
      )
    }
    return ok('new identity: 0.10.0')
  }
}

const drive = (
  argv: string[],
  run: RunCommand,
  home: 'aws' | 'gcp' = 'aws',
  readiness: string[][] = [],
  fenceConflict = false,
  settledSlots: string[] = [],
) => {
  const fences = new Map<string, string>()
  const installations = new Set(settledSlots)
  return updateRunners({
    argv,
    environment: { MSTAGE_CONFIG: EXAMPLE },
    cwd: new URL('../..', import.meta.url).pathname,
    log: () => {},
    checkLogin: async () => 0,
    resolveHomeWith: (async () => ({
      identity: { home, childEnvironment: async () => ({ env: {}, expiresAt: null }) },
      backend: {},
    })) as never,
    run,
    sleep: () => {},
    fetchEnv: async () => ({
      values: { STACK_DOMAIN: 'dev.example.invalid', ADMIN_API_KEY: 'fixture-admin' },
      source: 'store',
    }),
    readinessFetch: async (input, init) => {
      const url = new URL(String(input))
      readiness.push([init?.method ?? 'GET', url.pathname])
      if (url.pathname === '/api/admin/runners')
        return Response.json([
          { id: 'e554bb10-9af5-4dd6-b7f0-c811a7f01d9b', name: 'default' },
          { id: '77278453-68b0-4a28-b5a8-f704296e4b74', name: 'runner-2' },
        ])
      if (url.pathname.includes('/fence/')) {
        if (fenceConflict) return new Response(null, { status: 409 })
        const fence = url.pathname.split('/').at(-1)!
        const { runnerIds } = JSON.parse(String(init?.body))
        for (const id of runnerIds) if (!installations.has(id)) fences.set(id, fence)
        return Response.json({ settled: runnerIds.some((id: string) => installations.has(id)) })
      } else {
        const id = url.pathname.split('/')[4]
        if (!init?.method) {
          return Response.json({ busy: false, ready: installations.has(id), fence: fences.get(id) ?? null })
        }
        if (!installations.has(id)) assert.equal(JSON.parse(String(init.body)).fence, fences.get(id))
        installations.add(id)
        fences.delete(id)
      }
      return new Response(null, { status: 204 })
    },
  })
}

test('a fleet is discovered and visited in a stable order, one host at a time', async () => {
  // describe-instances promises no order, so a roll that took it as given would
  // visit the fleet differently every run — and the whole point of going one at
  // a time is that a failure leaves a known set still serving.
  const calls: string[][] = []
  assert.equal(await drive(['--stage', 'dev'], awsFleet(calls)), 0)
  const sent = calls.filter((call) => call[2] === 'send-command')
  assert.equal(sent.length, 2, 'both hosts were rolled')
  const targets = sent.map((call) => call[call.indexOf('--instance-ids') + 1])
  assert.deepEqual(targets, ['i-0001', 'i-0002'], 'sorted by the name a console shows, not by the API’s order')
})

test('the fleet’s order is its own, not the string order of its names', () => {
  // The case a two-host fixture cannot show: `stack-env.ts` names hosts
  // `-default`, `-2`, `-3`… so sorting by string puts `-10` before `-2` and
  // both before `-default`. A roll has to walk the order the deploy's chain
  // walks, or "which hosts are still serving" means something different after a
  // failure than it did before.
  const PREFIX = 'boxlite-app-dev-runner'
  // The first host takes the bare prefix; the rest a number.
  const host = (label: string): Host => ({
    target: `i-${label}`,
    label: label === 'default' ? PREFIX : `${PREFIX}-${label}`,
  })
  const fleet = [host('10'), host('2'), host('default'), host('3')]
  assert.deepEqual(
    [...fleet].sort(compareHostsIn(PREFIX)).map((entry) => entry.label),
    [PREFIX, `${PREFIX}-2`, `${PREFIX}-3`, `${PREFIX}-10`],
  )

  // A host neither pattern explains goes last rather than jumping the queue: it
  // was renamed by hand, or belongs to something else entirely.
  const stranger = { target: 'i-x', label: 'someone-elses-box' }
  assert.deepEqual(
    [stranger, host('2'), host('default')].sort(compareHostsIn(PREFIX)).map((entry) => entry.label),
    [PREFIX, `${PREFIX}-2`, 'someone-elses-box'],
  )
})

test('the version is the checkout’s unless one is named, and it is always a release', async () => {
  // A build is addressed by a commit and staged per stage; installing one is
  // what deploying that commit does. A rollback names a published version.
  const calls: string[][] = []
  await drive(['--stage', 'dev', '--version', '0.9.5'], awsFleet(calls))
  const comment = calls.find((call) => call[2] === 'send-command')?.join(' ')
  assert.match(comment ?? '', /boxlite-runner upgrade to 0\.9\.5/)

  const fromCheckout: string[][] = []
  await drive(['--stage', 'dev'], awsFleet(fromCheckout))
  const withoutVersion = fromCheckout.find((call) => call[2] === 'send-command')?.join(' ')
  assert.match(withoutVersion ?? '', /boxlite-runner upgrade to \d+\.\d+\.\d+/)
  assert.doesNotMatch(withoutVersion ?? '', /\+[0-9a-f]{40}/, 'never a build identity')
})

test('the downgrade force reaches the payload only when it is asked for', async () => {
  // The whole reason this tool exists: the deploy path cannot set this, so a
  // stage cannot be left in a state where downgrades are quietly permitted.
  const decode = (calls: string[][]): string => {
    const parameters = calls
      .find((call) => call[2] === 'send-command')
      ?.find((argument) => argument.startsWith('commands='))
    const encoded = parameters?.match(/echo ([A-Za-z0-9+/=]+) \|/)?.[1] as string
    return Buffer.from(encoded, 'base64').toString('utf8')
  }

  const guarded: string[][] = []
  await drive(['--stage', 'dev'], awsFleet(guarded))
  assert.match(decode(guarded), /ALLOW_DOWNGRADE=""/)

  const forced: string[][] = []
  await drive(['--stage', 'dev', '--allow-downgrade'], awsFleet(forced))
  assert.match(decode(forced), /ALLOW_DOWNGRADE="1"/)
  // And it is the same script either way — the converge, the verification and
  // the rollback are not re-decided here.
  assert.match(decode(forced), /already serving \$TARGET; leaving the unit untouched/)
  assert.match(decode(forced), /upgrade failed; rolling back/)
})

test('a named host has to be one that is running, rather than silently matching nothing', async () => {
  await assert.rejects(
    () => drive(['--stage', 'dev', '--host', 'boxlite-app-dev-runner-9'], awsFleet()),
    (error: Error) => {
      assert.ok(error instanceof RunnerUpdateError)
      assert.match(error.message, /boxlite-app-dev-runner-9 is not a running runner in this stage/)
      assert.match(error.message, /Found: boxlite-app-dev-runner, boxlite-app-dev-runner-2/)
      return true
    },
  )
})

test('naming one host rolls that one and no other', async () => {
  const calls: string[][] = []
  await drive(['--stage', 'dev', '--host', 'boxlite-app-dev-runner-2'], awsFleet(calls))
  const sent = calls.filter((call) => call[2] === 'send-command')
  assert.equal(sent.length, 1)
  assert.ok(sent[0]?.includes('i-0002'))
})

test('a protected stage is confirmed, exactly as a deploy of it would be', async () => {
  // This restarts every runner in the fleet, and boxes on a host take the
  // restart. The gate is the same one `mdeploy` applies for the same reason.
  await assert.rejects(
    () => drive(['--stage', 'prod'], awsFleet()),
    /Stage "prod" is protected in .*Add --confirm to roll its fleet/s,
  )
  assert.equal(await drive(['--stage', 'prod', '--confirm'], awsFleet()), 0)
})

test('an empty fleet is a refusal, not a silent success', async () => {
  const empty: RunCommand = (_file, args) => (args[1] === 'describe-instances' ? ok('') : ok(''))
  await assert.rejects(() => drive(['--stage', 'dev'], empty), /no running runner in boxlite-app\/dev/)
})

test('on GCP the canary is verified before the remaining fleet is updated', async () => {
  const calls: string[][] = []
  const readiness: string[][] = []
  assert.equal(await drive(['--stage', 'dev2'], gcpFleet(calls), 'gcp', readiness), 0)
  assert.deepEqual(
    readiness
      .filter(([method]) => method === 'PUT')
      .map(([, path]) => (path.split('/')[5] === 'fence' ? 'fence' : 'installation')),
    ['fence', 'installation', 'fence', 'installation'],
  )

  const listed = calls.find((call) => call[2] === 'instances')
  assert.ok(listed?.some((argument) => argument.startsWith('--filter=name~^boxlite-app-dev2-runner')))

  const updates = calls.filter((call) => call[3] === 'os-policy-assignments' && call[4] === 'update')
  assert.deepEqual(
    updates.map((call) => call[5]),
    ['boxlite-app-dev2-runner-binary', 'boxlite-app-dev2-runner-binary-fleet'],
  )
  assert.deepEqual(updates.map(call => call.find(arg => arg.startsWith('--location='))),
    ['--location=asia-southeast1-b', '--location=asia-southeast1-a'])
  const report = calls.findIndex((call) => call[3] === 'os-policy-assignment-reports')
  assert.ok(report > calls.indexOf(updates[0]!) && report < calls.indexOf(updates[1]!))
  for (const update of updates) {
    assert.ok(!update.includes('--async'))
    const policy = JSON.parse(readFileSync(update.find((arg) => arg.startsWith('--file='))!.slice(7), 'utf8'))
    const resources = policy.osPolicies[0].resourceGroups[0].resources
    assert.equal(resources.at(-1).id, 'swap-binary')
    assert.match(resources.at(-1).exec.enforce.script, /boxlite-runner/)
    assert.equal(
      resources.at(-1).exec.enforce.script.includes('Cannot confirm the running Runner version'),
      !update[5]!.endsWith('-fleet'),
    )
    assert.deepEqual(
      policy.osPolicies.map((item: any) => item.id),
      [update[5]!.endsWith('-fleet') ? 'runner-binary' : 'runner-enrolled-binary', 'runner-nfs-client'],
    )
    const [environment, binary] = policy.osPolicies[0].resourceGroups[0].resources
    assert.equal(environment.id, 'converge-unit-environment')
    assert.equal(environment.exec.enforce.script, 'BOXLITE_CLOUD_SCOPE=e30')
    assert.equal(binary.id, 'swap-binary')
  }

  assert.ok(
    calls.some((call) => call[3] === 'os-policy-assignment-reports'),
    'the roll never waited for the agents to converge',
  )
  assert.equal(calls.filter((call) => call[2] === 'ssh').length, 0, 'the tunnel is gone from this path')
})

test('a conflicting GCP rollout cannot write the OS Config assignment', async () => {
  const calls: string[][] = []
  await assert.rejects(
    () => drive(['--stage', 'dev2'], gcpFleet(calls), 'gcp', [], true),
    /installation fence rejected \(HTTP 409\)/,
  )
  assert.equal(
    calls.some((call) => call[3] === 'os-policy-assignments' && call[4] === 'update'),
    false,
  )
})

test('a resumed GCP rollout leaves the settled canary assignment in place', async () => {
  const calls: string[][] = []
  const readiness: string[][] = []
  const fence = '1e655fef-e614-4f37-b7a8-fd8382909b19'
  assert.equal(
    await drive(['--stage', 'dev2', '--resume-fence', fence], gcpFleet(calls, false, true), 'gcp', readiness, false, [
      'e554bb10-9af5-4dd6-b7f0-c811a7f01d9b',
    ]),
    0,
  )
  const writes = calls.filter((call) => call[3] === 'os-policy-assignments' && call[4] === 'update')
  assert.deepEqual(
    writes.map((call) => call[5]),
    ['boxlite-app-dev2-runner-binary-fleet'],
  )
  assert.deepEqual(
    readiness.filter(([, path]) => path.includes('/fence/')).map(([, path]) => path.split('/').at(-1)),
    [fence, fence],
  )
})

test('GCP refuses the legacy fleet-wide canary before writing either batch', async () => {
  const calls: string[][] = []
  const base = gcpFleet(calls)
  const run: RunCommand = (file, args) => {
    const result = base(file, args)
    if (args[2] === 'os-policy-assignments' && args[3] === 'describe' && !args[4]!.endsWith('-fleet')) {
      const policy = JSON.parse(result.stdout)
      policy.instanceFilter.inclusionLabels.push({ labels: { 'boxlite-runner': 'runner-2' } })
      return ok(JSON.stringify(policy))
    }
    return result
  }
  await assert.rejects(() => drive(['--stage', 'dev2'], run, 'gcp'), /mdeploy/)
  assert.equal(calls.filter((call) => call[4] === 'update').length, 0)
})

test('GCP refuses a fleet assignment without ordered scope convergence before updating either batch', async () => {
  const calls: string[][] = []
  await assert.rejects(() => drive(['--stage', 'dev2'], gcpFleet(calls, true), 'gcp'), /scope.*run mdeploy/)
  assert.ok(calls.every((call) => call[4] !== 'update'))
})

test('GCP never advances past a stale or non-compliant canary report', async () => {
  for (const stale of [true, false]) {
    const calls: string[][] = []
    const base = gcpFleet(calls)
    const run: RunCommand = (file, args) => {
      const result = base(file, args)
      if (args[2] === 'os-policy-assignment-reports' && args[3] === 'describe') {
        const report = JSON.parse(result.stdout)
        if (stale) report.osPolicyAssignment = report.osPolicyAssignment.replace('@new-revision', '@old-revision')
        else report.osPolicyCompliances[0].complianceState = 'NON_COMPLIANT'
        return ok(JSON.stringify(report))
      }
      return result
    }
    await assert.rejects(() => drive(['--stage', 'dev2'], run, 'gcp'), /did not report compliant/)
    assert.equal(calls.filter((call) => call[4] === 'update').length, 1)
  }
})

test('GCP refuses to promote another runner when the canary is stopped', async () => {
  const calls: string[][] = []
  const base = gcpFleet(calls)
  const run: RunCommand = (file, args) => {
    const result = base(file, args)
    if (args[1] !== 'instances') return result
    return ok(JSON.stringify(JSON.parse(result.stdout).slice(1)))
  }
  await assert.rejects(() => drive(['--stage', 'dev2'], run, 'gcp'), /canary.*must be running/)
  assert.equal(calls.filter((call) => call[4] === 'update').length, 0)
})

test('--host is refused on GCP, because the policy is the whole fleet', async () => {
  // Narrowing the assignment would leave it pointing at one machine after the
  // roll, which is a fleet whose other hosts are declared by nothing.
  await assert.rejects(
    () => drive(['--stage', 'dev2', '--host', 'boxlite-app-dev2-runner'], gcpFleet(), 'gcp'),
    /--host is not available on GCP/,
  )
})

test('a stage is required, and mstage says which ones there are', async () => {
  // Refused by `resolveScope` rather than by a check here: it already names the
  // stages the config declares, which is what someone who mistyped one needs.
  await assert.rejects(() => drive([], awsFleet()), /--stage is required\..*declares: dev, prod, dev2/s)
})

// A missing/wrong stage must fail before the first policy update.
test('GCP rejects unscoped or cross-stage hosts and selectors before writing', async () => {
  for (const boundary of ['host', 'policy']) {
    for (const stage of [undefined, 'dev']) {
      const calls: string[][] = []
      const base = gcpFleet(calls)
      const run: RunCommand = (file, args) => {
        const result = base(file, args)
        if (boundary === 'host' && args[1] === 'instances') {
          const hosts = JSON.parse(result.stdout)
          for (const host of hosts) host.labels['boxlite-stage'] = stage
          return ok(JSON.stringify(hosts))
        }
        if (boundary === 'policy' && args[2] === 'os-policy-assignments' && args[3] === 'describe') {
          const policy = JSON.parse(result.stdout)
          for (const entry of policy.instanceFilter.inclusionLabels) entry.labels['boxlite-stage'] = stage
          return ok(JSON.stringify(policy))
        }
        return result
      }
      await assert.rejects(() => drive(['--stage', 'dev2'], run, 'gcp'), /mdeploy/)
      assert.equal(calls.filter((call) => call[4] === 'update').length, 0)
    }
  }
})

test('GCP refuses a stopped runner in a third zone before writing any assignment', async () => {
  const calls: string[][] = []
  const base = gcpFleet(calls)
  const run: RunCommand = (file, args) => {
    const result = base(file, args)
    if (args[1] !== 'instances') return result
    const hosts = JSON.parse(result.stdout)
    if (!args.some(arg => arg.includes('status=RUNNING'))) {
      hosts.push({
        name: 'boxlite-app-dev2-runner-3',
        zone: 'projects/test/zones/asia-southeast1-c',
        status: 'TERMINATED',
        labels: { 'boxlite-runner': 'runner-3', 'boxlite-stage': 'dev2' },
      })
    }
    return ok(JSON.stringify(hosts))
  }
  await assert.rejects(() => drive(['--stage', 'dev2'], run, 'gcp'), /runner-3 must be running/)
  assert.equal(calls.filter(call => call[4] === 'update').length, 0)
})

test('GCP refuses a fleet assignment in a zone with no matching VM before any update', async () => {
  const calls: string[][] = []
  const base = gcpFleet(calls)
  const run: RunCommand = (file, args) => {
    const result = base(file, args)
    if (args[2] === 'os-policy-assignments' && args[3] === 'list' && args.includes('--location=asia-southeast1-c')) {
      return ok(JSON.stringify([{ name: 'projects/p/locations/asia-southeast1-c/osPolicyAssignments/boxlite-app-dev2-runner-binary-fleet' }]))
    }
    return result
  }
  await assert.rejects(() => drive(['--stage', 'dev2'], run, 'gcp'), /asia-southeast1-c.*no matching runner/)
  assert.equal(calls.filter(call => call[4] === 'update').length, 0)
})
