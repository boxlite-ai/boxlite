// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI

import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import { resolve } from 'node:path'
import test from 'node:test'

// eslint-disable-next-line @nx/enforce-module-boundaries -- The policy tests exercise the shared CommonJS Runner model.
import runnerInventory from '../../runner/model/inventory.js'
// eslint-disable-next-line @nx/enforce-module-boundaries -- The policy tests exercise the shared CommonJS Runner state model.
import runnerStateBaseline from '../../runner/model/state-baseline.js'
import runnerPolicyDefinitions from './definitions.js'
import runnerPolicy from './validate.js'

const { CONTROL_PLANE_NAME_TAG, resolveRunnerInventory } = runnerInventory
const { createRunnerIdentityFingerprint, createRunnerSafetyFingerprint } = runnerStateBaseline
const { createRunnerPolicies } = runnerPolicyDefinitions
const { validateRunnerResource, validateRunnerStack } = runnerPolicy
const RUNNER_TYPE = 'aws:ec2/instance:Instance'
const SAFE_OPTIONS = { protect: true, ignoreChanges: ['ami', 'userDataBase64'] }
const SENSITIVE_PROPERTY_VALUE = 'sentinel-sensitive-user-data'
const RUNNER_POLICY_ENTRY = resolve(process.cwd(), 'policies/runner/index.ts')
const POLICY_STARTUP_BUDGET_MS = process.env.CI ? 30_000 : 10_000
const MISSING_BASELINE = /BOXLITE_RUNNER_STATE_BASELINE is required/
const SAFE_RUNNER_PROPERTIES = {
  associatePublicIpAddress: true,
  cpuOptions: { nestedVirtualization: 'enabled' },
  iamInstanceProfile: 'boxlite-dev-runner-profile',
  instanceType: 'c8i.2xlarge',
  metadataOptions: { httpEndpoint: 'enabled', httpPutResponseHopLimit: 1, httpTokens: 'required' },
  rootBlockDevice: { volumeSize: 100 },
  subnetId: 'subnet-123',
  vpcSecurityGroupIds: ['sg-456'],
}

function runnerResource(spec: any, overrides = {}) {
  return {
    type: RUNNER_TYPE,
    name: spec.resourceName,
    props: {
      ...SAFE_RUNNER_PROPERTIES,
      userDataBase64: SENSITIVE_PROPERTY_VALUE,
      tags: {
        Name: spec.nameTag,
        [CONTROL_PLANE_NAME_TAG]: spec.controlPlaneRunnerName,
      },
    },
    opts: SAFE_OPTIONS,
    ...overrides,
  }
}

function runnerBaseline(inventory: any, includedInventory = inventory) {
  const includedNames = new Set(includedInventory.map((runner: any) => runner.resourceName))
  return {
    version: 3,
    resources: Object.fromEntries(
      inventory
        .filter((runner: any) => includedNames.has(runner.resourceName))
        .map((runner: any) => [
          runner.resourceName,
          {
            inputFingerprint: createRunnerSafetyFingerprint(runnerResource(runner).props),
            identityFingerprint: createRunnerIdentityFingerprint(runnerResource(runner).props, runner.resourceName),
          },
        ]),
    ),
  }
}

function collectViolations(validate: any) {
  const violations: any[] = []
  validate((message: any) => violations.push(message))
  return violations
}

function runPolicyEntry(environment: NodeJS.ProcessEnv, timeout = POLICY_STARTUP_BUDGET_MS) {
  const startedAt = Date.now()
  const result = spawnSync(process.execPath, ['--import', 'tsx', RUNNER_POLICY_ENTRY], {
    encoding: 'utf8',
    env: environment,
    maxBuffer: 1024 * 1024,
    timeout,
  })
  return { result, elapsedMs: Date.now() - startedAt }
}

