import assert from 'node:assert/strict'
import { test } from 'node:test'
import type { DeployRequest, DeployTarget } from '../src/deploy.ts'
import { deployWithProxyAdmission } from '../src/proxy-admission.ts'
import { verifyGcpProxyRollout } from '../src/gcp-proxy-rollout.ts'

const flag = 'OUTBOUND_PROXY_REGISTRY_ENABLED'

function fixture(initial: boolean, readiness = 204) {
  let enabled = initial
  const actions: string[] = []
  const request: DeployRequest = {
    intent: 'deploy',
    stageEnvironment: { STACK_DOMAIN: 'stage.example.com', [flag]: 'true' },
    log: () => {},
  }
  const target = {
    async run(input: DeployRequest) {
      enabled = input.stageEnvironment?.[flag] === 'true'
      actions.push(enabled ? 'apply-open' : 'apply-closed')
      return 0
    },
    async verifyProxyRollout() {
      assert.equal(enabled, false)
      actions.push('verify-rollout')
    },
  } as unknown as DeployTarget
  const read: typeof fetch = async (url, options) => {
    if (String(url) === 'https://api.stage.example.com/api/v1/proxies/_/rollout-readiness') {
      assert.equal(enabled, false)
      assert.equal(new Headers(options?.headers).get('authorization'), 'Bearer fixture')
      actions.push('verify-runner')
      return new Response(null, { status: readiness })
    }
    assert.equal(String(url), 'https://api.stage.example.com/api/v1/config')
    return Response.json({ capabilities: { outbound_proxy_registry_enabled: enabled } })
  }
  const smoke = async () => {
    assert.equal(enabled, true)
    actions.push('managed-create')
  }
  return { actions, request, target, read, smoke }
}

test('first managed proxy release opens after the existing rollout and verifies a managed create', async () => {
  const { actions, request, target, read, smoke } = fixture(false)
  assert.equal(await deployWithProxyAdmission(target, request, 'fixture', read, smoke), 0)
  assert.deepEqual(actions, ['apply-closed', 'verify-rollout', 'verify-runner', 'apply-open', 'managed-create'])
  assert.equal(request.stageEnvironment?.[flag], 'true')
})

test('subsequent releases use the regular deploy path', async () => {
  const { actions, request, target, read, smoke } = fixture(true)
  assert.equal(await deployWithProxyAdmission(target, request, undefined, read, smoke), 0)
  assert.deepEqual(actions, ['apply-open'])
})

test('a CI retry of an open release still requires the managed create', async () => {
  const { actions, request, target, read, smoke } = fixture(true)
  assert.equal(await deployWithProxyAdmission(target, request, 'fixture', read, smoke), 0)
  assert.deepEqual(actions, ['apply-open', 'managed-create'])
})

test('CI rejects a missing stage E2E key before applying to an open stage', async () => {
  const { actions, request, target, read, smoke } = fixture(true)
  await assert.rejects(deployWithProxyAdmission(target, request, '', read, smoke), /BOXLITE_ROLLOUT_TEST_API_KEY/)
  assert.deepEqual(actions, [])
})

test('failed rollout verification leaves proxy admission closed', async () => {
  const { actions, request, target, read, smoke } = fixture(false)
  target.verifyProxyRollout = async () => {
    throw new Error('old API still present')
  }
  await assert.rejects(deployWithProxyAdmission(target, request, 'fixture', read, smoke), /old API still present/)
  assert.deepEqual(actions, ['apply-closed'])
})

test('first release stays closed when only incompatible Runners are available', async () => {
  const { actions, request, target, read, smoke } = fixture(false, 503)
  await assert.rejects(deployWithProxyAdmission(target, request, 'fixture', read, smoke), /compatible HTTPS V0 Runner/)
  assert.deepEqual(actions, ['apply-closed', 'verify-rollout', 'verify-runner'])
})

test('failed managed smoke closes admission again using the same build', async () => {
  const { actions, request, target, read } = fixture(false)
  const smoke = async () => {
    throw new Error('managed create failed')
  }
  await assert.rejects(deployWithProxyAdmission(target, request, 'fixture', read, smoke), /managed create failed/)
  assert.deepEqual(actions, ['apply-closed', 'verify-rollout', 'verify-runner', 'apply-open', 'apply-closed'])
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

test('GCP reports a denied Runner compliance read without waiting for rollout', async () => {
  const { input, reported } = gcpFixture(true)
  await assert.rejects(verifyGcpProxyRollout(input), /osPolicyAssignmentReportViewer/)
  assert.equal(reported(), 1)
})
