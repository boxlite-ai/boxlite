import assert from 'node:assert/strict'
import { spawnWith } from '../src/upgrade-runners.ts'
import { test } from 'node:test'
import type { DeployRequest, DeployTarget, ProxyReleaseState } from '../src/deploy.ts'
import { deployWithProxyAdmission, type ProxyAdmissionCI } from '../src/proxy-admission.ts'
import { pauseStoppedGcpRunners, readStoppedRunnerSlots } from '../src/gcp-runner-rollout.ts'
import { runnerFleetFrom } from '../src/stack-env.ts'
import { verifyGcpProxyRollout } from '../src/gcp-proxy-rollout.ts'
import { verifyAwsProxyRollout } from '../src/aws-proxy-rollout.ts'
import { awsTarget } from '../src/sst.ts'

const flag = 'OUTBOUND_PROXY_REGISTRY_ENABLED'

function fixture(initial: boolean, initialQueueV1 = true) {
  let enabled = initial
  let queueV1 = initialQueueV1
  const actions: string[] = []
  const request: DeployRequest = {
    intent: 'deploy',
    stageEnvironment: { STACK_DOMAIN: 'stage.example.com', [flag]: 'true' },
    log: () => {},
  }
  const target = {
    async run(input: DeployRequest) {
      enabled = input.stageEnvironment?.[flag] === 'true'
      queueV1 = true
      actions.push(enabled ? 'apply-open' : 'apply-closed')
      return 0
    },
    async verifyProxyRollout() {
      assert.equal(enabled, false)
      actions.push('verify-rollout')
    },
  } as unknown as DeployTarget
  const read: typeof fetch = async (url) => {
    assert.equal(String(url), 'https://api.stage.example.com/api/v1/config')
    return Response.json(
      { capabilities: { outbound_proxy_registry_enabled: enabled } },
      { headers: queueV1 ? { 'x-boxlite-protected-job-protocol': 'v1' } : {} },
    )
  }
  return { actions, request, target, read }
}

test('first V2 release opens with only deployment identities and no tenant workload', async () => {
  const { actions, request, target, read } = fixture(false)
  assert.equal(await deployWithProxyAdmission(target, request, read), 0)
  assert.deepEqual(actions, ['apply-closed', 'verify-rollout', 'apply-open'])
  assert.equal(request.stageEnvironment?.[flag], 'true')
})

test('subsequent releases keep V2 admission open with one apply', async () => {
  const { actions, request, target, read } = fixture(true)
  assert.equal(await deployWithProxyAdmission(target, request, read), 0)
  assert.deepEqual(actions, ['apply-open'])
})

test('a scoped deployment preserves the existing admission state', async () => {
  for (const opened of [false, true]) {
    const { actions, request, target, read } = fixture(opened)
    assert.equal(await deployWithProxyAdmission(target, { ...request, components: 'api' }, read), 0)
    assert.deepEqual(actions, [opened ? 'apply-open' : 'apply-closed'])
  }
})

test('an API with only legacy V0 admission upgrades with protected dispatch closed', async () => {
  const { actions, request, target, read } = fixture(true, false)
  assert.equal(await deployWithProxyAdmission(target, request, read), 0)
  assert.deepEqual(actions, ['apply-closed', 'verify-rollout', 'apply-open'])
})

test('an explicitly enabled flag follows the first V2 rollout even with surrounding whitespace', async () => {
  const { actions, request, target, read } = fixture(true, false)
  request.stageEnvironment = { ...request.stageEnvironment, [flag]: ' true ' }
  assert.equal(await deployWithProxyAdmission(target, request, read), 0)
  assert.deepEqual(actions, ['apply-closed', 'verify-rollout', 'apply-open'])
})