function assertMissingBaselineFailure(result: any, elapsedMs: number) {
  const diagnostics = JSON.stringify({
    elapsedMs,
    status: result.status,
    signal: result.signal,
    error: result.error ? { code: result.error.code, message: result.error.message } : null,
    stderr: result.stderr,
  })
  assert.equal(result.error, undefined, `Runner policy startup failed before exiting: ${diagnostics}`)
  assert.equal(result.signal, null, `Runner policy startup was terminated: ${diagnostics}`)
  assert.notEqual(result.status, 0, `Runner policy startup exited cleanly: ${diagnostics}`)
  assert.match(result.stderr, MISSING_BASELINE, diagnostics)
}

test('requires the serialized Runner state baseline before loading the policy pack', () => {
  const environment = { ...process.env }
  delete environment.DEFAULT_RUNNER_NAME
  delete environment.BOXLITE_RUNNER_STATE_BASELINE
  delete environment.RUNNERS

  const { result, elapsedMs } = runPolicyEntry(environment)

  assertMissingBaselineFailure(result, elapsedMs)
})

test('reports a Runner policy startup timeout separately from a missing baseline', () => {
  const result = spawnSync(process.execPath, ['-e', 'setInterval(() => {}, 1000)'], {
    encoding: 'utf8',
    env: process.env,
    maxBuffer: 1024 * 1024,
    timeout: 50,
  })

  assert.throws(
    () => assertMissingBaselineFailure(result, 50),
    (error: any) => {
      assert.match(error.message, /failed before exiting/)
      assert.match(error.message, /ETIMEDOUT/)
      assert.match(error.message, /SIGTERM/)
      return true
    },
  )
})

test('reports a Runner policy signal termination separately from a missing baseline', () => {
  const result = { status: null, signal: 'SIGKILL', error: undefined, stderr: '' }

  assert.throws(
    () => assertMissingBaselineFailure(result, 25),
    /Runner policy startup was terminated: .*"signal":"SIGKILL"/,
  )
})

test('reports a Runner policy spawn failure separately from a missing baseline', () => {
  const result = {
    status: null,
    signal: null,
    error: { code: 'ENOENT', message: 'missing executable' },
    stderr: '',
  }

  assert.throws(
    () => assertMissingBaselineFailure(result, 25),
    /Runner policy startup failed before exiting: .*"code":"ENOENT"/,
  )
})

test('requires a Runner state baseline when creating policy definitions', () => {
  assert.throws(() => createRunnerPolicies(resolveRunnerInventory({})), /Runner state baseline is required/)
})

test('accepts protected Runner resources with exact lifecycle, identity, and state', () => {
  const inventory = resolveRunnerInventory({ RUNNERS: '2', DEFAULT_RUNNER_NAME: 'primary' })
  const baseline = runnerBaseline(inventory)

  for (const spec of inventory) {
    assert.deepEqual(validateRunnerResource(runnerResource(spec), inventory, baseline), [])
    assert.deepEqual(
      validateRunnerResource(
        runnerResource(spec, { opts: { protect: true, ignoreChanges: ['userDataBase64', 'ami'] } }),
        inventory,
        baseline,
      ),
      [],
    )
  }
  assert.deepEqual(
    validateRunnerResource(
      {
        type: RUNNER_TYPE,
        name: 'Worker',
        props: { tags: { Name: 'unrelated-instance' } },
        opts: {},
      },
      inventory,
      baseline,
    ),
    [],
  )
})

test('rejects unsafe Runner lifecycle options without reporting property values', () => {
  const inventory = resolveRunnerInventory({})
  const baseline = runnerBaseline(inventory)
  const [spec] = inventory
  const cases = [
    {
      resource: runnerResource(spec, { opts: { ...SAFE_OPTIONS, protect: false } }),
      expected: ['Runner resources must keep deletion protection enabled.'],
    },
    {
      resource: runnerResource(spec, { opts: { protect: true, ignoreChanges: ['ami'] } }),
      expected: ['Runner resources must ignore only AMI and user-data changes.'],
    },
    {
      resource: runnerResource(spec, {
        opts: { protect: true, ignoreChanges: [...SAFE_OPTIONS.ignoreChanges, 'instanceType'] },
      }),
      expected: ['Runner resources must ignore only AMI and user-data changes.'],
    },
    {
      resource: runnerResource(spec, {
        opts: { protect: true, ignoreChanges: ['ami', 'userDataBase64', 'userDataBase64'] },
      }),
      expected: ['Runner resources must ignore only AMI and user-data changes.'],
    },
  ]

  for (const { resource, expected } of cases) {
    const violations = validateRunnerResource(resource, inventory, baseline)
    assert.deepEqual(violations, expected)
    assert.doesNotMatch(violations.join('\n'), new RegExp(SENSITIVE_PROPERTY_VALUE))
  }
})

