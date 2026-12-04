import assert from 'node:assert/strict'
import test, { type TestContext } from 'node:test'
import { awsRunnerProvider } from '../stack/providers/aws/runners.ts'
import { gcpRunnerProvider } from '../stack/providers/gcp/runners.ts'
import type { RunnerRequest } from '../stack/runners.ts'

// Record actual provider declarations; this does not simulate Pulumi state reconciliation.
const captureResources = (t: TestContext) => {
  const resources = new Map<string, { args: any; options: any }>()
  const unwrap = (value: any): any => value?.value ?? value
  const output = (value: any): any => ({ value, apply: (fn: (value: any) => any) => output(fn(value)) })
  class Resource {
    [key: string]: any
    constructor(name: string, args: any, options: any = {}) {
      resources.set(name, { args, options })
      Object.assign(this, args, { id: output(name), name: output(name), arn: output(`${name}-arn`) })
    }
  }
  const constructors = new Proxy(
    {},
    {
      get: (_, name) => (name === 'getAmiOutput' ? () => ({ id: output('ami') }) : Resource),
    },
  )
  const globals = {
    gcp: new Proxy({}, { get: () => constructors }),
    aws: new Proxy({}, { get: () => constructors }),
    command: { local: constructors },
    $jsonStringify: (input: unknown) => output(JSON.stringify(input, (_, v) => unwrap(v))),
    $app: { name: 'boxlite-app', stage: 'dev' },
    $util: { output, secret: output },
    $resolve: (values: any[]) => output(values.map(unwrap)),
  }
  for (const [key, value] of Object.entries(globals)) {
    const previous = Object.getOwnPropertyDescriptor(globalThis, key)
    Object.defineProperty(globalThis, key, { configurable: true, value })
    t.after(() =>
      previous ? Object.defineProperty(globalThis, key, previous) : Reflect.deleteProperty(globalThis, key),
    )
  }
  return { resources, output }
}

const requestFor = (size: RunnerRequest['size'] = 'large'): RunnerRequest => ({
  size,
  rootDiskGb: 100,
  nestedVirtualization: true,
  fleet: [
    {
      slot: { resourceName: 'Runner', nameTag: 'boxlite-app-dev-runner', controlPlaneRunnerName: 'default' },
      token: 'runner-token',
    },
  ],
  binary: {
    source: 'release',
    identity: '0.11.0',
    transport: 'https',
    tarballUrl: 'https://example.invalid/runner.tar.gz',
    checksumUrl: 'https://example.invalid/runner.tar.gz.sha256',
    tarballName: 'runner.tar.gz',
  },
  apiUrl: 'https://api.example.invalid',
  otlpUrl: 'http://otel:4317',
  registryProxyHost: null,
  checkpointBucket: null,
  environment: {},
  secrets: {},
})

const common = { artifactsBucket: 'artifacts', adminApiKey: 'admin', regionId: 'region', dependsOn: [] }

const gcpProvider = (output: (value: any) => any) =>
  gcpRunnerProvider({
    ...common,
    project: 'project',
    zone: 'us-east5-a',
    volumePrefix: 'boxlite-volume',
    placement: { cloud: 'gcp', subnetwork: output('subnet'), serviceAccount: output('runner@example.invalid') } as any,
  })

test('GCP checkpoint object access names only the configured archive bucket', (t) => {
  const { resources, output } = captureResources(t)
  const provider = gcpProvider(output)
  const bucket = output('boxlite-app-dev-checkpoints')
  provider({ ...requestFor(), checkpointBucket: bucket })

  const grant = resources.get('RunnerCheckpointObjects')!
  assert.ok(grant)
  assert.equal(grant.args.bucket, bucket)
  assert.equal(grant.args.role, 'roles/storage.objectUser')
  assert.equal(grant.args.member.value, 'serviceAccount:runner@example.invalid')
  assert.equal('project' in grant.args, false)

  resources.clear()
  provider(requestFor())
  assert.equal(resources.has('RunnerCheckpointObjects'), false)
})