test('AWS rollout reads the image tag from the deploy invocation', async (t) => {
  const tag = 'a'.repeat(40)
  const priorTag = process.env.BOXLITE_IMAGE_TAG
  process.env.BOXLITE_IMAGE_TAG = tag
  t.after(() => {
    if (priorTag === undefined) delete process.env.BOXLITE_IMAGE_TAG
    else process.env.BOXLITE_IMAGE_TAG = priorTag
  })
  const identityReached = new Error('selected deploy tag passed validation')
  const target = awsTarget({
    config: { root: '.', path: '.' },
    scope: { app: 'boxlite-app', stage: 'dev', region: 'us-east-1' } as Parameters<typeof awsTarget>[0]['scope'],
    identity: {
      assertUsableFor: async () => {},
      credentials: async () => {
        throw identityReached
      },
    },
    backend: {} as Parameters<typeof awsTarget>[0]['backend'],
  })
  await assert.rejects(target.verifyProxyRollout!({ intent: 'deploy', log: () => {} }), identityReached)
})

test('failed rollout verification leaves proxy admission closed', async () => {
  const { actions, request, target, read } = fixture(false)
  target.verifyProxyRollout = async () => {
    throw new Error('old API still present')
  }
  await assert.rejects(deployWithProxyAdmission(target, request, read), /old API still present/)
  assert.deepEqual(actions, ['apply-closed'])
})

test('a keyring reference opens admission after the deployed V2 fleet proves readiness', async () => {
  const { actions, request, target, read } = fixture(false)
  const adminKey = 'local-rollout-fixture'
  request.stageEnvironment = {
    STACK_DOMAIN: 'stage.example.com',
    OUTBOUND_PROXY_REGISTRY_KEYS: 'projects/local/secrets/proxy-keyring/versions/1',
    ADMIN_API_KEY: adminKey,
  }
  const names = ['default', 'runner-2']
  target.verifyProxyRollout = async () => {
    actions.push('verify-rollout')
    return { runners: names }
  }
  const fetchWith: typeof fetch = async (url, options) => {
    if (String(url).endsWith('/admin/runners/proxy-rollout-readiness')) {
      assert.deepEqual(JSON.parse(String(options?.body)), { runners: names })
      assert.equal(new Headers(options?.headers).get('authorization'), ['Bearer', adminKey].join(' '))
      actions.push('verify-v2-fleet')
      return Response.json({
        runners: names.map((name, index) => ({ name, runner_id: `runner-id-${index}`, process: `process-${index}` })),
      })
    }
    return read(url, options)
  }
  assert.equal(await deployWithProxyAdmission(target, request, fetchWith), 0)
  assert.deepEqual(actions, ['apply-closed', 'verify-rollout', 'verify-v2-fleet', 'apply-open'])
})

test('a missing V2 readiness result leaves admission closed', async () => {
  const { actions, request, target, read } = fixture(false)
  request.stageEnvironment = { ...request.stageEnvironment, ADMIN_API_KEY: 'local-rollout-fixture' }
  target.verifyProxyRollout = async () => ({ runners: ['default'] })
  const fetchWith: typeof fetch = async (url, options) =>
    String(url).endsWith('/admin/runners/proxy-rollout-readiness') ? Response.json({ runners: [] }) : read(url, options)
  await assert.rejects(deployWithProxyAdmission(target, request, fetchWith), /did not cover the expected V2 fleet/)
  assert.deepEqual(actions, ['apply-closed'])
})