test('rejects missing, mismatched, or unexpected Runner identities', () => {
  const inventory = resolveRunnerInventory({ RUNNERS: '2', DEFAULT_RUNNER_NAME: 'primary' })
  const baseline = runnerBaseline(inventory)
  const [defaultRunner, extraRunner] = inventory
  const missingIdentityTag = runnerResource(defaultRunner)
  delete missingIdentityTag.props.tags[CONTROL_PLANE_NAME_TAG]
  const mismatchedNameTag = runnerResource(extraRunner)
  mismatchedNameTag.props.tags.Name = 'boxlite-runner-9'
  const cases = [
    missingIdentityTag,
    mismatchedNameTag,
    runnerResource(defaultRunner, { type: 'aws:ec2/launchTemplate:LaunchTemplate' }),
    {
      type: RUNNER_TYPE,
      name: 'Canary',
      props: { tags: { Name: 'boxlite-runner-canary' } },
      opts: SAFE_OPTIONS,
    },
    {
      type: RUNNER_TYPE,
      name: 'Runner-runner-3',
      props: { tags: {} },
      opts: SAFE_OPTIONS,
    },
  ]

  assert.deepEqual(validateRunnerResource(cases[0], inventory, baseline), [
    'Runner identity tags must match the deployment inventory.',
  ])
  assert.deepEqual(validateRunnerResource(cases[1], inventory, baseline), [
    'Runner identity tags must match the deployment inventory.',
  ])
  assert.deepEqual(validateRunnerResource(cases[2], inventory, baseline), [
    'Runner resources must remain EC2 instances.',
  ])
  assert.deepEqual(validateRunnerResource(cases[3], inventory, baseline), [
    'Runner identity is not declared by the deployment inventory.',
  ])
  assert.deepEqual(validateRunnerResource(cases[4], inventory, baseline), [
    'Runner identity is not declared by the deployment inventory.',
  ])
})

test('rejects a deployment-config rename of an existing Runner identity', () => {
  const currentInventory = resolveRunnerInventory({ DEFAULT_RUNNER_NAME: 'current-name' })
  const desiredInventory = resolveRunnerInventory({ DEFAULT_RUNNER_NAME: 'renamed' })
  const baseline = runnerBaseline(currentInventory)

  assert.ok(
    validateRunnerResource(runnerResource(desiredInventory[0]), desiredInventory, baseline).includes(
      'Runner identity tags must match the current deployment state.',
    ),
  )
})

test('rejects incomplete or ambiguous Runner stacks', () => {
  const inventory = resolveRunnerInventory({ RUNNERS: '2', DEFAULT_RUNNER_NAME: 'primary' })
  const baseline = runnerBaseline(inventory)
  const resources = inventory.map((spec) => runnerResource(spec))

  assert.deepEqual(validateRunnerStack(resources, inventory, baseline), [])
  assert.deepEqual(validateRunnerStack(resources.slice(0, 1), inventory, baseline), [
    'Runner inventory is missing a declared resource.',
  ])
  assert.deepEqual(validateRunnerStack([...resources, runnerResource(inventory[1])], inventory, baseline), [
    'Runner inventory contains a duplicate declared resource.',
  ])
  assert.deepEqual(
    validateRunnerStack(
      [
        ...resources,
        {
          type: RUNNER_TYPE,
          name: 'Canary',
          props: { tags: { Name: 'boxlite-runner-canary' } },
          opts: SAFE_OPTIONS,
        },
      ],
      inventory,
      baseline,
    ),
    ['Runner inventory contains an undeclared resource.'],
  )
})

