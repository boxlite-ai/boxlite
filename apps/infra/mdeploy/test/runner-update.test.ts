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
import { spawnSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import test, { type TestContext } from 'node:test'
import { fileURLToPath } from 'node:url'
import { RunnerUpdateError, compareHostsIn, updateRunners, type Host } from '../src/runner-update.ts'
import { verifyAssignmentInventory } from '../src/gcp-runner-inventory.ts'
import { verifyReleaseReports, type CommandResult, type RunCommand } from '../src/upgrade-runners.ts'

import { resolveRunnerBinary } from '../stack/runner-binary.ts'
import { kernelDeployment } from '../stack/runner-kernel.ts'
import { renderPolicyScripts } from '../stack/runner-upgrade.ts'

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

const gcpFleet = (calls: string[][] = []): RunCommand => {
  const installed = resolveRunnerBinary({ configRoot: new URL('../..', import.meta.url).pathname, environment: { VERSION: '1.2.3' } })
  const scripts = renderPolicyScripts({ binary: installed, identity: installed.identity, port: 3003 })
  return (file, args) => {
    calls.push([file, ...args])
    if (file === 'git') return ok('a'.repeat(40))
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
      const zone = args.find(arg => arg.startsWith('--location='))?.slice('--location='.length)
      assert.ok(zone, 'missing policy location')
      const name = 'boxlite-app-dev2-runner-binary' + (zone.endsWith('-a') ? '-fleet' : '')
      return ok(JSON.stringify(zone.endsWith('-c') ? [] : [{ name: `projects/p/locations/${zone}/osPolicyAssignments/${name}` }]))
    }
    if (args[2] === 'os-policy-assignments') {
      const assignment = args[4]
      assert.ok(assignment)
      const fleet = assignment.endsWith('-fleet')
      return ok(
        JSON.stringify({
          name: `projects/p/locations/z/osPolicyAssignments/${assignment}`,
          revisionId: args[3] === 'update' ? 'new-revision' : 'old-revision',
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
              resourceGroups: [{
                resources: [
                  ...(fleet ? [] : [{ id: 'converge-unit-environment', exec: { enforce: { script: 'preserve me' } } }]),
                  { id: 'swap-binary', exec: { validate: { interpreter: 'NONE', script: scripts.validate }, enforce: { interpreter: 'NONE', script: scripts.enforce } } },
                ],
              }],
            },
            { id: 'runner-unit-env', mode: 'ENFORCEMENT' },
            { id: 'runner-opencode', mode: 'ENFORCEMENT' },
          ],
        }),
      )
    }
    if (args[2] === 'os-policy-assignment-reports') {
      assert.ok(args[4])
      return ok(
        JSON.stringify({
          osPolicyAssignment: `projects/p/locations/z/osPolicyAssignments/${args[4]}@new-revision`,
          osPolicyCompliances: [
            { osPolicyId: args[4].endsWith('-fleet') ? 'runner-binary' : 'runner-enrolled-binary', complianceState: 'COMPLIANT' },
            { osPolicyId: 'runner-unit-env', complianceState: 'COMPLIANT' },
            { osPolicyId: 'runner-opencode', complianceState: 'COMPLIANT' },
          ],
        }),
      )
    }
    return ok('new identity: 0.10.0')
  }
}

const drive = (
  argv: string[], run: RunCommand, home: 'aws' | 'gcp' = 'aws', hasGrant = false, environment: NodeJS.ProcessEnv = {},
) =>
  updateRunners({
    argv,
    environment: { MSTAGE_CONFIG: EXAMPLE, ...environment },
    cwd: new URL('../..', import.meta.url).pathname,
    log: () => {},
    checkLogin: async () => 0,
    resolveHomeWith: (async () => ({
      identity: { home, childEnvironment: async () => ({ env: {}, expiresAt: null }) },
      backend: {}, stateBucket: async () => 'stage-bucket',
    })) as never,
    fetchEnv: async () => ({ source: 'store', values: {} }),
    deployWith: async ({ manual, components, scope }) => {
      assert.equal(components, 'runner')
      assert.equal(scope.stage, 'dev2')
      assert.ok(manual)
      const batches = hasGrant ? manual.batchesWithGrant : manual.batches
      for (const batch of batches) {
        run('pulumi', ['up', batch.name, batch.zone, JSON.stringify(batch.rolloutPolicies ?? batch.osPolicies)])
        batch.waitForCompliance('new-revision')
      }
      run('pulumi', ['boot', manual.binary.identity, JSON.stringify(manual.binary.release)])
      for (const batch of batches.filter(b => b.rolloutPolicies)) {
        run('pulumi', ['confirm', batch.name, batch.zone, JSON.stringify(batch.osPolicies)])
      }
      return 0
    },
    run,
    sleep: () => {},
  })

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