for (const change of ['none', 'process', 'deployment']) {
  test(`GCP checks the opening Apply lock with rollout change: ${change}`, async () => {
    const { actions, request, target, read } = fixture(false)
    request.stageEnvironment = {
      ...request.stageEnvironment,
      ADMIN_API_KEY: 'local-rollout-fixture',
      DEFAULT_REGION_ID: 'dev-region',
    }
    const run = target.run
    const gcp = {
      ...target,
      cloud: 'gcp' as const,
      verifyProxyRollout: async () => ({
        runners: ['default'],
        deployment: change === 'deployment' && actions.includes('opening-lock') ? 'changed' : 'verified',
      }),
      async run(input: DeployRequest) {
        if (input.stageEnvironment?.[flag] === 'true') {
          actions.push('opening-lock')
          await input.beforeProxyOpen?.()
        }
        return run(input)
      },
    }
    const fetchWith: typeof fetch = async (url, options) => {
      if (!String(url).endsWith('/admin/runners/proxy-rollout-readiness')) return read(url, options)
      const { regionId } = JSON.parse(String(options?.body))
      actions.push(`probe-${regionId}`)
      return Response.json({
        runners: [
          {
            name: 'default',
            runner_id: 'runner-id',
            process: change === 'process' && actions.includes('opening-lock') ? 'changed' : 'verified',
          },
        ],
      })
    }
    const expected = ['apply-closed', 'probe-dev-region', 'opening-lock', 'probe-dev-region']
    const result = deployWithProxyAdmission(gcp, request, fetchWith)
    if (change === 'none') {
      assert.equal(await result, 0)
      expected.push('apply-open')
    } else {
      await assert.rejects(result, /Runner queue proof changed/)
    }
    assert.deepEqual(actions, expected)
  })
}

test('a failed admission apply is restored closed using the same artifacts', async () => {
  const { actions, request, target, read } = fixture(false)
  const fetchWith: typeof fetch = (url, options) =>
    actions.at(-1) === 'apply-open'
      ? Promise.resolve(Response.json({ capabilities: { outbound_proxy_registry_enabled: false } }))
      : read(url, options)
  await assert.rejects(deployWithProxyAdmission(target, request, fetchWith), /did not open proxy admission/)
  assert.deepEqual(actions, ['apply-closed', 'verify-rollout', 'apply-open', 'apply-closed'])
})

function ciRelease() {
  const { actions, request, target: base, read } = fixture(false)
  const reports: string[] = []
  request.log = (line) => reports.push(line)
  const target = { ...base, cloud: 'gcp' as const }
  const prefix = 'r101-201-501'
  let serving: ProxyReleaseState
  let handoff: ProxyReleaseState
  let configurationChanged = false
  let failConfigurationReadback = false
  let failReadback = false
  let replaceBeforeRollback = false
  const pinnedKeyring = 'projects/local/secrets/proxy-keyring/versions/1'
  delete request.stageEnvironment![flag]
  Object.assign(request.stageEnvironment!, {
    ADMIN_API_KEY: 'local-rollout-fixture',
    OUTBOUND_PROXY_REGISTRY_KEYS: pinnedKeyring,
  })
  target.readProxyRelease = async () => serving
  const verify = async () => {
    actions.push('verify-rollout')
    return { deployment: serving.revision, runners: ['default'] }
  }
  target.verifyProxyRollout = verify
  const apply = target.run
  target.run = async (input) => {
    const change = input.proxyRelease!
    if (replaceBeforeRollback && change.marker.endsWith('-rollback')) {
      serving = { ...serving, marker: 'other-release', revision: 'successor-revision' }
    }
    const artifacts = { apiImage: 'registry.example.com/api@sha256:fixed', runner: 'original-runner-checksum' }
    await change.check?.(artifacts)
    await input.beforeProxyOpen?.()
    assert.equal(input.stageEnvironment?.OUTBOUND_PROXY_REGISTRY_KEYS, pinnedKeyring)
    serving = { ...artifacts, marker: change.marker, revision: `revision-${actions.length}`, fleet: 'policy-1' }
    if (input.stageEnvironment?.[flag] === 'true' && failReadback) configurationChanged = true
    const status = await apply(input)
    await change.record?.(serving)
    return status
  }
  const fetchWith: typeof fetch = (url, options) => {
    if (String(url).endsWith('/admin/runners/proxy-rollout-readiness'))
      return Promise.resolve(Response.json({ runners: [{ name: 'default', runner_id: 'id', process: 'process' }] }))
    if (failReadback && actions.at(-1) === 'apply-open') return Promise.resolve(new Response(null, { status: 502 }))
    return read(url, options)
  }
  const ci: ProxyAdmissionCI = {
    prefix,
    attempt: '1',
    configurationChanged: async () => {
      if (failConfigurationReadback && actions.at(-1) === 'apply-open')
        throw new Error('configuration metadata temporarily unavailable')
      return configurationChanged ? { applied: '501', pending: '502' } : undefined
    },
    publish: async (state) => {
      handoff = state
    },
  }
  return {
    actions,
    reports,
    target,
    verify,
    handoff: () => handoff,
    deploy: () => deployWithProxyAdmission(target, request, fetchWith, ci),
    resume: (attempt: string) => deployWithProxyAdmission(target, request, fetchWith, { ...ci, handoff, attempt }),
    failAfterSwitch: (replace = false) => {
      failReadback = true
      replaceBeforeRollback = replace
    },
    drift: () => {
      configurationChanged = true
    },
    failPostOpenConfigurationRead: () => {
      failConfigurationReadback = true
    },
    changeFleet: () => {
      serving = { ...serving, fleet: 'different-policy' }
    },
  }
}