test('ignores unresolved properties on unrelated resources without weakening inventory checks', () => {
  const inventory = resolveRunnerInventory({ RUNNERS: '2' })
  const baseline = runnerBaseline(inventory)
  const unrelatedResource = {
    type: RUNNER_TYPE,
    name: 'VpcNatInstance',
    props: new Proxy(
      {},
      {
        get() {
          throw new Error('property value is unknown during preview')
        },
      },
    ),
    opts: {},
  }

  assert.deepEqual(validateRunnerResource(unrelatedResource, inventory, baseline), [])
  assert.deepEqual(validateRunnerStack([runnerResource(inventory[0]), unrelatedResource], inventory, baseline), [
    'Runner inventory is missing a declared resource.',
  ])
})

test('rejects protected Runner property drift even when no preview event is available', () => {
  const inventory = resolveRunnerInventory({})
  const baseline = runnerBaseline(inventory)
  const [spec] = inventory

  for (const changedProperties of [
    { instanceType: 'c8i.4xlarge' },
    { subnetId: 'subnet-other' },
    { vpcSecurityGroupIds: ['sg-other'] },
    { iamInstanceProfile: 'other-profile' },
    { rootBlockDevice: { volumeSize: 200 } },
    { metadataOptions: { httpEndpoint: 'enabled', httpPutResponseHopLimit: 2, httpTokens: 'required' } },
    { cpuOptions: { nestedVirtualization: 'disabled' } },
    { associatePublicIpAddress: false },
    { rootBlockDevice: { volumeSize: 100, encrypted: false } },
    { disableApiTermination: true },
  ]) {
    const resource = runnerResource(spec)
    resource.props = { ...resource.props, ...changedProperties }
    assert.ok(
      validateRunnerResource(resource, inventory, baseline).includes(
        'Runner protected properties must match the current deployment state.',
      ),
    )
  }
})

test('creates every declared Runner the deployment state does not hold yet', () => {
  // Growth needs no per-run permission. Raising RUNNERS is the decision; this pack's job is the
  // hosts that already exist, and a declared instance the state lacks is not one of them.
  const inventory = resolveRunnerInventory({ RUNNERS: '3' })
  const baseline = runnerBaseline(inventory, inventory.slice(0, 1))
  const resources = inventory.map((spec) => runnerResource(spec))

  assert.deepEqual(validateRunnerResource(resources[1], inventory, baseline), [])
  assert.deepEqual(validateRunnerResource(resources[2], inventory, baseline), [])
  assert.deepEqual(validateRunnerStack(resources, inventory, baseline), [])
})

test('rejects Runner properties that cannot be resolved during preview', () => {
  const inventory = resolveRunnerInventory({})
  const baseline = runnerBaseline(inventory)
  const resource: any = runnerResource(inventory[0])
  resource.props.subnetId = new Proxy(
    {},
    {
      get() {
        throw new Error('property value is unknown during preview')
      },
    },
  )

  assert.ok(
    validateRunnerResource(resource, inventory, baseline).includes(
      'Runner protected properties could not be resolved for comparison.',
    ),
  )
})

test('reports unresolved Runner identity-tag properties as policy violations', () => {
  const inventory = resolveRunnerInventory({})
  const baseline = runnerBaseline(inventory)
  const resource = runnerResource(inventory[0])
  resource.props.tags = new Proxy(resource.props.tags, {
    get() {
      throw new Error('tag value is unknown during preview')
    },
  })

  const violations = validateRunnerResource(resource, inventory, baseline)
  assert.ok(violations.includes('Runner identity tags must match the deployment inventory.'))
})