test('the downgrade force reaches the payload only when it is asked for', async t => {
  t.mock.method(globalThis, 'fetch', () => assert.fail('AWS resolves the release on the host'))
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

function publishedPolicy(call: string[]) {
  const [, , name, , payload] = call
  assert.ok(name && payload, 'missing Pulumi policy name or payload')
  return { fleet: name.endsWith('-fleet'), osPolicies: JSON.parse(payload) }
}

test('on GCP the canary is verified before the remaining fleet is updated', async () => {
  const calls: string[][] = []
  assert.equal(await drive(['--stage', 'dev2'], gcpFleet(calls), 'gcp'), 0)

  const listed = calls.find((call) => call[2] === 'instances')
  assert.ok(listed?.some((argument) => argument.startsWith('--filter=name~^boxlite-app-dev2-runner')))

  const updates = calls.filter(call => call[0] === 'pulumi' && call[1] === 'up')
  assert.deepEqual(
    updates.map(call => call[2]),
    ['boxlite-app-dev2-runner-binary', 'boxlite-app-dev2-runner-binary-fleet'],
  )
  assert.deepEqual(updates.map(call => call[3]),
    ['asia-southeast1-b', 'asia-southeast1-a'])
  const report = calls.findIndex((call) => call[3] === 'os-policy-assignment-reports')
  const [canary, fleet] = updates
  assert.ok(canary && fleet)
  assert.ok(report > calls.indexOf(canary) && report < calls.indexOf(fleet))
  for (const update of updates) {
    const { fleet: isFleet, osPolicies } = publishedPolicy(update)
    const resources = osPolicies[0].resourceGroups[0].resources
    assert.deepEqual(
      resources.slice(0, -1),
      isFleet ? [] : [{ id: 'converge-unit-environment', exec: { enforce: { script: 'preserve me' } } }],
    )
    assert.equal(resources.at(-1).id, 'swap-binary')
    assert.match(resources.at(-1).exec.enforce.script, /boxlite-runner/)
    assert.equal(resources.at(-1).exec.enforce.script.includes('Cannot confirm the running Runner version'), !isFleet)
    assert.deepEqual(
      osPolicies.map((item: any) => item.id),
      [isFleet ? 'runner-binary' : 'runner-enrolled-binary', 'runner-unit-env', 'runner-opencode'],
    )
  }

  assert.ok(
    calls.some((call) => call[3] === 'os-policy-assignment-reports'),
    'the roll never waited for the agents to converge',
  )
  assert.equal(calls.filter((call) => call[2] === 'ssh').length, 0, 'the tunnel is gone from this path')
})

test('GCP refuses the legacy fleet-wide canary before writing either batch', async () => {
  const calls: string[][] = []
  const base = gcpFleet(calls)
  const run: RunCommand = (file, args) => {
    const result = base(file, args)
    if (args[2] === 'os-policy-assignments' && args[3] === 'describe' && !args[4].endsWith('-fleet')) {
      const policy = JSON.parse(result.stdout)
      policy.instanceFilter.inclusionLabels.push({ labels: { 'boxlite-runner': 'runner-2' } })
      return ok(JSON.stringify(policy))
    }
    return result
  }
  await assert.rejects(() => drive(['--stage', 'dev2'], run, 'gcp'), /mdeploy/)
  assert.equal(calls.filter((call) => (call[0] === 'pulumi' || call[4] === 'update')).length, 0)
})

test('GCP never advances past a stale or non-compliant canary report', async () => {
  for (const failure of ['stale', 'runner-enrolled-binary', 'runner-opencode']) {
    const calls: string[][] = []
    const base = gcpFleet(calls)
    const run: RunCommand = (file, args) => {
      const result = base(file, args)
      if (args[2] === 'os-policy-assignment-reports' && args[3] === 'describe') {
        const report = JSON.parse(result.stdout)
        if (failure === 'stale') report.osPolicyAssignment = report.osPolicyAssignment.replace('@new-revision', '@old-revision')
        else report.osPolicyCompliances.find((policy: { osPolicyId: string }) => policy.osPolicyId === failure).complianceState = 'NON_COMPLIANT'
        return ok(JSON.stringify(report))
      }
      return result
    }
    await assert.rejects(() => drive(['--stage', 'dev2'], run, 'gcp'), /did not report compliant/)
    assert.equal(calls.filter((call) => (call[0] === 'pulumi' || call[4] === 'update')).length, 1)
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
  assert.equal(calls.filter((call) => (call[0] === 'pulumi' || call[4] === 'update')).length, 0)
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
      assert.equal(calls.filter((call) => (call[0] === 'pulumi' || call[4] === 'update')).length, 0)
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
  assert.equal(calls.filter(call => (call[0] === 'pulumi' || call[4] === 'update')).length, 0)
})

test('assignment inventory requires a canary before querying GCP', () => {
  const run: RunCommand = () => assert.fail('cannot query GCP without a canary')
  assert.throws(() => verifyAssignmentInventory([], 'test', 'asia-southeast1', run), {
    name: 'RunnerUpdateError', message: /canary/,
  })
})

test('assignment inventory rejects an empty zone before listing its policies', () => {
  const batch = { name: 'runner-binary', zone: 'asia-southeast1-a' }
  const run: RunCommand = (_, args) => {
    assert.equal(args[1], 'regions')
    return ok(JSON.stringify({ zones: ['projects/test/zones/'] }))
  }
  assert.throws(() => verifyAssignmentInventory([batch], 'test', 'asia-southeast1', run), {
    name: 'RunnerUpdateError', message: /zone/,
  })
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
  assert.equal(calls.filter(call => (call[0] === 'pulumi' || call[4] === 'update')).length, 0)
})

test('ordinary release with a grant waits for GCE startup without allowing downgrades', async t => {
  t.mock.method(globalThis, 'fetch', () => assert.fail('ordinary upgrades resolve the release on the host'))
  const calls: string[][] = []
  const result = await drive(['--stage', 'dev2', '--version', '1.2.4'], gcpFleet(calls), 'gcp', true)
  assert.equal(result, 0)
  assert.deepEqual(calls.filter(call => call[0] === 'pulumi').map(call => call[1]), ['up', 'up', 'boot', 'confirm', 'confirm'])
  for (const call of calls.filter(call => call[1] === 'confirm')) {
    const { validate, enforce } = publishedPolicy(call).osPolicies[0].resourceGroups[0].resources.at(-1).exec
    for (const { script } of [validate, enforce]) {
      assert.match(script, /google-startup-scripts\.service/)
      assert.match(script, /ALLOW_DOWNGRADE=""/)
    }
  }
})

function rollbackRelease(t: TestContext) {
  const receipt = {
    tag: 'v1.2.1', sha: 'd'.repeat(40),
    runner: { manifest: 'sha256:' + 'e'.repeat(64), archive: 'sha256:' + 'f'.repeat(64) },
  }
  const reads: string[] = []
  t.mock.method(globalThis, 'fetch', async (url: string) => {
    reads.push(url)
    if (url === 'https://github.com/boxlite-ai/boxlite/releases/download/v1.2.1/release-candidate.json')
      return Response.json(receipt)
    assert.equal(url, 'https://api.github.com/repos/boxlite-ai/boxlite/commits/refs%2Ftags%2Fv1.2.1')
    return Response.json({ sha: receipt.sha })
  })
  return { receipt, reads }
}

test('manual rollback publishes its selected boot target after policy compliance through the stage stack', async t => {
  const { receipt, reads } = rollbackRelease(t)
  const calls: string[][] = []
  const result = await drive(['--stage', 'dev2', '--version', '1.2.1', '--allow-downgrade'], gcpFleet(calls), 'gcp')
  assert.equal(result, 0)
  assert.deepEqual(calls.filter(call => call[0] === 'pulumi').map(call => call[1]), ['up', 'up', 'boot', 'confirm', 'confirm'])
  const boot = calls.find(call => call[1] === 'boot')?.[3]
  assert.ok(boot)
  assert.deepEqual(JSON.parse(boot), { tag: receipt.tag, pins: { sha: receipt.sha, ...receipt.runner } })
  assert.equal(reads.length, 2, 'read the receipt and tag once for the entire fleet')
  for (const first of calls.filter(call => call[1] === 'up')) {
    const final = calls.find(call => call[1] === 'confirm' && call[2] === first[2])
    assert.ok(final)
    const validator = (call: string[]) => publishedPolicy(call).osPolicies[0].resourceGroups[0].resources.at(-1).exec.validate.script
    assert.notEqual(validator(first), validator(final))
    assert.ok(validator(first).startsWith(validator(final)))
    for (const call of [first, final]) {
      const { validate, enforce } = publishedPolicy(call).osPolicies[0].resourceGroups[0].resources.at(-1).exec
      for (const { script } of [validate, enforce]) {
        assert.ok(script.includes("RUNNER_MANIFEST='" + receipt.runner.manifest + "'"))
        assert.ok(script.includes("RUNNER_ARCHIVE='" + receipt.runner.archive + "'"))
        assert.ok(script.includes("RUNNER_REVISION='" + receipt.sha + "'"))
        assert.doesNotMatch(script, /release-candidate\.json/)
      }
    }
  }
  assert.ok(calls.every(call => !(call[0] === 'gcloud' && call[4] === 'update')))
})

test('API promotion recognizes only the completed rollback with the accepted pins and executable check', async t => {
  const { receipt, reads } = rollbackRelease(t)
  const calls: string[][] = []
  const cloud = gcpFleet(calls)
  const environment = { BOXLITE_RELEASE_DIGESTS: JSON.stringify(receipt) }
  await drive(['--stage', 'dev2', '--version', '1.2.1', '--allow-downgrade'], cloud, 'gcp', true, environment)
  assert.deepEqual(reads, [], 'retain the supplied release pins')
  checkRollbackReports(calls, cloud, receipt)
})

function checkRollbackReports(calls: string[][], cloud: RunCommand, receipt: ReturnType<typeof rollbackRelease>['receipt']) {
  const release = { tag: receipt.tag, pins: { sha: receipt.sha, ...receipt.runner } }
  const final = calls.filter(call => call[1] === 'confirm')
  assert.equal(final.length, 2)
  for (const update of final) {
    const [, , assignment, zone] = update
    assert.ok(assignment && zone)
    const pending = calls.find(call => call[1] === 'up' && call[2] === assignment)
    assert.ok(pending)
    function check(osPolicies: unknown) {
      verifyReleaseReports([{
        assignment, zone, targets: ['host'], project: 'test', revision: 'new-revision',
        release, identity: '1.2.1', osPolicies: 'binary', sleep() {}, log() {},
        run(file, args) {
          assert.equal(file, 'gcloud')
          assert.equal(args[3], 'describe')
          if (args[2] === 'os-policy-assignments') return ok(JSON.stringify({ revisionId: 'new-revision', osPolicies }))
          return ok(JSON.stringify({ ...JSON.parse(cloud(file, args).stdout), updateTime: new Date().toISOString() }))
        },
      }])
    }
    check(publishedPolicy(update).osPolicies)
    assert.throws(() => check(publishedPolicy(pending).osPolicies), /does not verify/)
    for (const value of [receipt.sha, receipt.runner.manifest, receipt.runner.archive, '/proc/$pid/exe']) {
      const { osPolicies } = publishedPolicy(update)
      const validate = osPolicies[0].resourceGroups[0].resources.at(-1).exec.validate
      validate.script = validate.script.replaceAll(value, 'changed')
      assert.throws(() => check(osPolicies), /does not verify/)
    }
    const { osPolicies } = publishedPolicy(update)
    const enforce = osPolicies[0].resourceGroups[0].resources.at(-1).exec.enforce
    enforce.script = enforce.script.replace(/KERNEL_HEALTH='[^']+'/g, "KERNEL_HEALTH='http://127.0.0.1:5001/'")
    assert.throws(() => check(osPolicies), /kernel/i)
  }
}

test('an unavailable or mismatched rollback release stops before any Pulumi operation', async t => {
  const receipt = {
    tag: 'v1.2.1', sha: 'd'.repeat(40),
    runner: { manifest: 'sha256:' + 'e'.repeat(64), archive: 'sha256:' + 'f'.repeat(64) },
  }
  for (const [name, response, commit] of [
    ['missing receipt', new Response(null, { status: 404 }), receipt.sha],
    ['invalid receipt', new Response('not JSON'), receipt.sha],
    ['different version', Response.json({ ...receipt, tag: 'v1.2.2' }), receipt.sha],
    ['different Runner commit', Response.json({
      ...receipt, runner: { ...receipt.runner, tag: receipt.tag, sha: 'b'.repeat(40) },
    }), receipt.sha],
    ['moved tag', Response.json(receipt), 'c'.repeat(40)],
    ['missing archive', Response.json({ ...receipt, runner: { manifest: receipt.runner.manifest } }), receipt.sha],
    ['invalid digest', Response.json({ ...receipt, runner: { ...receipt.runner, manifest: 'invalid' } }), receipt.sha],
    ['unavailable tag', Response.json(receipt), null],
  ] as const) {
    const calls: string[][] = []
    const request = t.mock.method(globalThis, 'fetch', async (url: string) => {
      if (url.endsWith('/release-candidate.json')) return response
      return commit ? Response.json({ sha: commit }) : new Response(null, { status: 503 })
    })
    await assert.rejects(drive(['--stage', 'dev2', '--version', '1.2.1', '--allow-downgrade'], gcpFleet(calls), 'gcp'),
      /v1\.2\.1/, name)
    assert.ok(!calls.some(call => call[0] === 'pulumi'), name)
    request.mock.restore()
  }
})

for (const scenario of ['deployed pins', 'inconsistent kernel', 'ambiguous kernel', 'validator health override', 'enforcer health override'] as const) {
  test(`manual rollback preflights each batch's kernel: ${scenario}`, async t => {
    const { receipt } = rollbackRelease(t)
    const calls: string[][] = []
    const cloud = gcpFleet(calls)
    const installed = resolveRunnerBinary({ configRoot: new URL('../..', import.meta.url).pathname, environment: { VERSION: '1.2.3' } })
    const kernelFor = (fleet: boolean) => ({ sha256: (fleet ? 'a' : 'b').repeat(64), url: `https://example.test/${fleet ? 'fleet' : 'canary'}.bin` })
    const run: RunCommand = (file, args) => {
      const result = cloud(file, args)
      if (args[2] !== 'os-policy-assignments' || args[3] !== 'describe') return result
      const live = JSON.parse(result.stdout)
      const fleet = args[4].endsWith('-fleet')
      const kernel = kernelFor(fleet)
      const scripts = renderPolicyScripts({ binary: installed, identity: installed.identity, port: fleet ? 4002 : 4001, kernel })
      const swap = live.osPolicies[0].resourceGroups[0].resources.at(-1).exec
      swap.validate.script = scripts.validate
      swap.enforce.script = scripts.enforce
      if (fleet && scenario === 'inconsistent kernel') swap.enforce.script = scripts.enforce.replaceAll(kernel.sha256, 'c'.repeat(64))
      if (fleet && scenario === 'ambiguous kernel') swap.validate.script += kernelDeployment(kernel, 4002).setup
      const block = kernelDeployment(kernel, 4002)
      if (fleet && scenario === 'validator health override') {
        swap.validate.script = scripts.validate.replace(block.setup, () => block.setup + "export KERNEL_HEALTH='http://127.0.0.1:5001/'\n")
      }
      if (fleet && scenario === 'enforcer health override') {
        swap.enforce.script = scripts.enforce.replace(block.enforce, () => "readonly KERNEL_HEALTH='http://127.0.0.1:5001/'\n" + block.enforce)
      }
      return ok(JSON.stringify(live))
    }
    const deploy = () => drive(['--stage', 'dev2', '--version', '1.2.1', '--allow-downgrade'], run, 'gcp')
    if (scenario !== 'deployed pins') {
      await assert.rejects(deploy, /runner-binary-fleet.*kernel/i)
      assert.ok(calls.every(call => call[0] !== 'pulumi'))
      return
    }
    assert.equal(await deploy(), 0)
    for (const update of calls.filter(call => call[1] === 'up' || call[1] === 'confirm')) {
      const { fleet, osPolicies } = publishedPolicy(update)
      const expected = kernelDeployment(kernelFor(fleet), fleet ? 4002 : 4001)
      const swap = osPolicies[0].resourceGroups[0].resources.at(-1).exec
      assert.ok(swap.validate.script.includes(expected.setup), 'validator must retain its deployed kernel')
      assert.ok(swap.enforce.script.includes(expected.enforce), 'enforcer must retain its deployed kernel')
      assert.match(swap.enforce.script, /TARGET="1\.2\.1"/)
    }
    checkRollbackReports(calls, cloud, receipt)
  })
}

test('manual rollback names a stopped canary with the wrong installed version and withholds the fleet and boot steps', async t => {
  rollbackRelease(t)
  const dir = mkdtempSync(join(tmpdir(), 'runner-rollback-'))
  t.after(() => rmSync(dir, { recursive: true, force: true }))
  const executable = join(dir, 'boxlite-runner')
  const bytes = 'fixture executable'
  writeFileSync(executable, bytes, { mode: 0o755 })
  writeFileSync(executable + '.installed-version', '1.2.3 ' + createHash('sha256').update(bytes).digest('hex') + '\n')
  const unit = join(dir, 'runner.service')
  writeFileSync(unit, 'fixture unit')
  const calls: string[][] = []
  const cloud = gcpFleet(calls)
  let compliant = false
  const run: RunCommand = (file, args) => {
    const result = cloud(file, args)
    if (file === 'pulumi' && args[0] === 'up') {
      assert.ok(args[3])
      const steps = JSON.parse(args[3]).flatMap((policy: any) => policy.resourceGroups ?? [])
        .flatMap((group: any) => group.resources)
      const script = steps.find((step: any) => step.id === 'swap-binary').exec.validate.script
        .replaceAll('/run/lock/', dir + '/')
        .replaceAll('/usr/local/bin/boxlite-runner', executable)
        .replaceAll('/etc/systemd/system/boxlite-runner.service', unit)
      const systemctl = `systemctl() {
  if [[ "$*" == *google-startup-scripts.service* ]]; then
    printf '%s\\n' LoadState=loaded Type=oneshot ActiveState=inactive SubState=dead Result=success ExecMainExitTimestampMonotonic=12345
  else return 1; fi
}`
      const validated = spawnSync('bash', ['-c', systemctl + '\n' + script], { encoding: 'utf8' })
      assert.match(validated.stderr, /Cannot verify the requested Runner 1.2.1 on disk/)
      assert.equal(validated.signal, null)
      compliant = validated.status === 100
    }
    if (args[2] === 'os-policy-assignment-reports' && !compliant) {
      const report = JSON.parse(result.stdout)
      report.osPolicyCompliances[0].complianceState = 'UNKNOWN'
      return ok(JSON.stringify(report))
    }
    return result
  }
  await assert.rejects(drive(['--stage', 'dev2', '--version', '1.2.1', '--allow-downgrade'], run, 'gcp'),
    /boxlite-app-dev2-runner did not report compliant/)
  assert.deepEqual(calls.filter(call => call[0] === 'pulumi').map(call => call.slice(1, 3)),
    [['up', 'boxlite-app-dev2-runner-binary']])
})