test('the first GCP admission job can retry a timeout without applying the closed deployment again', async () => {
  const release = ciRelease()
  assert.equal(await release.deploy(), 0)
  release.target.verifyProxyRollout = async () => {
    throw new Error('old API still serving its last request')
  }
  await assert.rejects(release.resume('1'), /old API still serving/)
  assert.deepEqual(release.actions, ['apply-closed'])
  release.target.verifyProxyRollout = release.verify
  assert.equal(await release.resume('2'), 0)
  assert.equal(await release.resume('3'), 0, 'a committed but unrecorded job result uses the serving release')
  assert.deepEqual(release.actions, ['apply-closed', 'verify-rollout', 'verify-rollout', 'apply-open'])
})

test('closed Apply can report deployed artifacts while the live rollout endpoints are unavailable', async () => {
  const release = ciRelease()
  const unavailable = async () => {
    throw new Error('temporarily unable to read Cloud Run')
  }
  release.target.readProxyRelease = unavailable
  release.target.verifyProxyRollout = unavailable
  assert.equal(await release.deploy(), 0)
  assert.deepEqual(release.actions, ['apply-closed'])
  assert.equal(release.handoff().marker, 'r101-201-501-1-closed')
})

test('replaying a verified open release reports the newer stage configuration without applying', async () => {
  const release = ciRelease()
  await release.deploy()
  assert.equal(await release.resume('1'), 0)
  release.drift()
  assert.equal(await release.resume('2'), 0)
  assert.deepEqual(release.actions, ['apply-closed', 'verify-rollout', 'verify-rollout', 'apply-open'])
  assert.ok(release.reports.some((line) => line.includes('staged generation 502 differs from applied generation 501')))
})

test('a metadata error after successful opening reports unknown configuration drift without closing', async () => {
  const release = ciRelease()
  await release.deploy()
  release.failPostOpenConfigurationRead()
  assert.equal(await release.resume('1'), 0)
  assert.deepEqual(release.actions, ['apply-closed', 'verify-rollout', 'verify-rollout', 'apply-open'])
  assert.ok(release.reports.some((line) => line.includes('could not compare the latest stage configuration')))
})

test('an opening failure closes the owned revision even if mstage changed after the decision', async () => {
  const release = ciRelease()
  await release.deploy()
  release.failAfterSwitch()
  await assert.rejects(release.resume('1'), /HTTP 502/)
  assert.deepEqual(release.actions, ['apply-closed', 'verify-rollout', 'verify-rollout', 'apply-open', 'apply-closed'])
  await assert.rejects(release.resume('2'), /Stage configuration changed/)
})

test('an opening failure cannot overwrite a successor after taking the compensation lock', async () => {
  const release = ciRelease()
  await release.deploy()
  release.failAfterSwitch(true)
  await assert.rejects(release.resume('1'), /deployment changed under the Pulumi lock/)
  assert.deepEqual(release.actions, ['apply-closed', 'verify-rollout', 'verify-rollout', 'apply-open'])
})