test('wires mandatory resource and stack validators to policy reports', () => {
  const inventory = resolveRunnerInventory({ RUNNERS: '2' })
  const baseline = runnerBaseline(inventory)
  const policies = createRunnerPolicies(inventory, baseline)
  assert.deepEqual(
    policies.map(({ name, enforcementLevel }) => ({ name, enforcementLevel })),
    [
      { name: 'runner-instance-contract', enforcementLevel: 'mandatory' },
      { name: 'runner-inventory-complete', enforcementLevel: 'mandatory' },
    ],
  )

  const resourcePolicy = policies[0]
  const stackPolicy = policies[1]
  assert.ok(resourcePolicy?.validateResource)
  assert.ok(stackPolicy?.validateStack)
  assert.deepEqual(
    collectViolations((reportViolation: any) =>
      resourcePolicy.validateResource!(
        runnerResource(inventory[0], { opts: { ...SAFE_OPTIONS, protect: false } }),
        reportViolation,
      ),
    ),
    ['Runner resources must keep deletion protection enabled.'],
  )
  assert.deepEqual(
    collectViolations((reportViolation: any) =>
      stackPolicy.validateStack!({ resources: [runnerResource(inventory[0])] }, reportViolation),
    ),
    ['Runner inventory is missing a declared resource.'],
  )
})

test('a Runner this deploy creates still owes every lifecycle and identity guarantee', () => {
  const inventory = resolveRunnerInventory({ RUNNERS: '2' })
  const baseline = runnerBaseline(inventory, inventory.slice(0, 1))
  const [, extraRunner] = inventory
  const mismatchedNameTag = runnerResource(extraRunner)
  mismatchedNameTag.props.tags.Name = 'boxlite-runner-9'

  assert.deepEqual(
    validateRunnerResource(runnerResource(extraRunner, { opts: { ...SAFE_OPTIONS, protect: false } }), inventory, baseline),
    ['Runner resources must keep deletion protection enabled.'],
  )
  assert.deepEqual(
    validateRunnerResource(
      runnerResource(extraRunner, { opts: { protect: true, ignoreChanges: ['ami'] } }),
      inventory,
      baseline,
    ),
    ['Runner resources must ignore only AMI and user-data changes.'],
  )
  assert.deepEqual(validateRunnerResource(mismatchedNameTag, inventory, baseline), [
    'Runner identity tags must match the deployment inventory.',
  ])
  assert.deepEqual(
    validateRunnerResource(
      runnerResource(extraRunner, { type: 'aws:ec2/launchTemplate:LaunchTemplate' }),
      inventory,
      baseline,
    ),
    ['Runner resources must remain EC2 instances.'],
  )
})

test('creating one Runner never waives the guards on a Runner that already exists', () => {
  // The two checks a create skips are skipped because it has no state to be compared against, not
  // because the run is permitted to change hosts that do.
  const inventory = resolveRunnerInventory({ RUNNERS: '3' })
  const baseline = runnerBaseline(inventory, inventory.slice(0, 2))
  const resource = runnerResource(inventory[1])
  resource.props = { ...resource.props, instanceType: 'c8i.4xlarge' }

  assert.deepEqual(validateRunnerResource(resource, inventory, baseline), [
    'Runner protected properties must match the current deployment state.',
  ])
  assert.deepEqual(validateRunnerResource(runnerResource(inventory[2]), inventory, baseline), [])
})

test('a Runner the inventory has stopped declaring is refused, in either validator', () => {
  // Scaling DOWN is the other direction of the same drift, and the one this pack still refuses:
  // Pulumi reads an undeclared protected resource as a delete of a host holding live microVMs.
  const currentInventory = resolveRunnerInventory({ RUNNERS: '2' })
  const desiredInventory = resolveRunnerInventory({ RUNNERS: '1' })
  const baseline = runnerBaseline(currentInventory)
  const resources = desiredInventory.map((spec) => runnerResource(spec))

  assert.deepEqual(validateRunnerStack(resources, desiredInventory, baseline), [
    'Runner inventory must keep declaring every Runner the deployment state holds.',
  ])
  // Reached the other way — the instance still in the plan — it is an undeclared identity.
  assert.deepEqual(validateRunnerResource(runnerResource(currentInventory[1]), desiredInventory, baseline), [
    'Runner identity is not declared by the deployment inventory.',
  ])
})