test('GCP keeps existing machine types while supplying the requested size for new hosts', (t) => {
  const { resources, output } = captureResources(t)
  const provider = gcpProvider(output)
  for (const [size, machineType] of [
    ['small', 'n4-standard-4'],
    ['large', 'n4-standard-16'],
    ['xlarge', 'n4-standard-32'],
    ['2xlarge', 'n4-standard-64'],
  ] as const) {
    provider(requestFor(size))
    const host = resources.get('Runner')!
    assert.equal(host.args.machineType, machineType)
    assert.deepEqual(host.options.ignoreChanges, ['machineType', 'bootDisk', 'metadataStartupScript', 'attachedDisks'])
    assert.equal(host.args.deletionProtection, true)
    assert.equal(host.options.protect, true)
  }
  provider({ ...requestFor('small'), machineTypes: { small: 'n4-standard-8' } })
  assert.equal(resources.get('Runner')!.args.machineType, 'n4-standard-8')
})

test('GCP honors an explicit data disk capacity and retains the default and disk protections', (t) => {
  const { resources, output } = captureResources(t)
  const provider = gcpProvider(output)
  const request = { ...requestFor(), dataDiskGb: 2048 }
  provider(request)
  const disk = resources.get('RunnerData')!
  assert.equal(disk.args.size, 2048)
  assert.equal(disk.args.provisionedIops, 3600)
  assert.equal(disk.args.provisionedThroughput, 290)
  assert.deepEqual(disk.options.ignoreChanges, ['size', 'provisionedIops', 'provisionedThroughput'])
  assert.equal(disk.options.protect, true)
  for (const size of ['small', 'medium', 'large'] as const) {
    provider(requestFor(size))
    assert.equal(resources.get('RunnerData')!.args.size, 200)
  }
})

test('AWS refuses a GCP data disk size before creating resources', (t) => {
  const { resources } = captureResources(t)
  const provider = awsRunnerProvider({
    ...common,
    region: 'us-east-1',
    placement: { cloud: 'aws', exposure: 'egress-only-public', subnets: ['subnet'], securityGroups: [] } as any,
  })
  const request = { ...requestFor(), dataDiskGb: 2048 }
  assert.throws(() => provider(request), /AWS runners do not support dataDiskGb; configure rootDiskGb instead/)
  assert.equal(resources.size, 0)
  provider({ ...requestFor('2xlarge'), machineTypes: { '2xlarge': 'c8i.12xlarge' } })
  assert.equal(resources.get('Runner')!.args.instanceType, 'c8i.12xlarge')
  assert.equal(resources.get('Runner')!.args.rootBlockDevice.volumeSize, 100)
})