test('an old CI admission job rejects changed stage configuration and Runner rollout identity', async () => {
  const release = ciRelease()
  await release.deploy()
  release.drift()
  await assert.rejects(release.resume('1'), /Stage configuration changed/)
  release.changeFleet()
  await assert.rejects(release.resume('2'), /Runner fleet changed/)
  assert.deepEqual(release.actions, ['apply-closed'])
})

test('AWS waits for prior ECS tasks and load balancer targets to retire', async () => {
  let now = 0
  let retries = 0
  await verifyAwsProxyRollout({
    app: 'boxlite',
    stage: 'dev',
    region: 'us-east-1',
    tag: 'selected',
    clock: () => now,
    sleep: async (ms) => {
      retries++
      now += ms
    },
    run: (_command, args) => {
      let value: object
      switch (args[1]) {
        case 'get-resources':
          value = { ResourceTagMappingList: [{ ResourceARN: 'stage-cluster' }] }
          break
        case 'describe-services':
          value = {
            services: [
              {
                serviceName: 'Api',
                status: 'ACTIVE',
                taskDefinition: 'selected-task',
                desiredCount: 1,
                runningCount: 1,
                pendingCount: 0,
                deployments: [{ status: 'PRIMARY', taskDefinition: 'selected-task', rolloutState: 'COMPLETED' }],
                loadBalancers: [{ containerName: 'Api', targetGroupArn: 'api-targets' }],
              },
            ],
          }
          break
        case 'describe-task-definition':
          value = { taskDefinition: { containerDefinitions: [{ name: 'Api', image: 'repo/api:selected' }] } }
          break
        case 'list-tasks':
          value = { taskArns: [args.includes('STOPPED') ? 'prior' : 'current'] }
          break
        case 'describe-tasks':
          value = {
            tasks: [
              {
                taskArn: 'current',
                taskDefinitionArn: 'selected-task',
                lastStatus: 'RUNNING',
                attachments: [{ details: [{ name: 'privateIPv4Address', value: '10.0.0.1' }] }],
              },
              { taskArn: 'prior', taskDefinitionArn: 'prior-task', lastStatus: retries === 0 ? 'STOPPING' : 'STOPPED' },
            ],
          }
          break
        case 'describe-target-health':
          value = {
            TargetHealthDescriptions: [
              { Target: { Id: '10.0.0.1' }, TargetHealth: { State: 'healthy' } },
              ...(retries < 2 ? [{ Target: { Id: '10.0.0.2' }, TargetHealth: { State: 'draining' } }] : []),
            ],
          }
          break
        default:
          throw new Error(`Unexpected AWS test command ${args.slice(0, 2).join(' ')}`)
      }
      return { ok: true, status: 0, stdout: JSON.stringify(value), stderr: '' }
    },
  })
  assert.equal(retries, 2)
})

function gcpFixture(denyReports = false) {
  let now = Date.parse('2026-11-28T12:00:00Z')
  let reported = 0
  let sampled = 0
  const input: Parameters<typeof verifyGcpProxyRollout>[0] = {
    app: 'boxlite',
    stage: 'dev',
    project: 'test-project',
    region: 'us-central1',
    zone: 'us-central1-a',
    environment: { RUNNERS: '1' },
    log: () => {},
    clock: () => now,
    sleep: async (milliseconds) => {
      now += milliseconds
    },
    run: (_command, args) => {
      let output: object
      if (args[1] === 'revisions') {
        output = [
          { metadata: { name: 'current' } },
          { metadata: { name: 'prior' } },
          {
            metadata: { name: 'retired' },
            status: { conditions: [{ type: 'ResourcesAvailable', status: 'False', reason: 'Retired' }] },
          },
        ]
      } else if (args[0] === 'run') {
        output = {
          status: {
            latestReadyRevisionName: 'current',
            latestCreatedRevisionName: 'current',
            conditions: [{ type: 'Ready', status: 'True' }],
            traffic: [{ revisionName: 'current', percent: 100 }],
          },
        }
      } else if (args[2] === 'os-policy-assignments') {
        output = { revisionId: 'revision-2' }
      } else {
        reported++
        if (denyReports) {
          return { ok: false, status: 1, stdout: '', stderr: 'PERMISSION_DENIED: osPolicyAssignmentReports.get' }
        }
        output = {
          osPolicyAssignment: `test/${args[4]}@${reported < 2 ? 'revision-1' : 'revision-2'}`,
          osPolicyCompliances: ['runner-binary', 'runner-unit-env'].map((osPolicyId) => ({
            osPolicyId,
            complianceState: 'COMPLIANT',
          })),
        }
      }
      return { ok: true, status: 0, stdout: JSON.stringify(output), stderr: '' }
    },
    instanceCounts: async () => {
      sampled++
      const sample = (revision_name: string, state: 'active' | 'idle', count: string) => ({
        metric: { labels: { state } },
        resource: { labels: { revision_name } },
        points: [{ interval: { endTime: new Date(now - 120_000).toISOString() }, value: { int64Value: count } }],
      })
      const current = sample('current', 'active', '1')
      const priorActive = sample('prior', 'active', '0')
      if (sampled === 1) return [current]
      if (sampled === 2) return [current, priorActive]
      return [current, priorActive, sample('prior', 'idle', sampled === 3 ? '1' : '0')]
    },
  }
  return { input, reported: () => reported, sampled: () => sampled }
}

test('GCP waits for the current Runner policy and explicit retirement of the prior API', async () => {
  const { input, reported, sampled } = gcpFixture()
  await verifyGcpProxyRollout(input)
  assert.ok(reported() > 1)
  assert.equal(sampled(), 4)
})

test('GCP rejects a rollout command that stalls past its subprocess timeout', { timeout: 5_000 }, async () => {
  const { input } = gcpFixture()
  const run = spawnWith()
  let first = true
  await assert.rejects(
    verifyGcpProxyRollout({
      ...input,
      run: (command, args, timeoutMs?: number) => {
        if (!first) return input.run(command, args)
        first = false
        const { stdout } = input.run(command, args)
        return Reflect.apply(run, undefined, [
          process.execPath,
          ['-e', 'setTimeout(() => process.stdout.write(process.argv[1]), 400)', stdout],
          timeoutMs === undefined ? undefined : Math.min(timeoutMs, 50),
        ])
      },
    }),
    /CLI exceeded its timeout/,
  )
})

test('GCP rejects retirement evidence that returns after the overall deadline', async () => {
  const { input, sampled } = gcpFixture()
  await assert.rejects(
    verifyGcpProxyRollout({
      ...input,
      instanceCounts: async (...args) => {
        const counts = await input.instanceCounts!(...args)
        if (sampled() === 4) await input.sleep!(18 * 60_000)
        return counts
      },
    }),
    /was not verified before proxy admission/,
  )
})

test('GCP reports a denied Runner compliance read without waiting for rollout', async () => {
  const { input, reported } = gcpFixture(true)
  await assert.rejects(verifyGcpProxyRollout(input), /osPolicyAssignmentReportViewer/)
  assert.equal(reported(), 1)
})

test('GCP verifies and returns only the Runner slots selected for this rollout', async () => {
  const { input } = gcpFixture()
  const reportedHosts = new Set<string>()
  const environment = { RUNNERS: '4' }
  const fleet = runnerFleetFrom({ app: input.app, stage: input.stage, environment })
  const stoppedRunnerSlots = readStoppedRunnerSlots({
    fleet,
    project: input.project,
    zone: input.zone,
    run: () => ({
      ok: true,
      status: 0,
      stderr: '',
      stdout: JSON.stringify(
        fleet.map(({ nameTag }, index) => ({
          name: nameTag,
          status: index < 2 ? 'RUNNING' : 'TERMINATED',
        })),
      ),
    }),
  })
  const selected = {
    ...input,
    environment,
    stoppedRunnerSlots,
    run: (command: string, args: string[]) => {
      if (args[2] === 'os-policy-assignment-reports') {
        const host = args.find((arg) => arg.startsWith('--instance='))!
        reportedHosts.add(host)
        assert.doesNotMatch(host, /-runner-[34]$/)
      }
      return input.run(command, args)
    },
  }
  assert.deepEqual((await verifyGcpProxyRollout(selected)).runners, ['default', 'runner-2'])
  assert.deepEqual([...reportedHosts], ['--instance=boxlite-dev-runner', '--instance=boxlite-dev-runner-2'])
})