test('GCP orders configure-thp conditionally around converge-unit-environment depending on KRUN_USE_THP', (t) => {
  const { resources, output } = captureResources(t)
  const provider = gcpProvider(output)
  const secretFetch = () => ({ url: output('https://fetch.example.test'), enrolledInstanceIds: output(['12345']) })

  for (const runnerEnv of [undefined, '{}', '{"KRUN_USE_THP":"0"}']) {
    resources.clear()
    provider({
      ...requestFor(),
      environment: runnerEnv === undefined ? {} : { BOXLITE_RUNNER_ENV: runnerEnv },
    })
    const assignment = resources.get('RunnerBinary')
    assert.ok(assignment)
    const policyIds = assignment.args.osPolicies.map((policy: any) => policy.id)
    assert.equal(policyIds.includes('runner-thp'), false)
    assert.deepEqual(policyIds, ['runner-binary', 'runner-nfs-client', 'runner-unit-env'])
    const unitEnv = assignment.args.osPolicies.find((policy: any) => policy.id === 'runner-unit-env')
    assert.equal(unitEnv.resourceGroups.length, 1)
    assert.deepEqual(
      unitEnv.resourceGroups[0].resources.map((resource: any) => resource.id),
      ['converge-unit-environment', 'configure-thp'],
    )

    resources.clear()
    provider({
      ...requestFor(),
      environment: runnerEnv === undefined ? {} : { BOXLITE_RUNNER_ENV: runnerEnv },
      deploySecretFetch: secretFetch,
    })
    const enrolledBinary = resources.get('RunnerBinary')
    assert.ok(enrolledBinary)
    const enrolled = enrolledBinary.args.osPolicies.find((policy: any) => policy.id === 'runner-enrolled-binary')
    assert.equal(enrolled.resourceGroups.length, 1)
    assert.deepEqual(
      enrolled.resourceGroups[0].resources.map((resource: any) => resource.id),
      ['converge-unit-environment', 'swap-binary', 'configure-thp'],
    )
  }

  resources.clear()
  provider({
    ...requestFor(),
    environment: { BOXLITE_RUNNER_ENV: '{"KRUN_USE_THP":"1"}' },
  })
  const optInAssignment = resources.get('RunnerBinary')
  assert.ok(optInAssignment)
  const optInUnitEnv = optInAssignment.args.osPolicies.find((policy: any) => policy.id === 'runner-unit-env')
  assert.equal(optInUnitEnv.resourceGroups.length, 1)
  assert.deepEqual(
    optInUnitEnv.resourceGroups[0].resources.map((resource: any) => resource.id),
    ['configure-thp', 'converge-unit-environment'],
  )

  resources.clear()
  provider({
    ...requestFor(),
    environment: { BOXLITE_RUNNER_ENV: '{"KRUN_USE_THP":"1"}' },
    deploySecretFetch: secretFetch,
  })
  const optInEnrolledAssignment = resources.get('RunnerBinary')
  assert.ok(optInEnrolledAssignment)
  const optInEnrolled = optInEnrolledAssignment.args.osPolicies.find(
    (policy: any) => policy.id === 'runner-enrolled-binary',
  )
  assert.equal(optInEnrolled.resourceGroups.length, 1)
  assert.deepEqual(
    optInEnrolled.resourceGroups[0].resources.map((resource: any) => resource.id),
    ['configure-thp', 'converge-unit-environment', 'swap-binary'],
  )

  for (const invalidEnv of ['{', 'null', '[]', '{"KRUN_USE_THP":1}']) {
    resources.clear()
    assert.throws(
      () =>
        provider({
          ...requestFor(),
          environment: { BOXLITE_RUNNER_ENV: invalidEnv },
        }),
      /BOXLITE_RUNNER_ENV/,
    )
    assert.equal(resources.size, 0)
  }
})

test('GCP boot installs THP before starting the runner while AWS boot omits THP setup', (t) => {
  const { resources, output } = captureResources(t)
  const gcp = gcpProvider(output)
  gcp(requestFor())
  const gcpHost = resources.get('Runner')
  assert.ok(gcpHost)
  const gcpScript: string = gcpHost.args.metadataStartupScript.value
  const installThp = gcpScript.indexOf('\ninstall_runner_thp\n')
  assert.ok(installThp >= 0, 'GCP boot script did not install host THP policy')
  assert.ok(installThp < gcpScript.indexOf('systemctl start boxlite-runner'))

  resources.clear()
  const aws = awsRunnerProvider({
    ...common,
    region: 'us-east-1',
    placement: { cloud: 'aws', exposure: 'egress-only-public', subnets: ['subnet'], securityGroups: [] } as any,
  })
  aws(requestFor())
  const awsHost = resources.get('Runner')
  assert.ok(awsHost)
  const awsUserData = Buffer.from(awsHost.args.userDataBase64.value, 'base64').toString('utf8')
  assert.doesNotMatch(awsUserData, /install_runner_thp/)
  assert.doesNotMatch(awsUserData, /boxlite-thp\.conf/)
})