test('GCP holds selected stopped Runners independently of their existing scheduling flags', async () => {
  const calls: [string, string | undefined, BodyInit | null | undefined][] = []
  const base = 'https://api.stage.example.com/api/admin/runners'
  await pauseStoppedGcpRunners({
    names: ['runner-3', 'runner-4'],
    apiUrl: 'https://api.stage.example.com',
    adminKey: 'fixture',
    regionId: ' us ',
    log: () => {},
    request: async (url, init) => {
      calls.push([String(url), init?.method, init?.body])
      return init?.method === 'PATCH'
        ? Response.json({ changed: !String(url).includes('/r4/') })
        : Response.json([
            { id: 'r2', name: 'runner-2', unschedulable: false },
            { id: 'r3', name: 'runner-3', unschedulable: false },
            { id: 'r4', name: 'runner-4', unschedulable: true },
          ])
    },
  })
  assert.deepEqual(calls, [
    [`${base}?regionId=us`, undefined, undefined],
    [`${base}/r3/proxy-rollout-hold`, 'PATCH', JSON.stringify({ held: true })],
    [`${base}/r4/proxy-rollout-hold`, 'PATCH', JSON.stringify({ held: true })],
  ])
})

test('the legacy handoff writes on the compatible API and checks exact IDs without writes on legacy', async () => {
  const base = {
    names: ['runner-3'],
    apiUrl: 'https://api.stage.example.com',
    adminKey: 'fixture',
    regionId: 'us',
    log: () => {},
  }
  const legacyHoldIds = await pauseStoppedGcpRunners({
    ...base,
    legacy: true,
    request: async (_url, init) => {
      if (init?.method === 'PATCH') {
        assert.deepEqual(JSON.parse(String(init.body)), { held: true, legacy: true })
        return Response.json({ changed: true })
      }
      return Response.json([{ id: 'r3', name: 'runner-3', unschedulable: false }])
    },
  })
  for (const id of ['r3', 'replacement']) {
    const result = pauseStoppedGcpRunners({
      ...base,
      legacyHoldIds,
      request: async (_url, init) => {
        assert.equal(init?.method, undefined)
        return Response.json([{ id, name: 'runner-3', unschedulable: true }])
      },
    })
    if (id === 'r3') assert.deepEqual(await result, { 'runner-3': 'r3' })
    else await assert.rejects(result, /did not retain the scheduling pause/)
  }
})

test('GCP only reads registrations in the deployment region before pausing a stopped Runner', async () => {
  const calls: string[] = []
  await assert.rejects(
    pauseStoppedGcpRunners({
      names: ['runner-3'],
      apiUrl: 'https://api.stage.example.com',
      adminKey: 'fixture',
      regionId: 'dev-region',
      log: () => {},
      request: async (url) => {
        const request = new URL(String(url))
        calls.push(request.pathname)
        if (request.searchParams.get('regionId') === 'dev-region') return Response.json([])
        return Response.json([{ id: 'foreign-runner', name: 'runner-3' }])
      },
    }),
    /Could not identify the registration for stopped GCP Runner runner-3/,
  )
  assert.deepEqual(calls, ['/api/admin/runners'])
})

test('GCP can observe a stopped primary Runner for a preview', () => {
  assert.deepEqual(
    readStoppedRunnerSlots({
      fleet: runnerFleetFrom({ app: 'boxlite', stage: 'dev', environment: {} }),
      project: 'stage-project',
      zone: 'region-a',
      run: () => ({
        ok: true,
        status: 0,
        stderr: '',
        stdout: JSON.stringify([{ name: 'boxlite-dev-runner', status: 'TERMINATED' }]),
      }),
    }),
    new Set(['Runner']),
  )
})
