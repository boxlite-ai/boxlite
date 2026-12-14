import assert from 'node:assert/strict'
import { createHash } from 'node:crypto'
import test, { type TestContext } from 'node:test'
import * as pulumi from '@pulumi/pulumi'
import { awsRunnerProvider } from '../stack/providers/aws/runners.ts'
import { gcpRunnerProvider } from '../stack/providers/gcp/runners.ts'
import type { RunnerRequest } from '../stack/runners.ts'

const isDeferred = (value: any): boolean =>
  Boolean(value) && (typeof value.then === 'function' || (typeof value.apply === 'function' && !('value' in value)))

const resolveInput = async (value: any): Promise<any> => {
  if (value && typeof value.promise === 'function') return resolveInput(await value.promise())
  if (value && typeof value.then === 'function') return resolveInput(await value)
  if (value && typeof value.apply === 'function') {
    return 'value' in value
      ? resolveInput(value.value)
      : new Promise((resolve, reject) => {
          try {
            value.apply((resolved: any) => {
              resolveInput(resolved).then(resolve, reject)
            })
          } catch (error) {
            reject(error)
          }
        })
  }
  return value
}

const asyncOutput = (promise: Promise<any>): any => {
  promise.catch(() => {})
  return {
    promise: () => promise,
    apply: (fn: (value: any) => any) => asyncOutput(promise.then((resolved) => resolveInput(fn(resolved)))),
  }
}

function recorded<T>(resources: Map<string, T>, name: string): T {
  const resource = resources.get(name)
  assert.ok(resource, `expected the provider to declare ${name}`)
  return resource
}

// Record actual provider declarations; this does not simulate Pulumi state reconciliation.
const captureResources = (t: TestContext) => {
  const resources = new Map<string, { args: any; options: any; resource: any }>()
  const unwrap = (value: any): any => value?.value ?? value
  const output = (value: any): any =>
    value?.apply ? value : { value, apply: (fn: (value: any) => any) => output(fn(value)) }
  class Resource {
    [key: string]: any
    constructor(name: string, args: any, options: any = {}) {
      resources.set(name, { args, options, resource: this })
      Object.assign(this, args, {
        id: output(
          name.endsWith('DataDisk') ? 'vol-' + createHash('sha256').update(name).digest('hex').slice(0, 17) : name,
        ),
        name: output(name),
        arn: output(`${name}-arn`),
      })
    }
  }
  const constructors = new Proxy(
    {},
    {
      get: (_, name) =>
        name === 'getAmiOutput'
          ? () => ({ id: output('ami') })
          : name === 'getSubnetOutput'
            ? () => ({ availabilityZone: output('us-east-1a') })
            : Resource,
    },
  )
  const globals = {
    gcp: new Proxy({}, { get: () => constructors }),
    aws: new Proxy({}, { get: () => constructors }),
    command: { local: constructors },
    $jsonStringify: (input: unknown) => output(JSON.stringify(input, (_, v) => unwrap(v))),
    $app: { name: 'boxlite-app', stage: 'dev' },
    $util: { output, secret: output },
    $resolve: (values: any[]) =>
      values.some(isDeferred) ? asyncOutput(Promise.all(values.map(resolveInput))) : output(values.map(unwrap)),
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

  const grant = recorded(resources, 'RunnerCheckpointObjects')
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
    const host = recorded(resources, 'Runner')
    assert.equal(host.args.machineType, machineType)
    assert.deepEqual(host.options.ignoreChanges, ['machineType', 'bootDisk', 'metadataStartupScript', 'attachedDisks'])
    assert.equal(host.args.deletionProtection, true)
    assert.equal(host.options.protect, true)
  }
  provider({ ...requestFor('small'), machineTypes: { small: 'n4-standard-8' } })
  assert.equal(recorded(resources, 'Runner').args.machineType, 'n4-standard-8')
})

test('GCP honors an explicit data disk capacity and retains the default and disk protections', (t) => {
  const { resources, output } = captureResources(t)
  const provider = gcpProvider(output)
  const request = { ...requestFor(), dataDiskGb: 2048 }
  provider(request)
  const disk = recorded(resources, 'RunnerData')
  assert.equal(disk.args.size, 2048)
  assert.equal(disk.args.provisionedIops, 3600)
  assert.equal(disk.args.provisionedThroughput, 290)
  assert.deepEqual(disk.options.ignoreChanges, ['size', 'provisionedIops', 'provisionedThroughput'])
  assert.equal(disk.options.protect, true)
  for (const size of ['small', 'medium', 'large'] as const) {
    provider(requestFor(size))
    assert.equal(recorded(resources, 'RunnerData').args.size, 200)
  }
})

const awsProvider = () =>
  awsRunnerProvider({
    stateBucket: 'fixture-state',
    ...common,
    accountId: '123456789012',
    region: 'us-east-1',
    placement: { cloud: 'aws', exposure: 'egress-only-public', subnets: ['subnet'], securityGroups: [] } as any,
  })

test('AWS refuses GCP runner placement before creating resources', (t) => {
  const { resources } = captureResources(t)
  const provider = awsProvider()
  assert.throws(() => provider({ ...requestFor(), runnerZone: 'asia-southeast1-c' }), /only to GCP/)
  assert.equal(resources.size, 0)
})

test('GCP orders configure-thp conditionally around converge-unit-environment depending on KRUN_USE_THP', async (t) => {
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
      (await resolveInput(unitEnv.resourceGroups[0].resources)).map((resource: any) => resource.id),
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
      (await resolveInput(enrolled.resourceGroups[0].resources)).map((resource: any) => resource.id),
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
    (await resolveInput(optInUnitEnv.resourceGroups[0].resources)).map((resource: any) => resource.id),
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
    (await resolveInput(optInEnrolled.resourceGroups[0].resources)).map((resource: any) => resource.id),
    ['configure-thp', 'converge-unit-environment', 'swap-binary'],
  )

  for (const invalidEnv of ['{', 'null', '[]', '{"KRUN_USE_THP":1}']) {
    resources.clear()
    await assert.rejects(
      async () => {
        provider({
          ...requestFor(),
          environment: { BOXLITE_RUNNER_ENV: invalidEnv },
        })
        const assignment = resources.get('RunnerBinary')
        assert.ok(assignment)
        const unitEnv = assignment.args.osPolicies.find((policy: any) => policy.id === 'runner-unit-env')
        await resolveInput(unitEnv.resourceGroups[0].resources)
      },
      /BOXLITE_RUNNER_ENV/,
    )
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
  awsProvider()(requestFor())
  const awsHost = resources.get('Runner')
  assert.ok(awsHost)
  const awsUserData = Buffer.from(awsHost.args.userDataBase64.value, 'base64').toString('utf8')
  assert.doesNotMatch(awsUserData, /install_runner_thp/)
  assert.doesNotMatch(awsUserData, /boxlite-thp\.conf/)
})

test('GCP derives THP step ordering when BOXLITE_RUNNER_ENV is a string, Pulumi Output, or Promise', async (t) => {
  const { resources, output } = captureResources(t)
  const provider = gcpProvider(output)
  const secretFetch = () => ({ url: output('https://fetch.example.test'), enrolledInstanceIds: output(['12345']) })

  for (const [kind, wrap] of [
    ['string', (value: string) => value],
    ['pulumi.output', (value: string) => pulumi.output(value) as unknown as $util.Input<string>],
    ['Promise', (value: string) => Promise.resolve(value)],
  ] as const) {
    for (const [runnerEnv, deploySecretFetch, policyId, expected] of [
      ['{"KRUN_USE_THP":"1"}', false, 'runner-unit-env', ['configure-thp', 'converge-unit-environment']],
      ['{"KRUN_USE_THP":"1"}', true, 'runner-enrolled-binary', ['configure-thp', 'converge-unit-environment', 'swap-binary']],
      ['{"KRUN_USE_THP":"0"}', false, 'runner-unit-env', ['converge-unit-environment', 'configure-thp']],
      ['{"KRUN_USE_THP":"0"}', true, 'runner-enrolled-binary', ['converge-unit-environment', 'swap-binary', 'configure-thp']],
    ] as const) {
      resources.clear()
      provider({
        ...requestFor(),
        environment: { BOXLITE_RUNNER_ENV: wrap(runnerEnv) },
        ...(deploySecretFetch ? { deploySecretFetch: secretFetch } : {}),
      })
      const assignment = resources.get('RunnerBinary')
      assert.ok(assignment, `${kind} failed to create RunnerBinary`)
      const policy = assignment.args.osPolicies.find((entry: any) => entry.id === policyId)
      assert.ok(policy, `${kind} missing policy ${policyId}`)
      const resolvedResources = await resolveInput(policy.resourceGroups[0].resources)
      assert.deepEqual(
        resolvedResources.map((resource: any) => resource.id),
        expected,
        `unexpected step order for ${kind} (${runnerEnv}, enrolled=${deploySecretFetch})`,
      )
    }

    for (const invalidEnv of ['{', 'null', '[]', '{"KRUN_USE_THP":1}']) {
      resources.clear()
      await assert.rejects(
        async () => {
          provider({
            ...requestFor(),
            environment: { BOXLITE_RUNNER_ENV: wrap(invalidEnv) },
          })
          const assignment = resources.get('RunnerBinary')
          assert.ok(assignment, `${kind} invalid env failed before creating RunnerBinary`)
          const unitEnv = assignment.args.osPolicies.find((entry: any) => entry.id === 'runner-unit-env')
          await resolveInput(unitEnv.resourceGroups[0].resources)
        },
        /BOXLITE_RUNNER_ENV/,
        `expected BOXLITE_RUNNER_ENV validation error for ${kind}: ${invalidEnv}`,
      )
    }
  }
})

test('AWS provisions an independently retained encrypted gp3 disk for each host', (t) => {
  const { resources } = captureResources(t)
  const provider = awsProvider()
  provider({ ...requestFor('2xlarge'), machineTypes: { '2xlarge': 'c8i.12xlarge' }, dataDiskGb: 2048 })
  const disk = recorded(resources, 'RunnerDataDisk')
  assert.equal(disk.args.size, 2048)
  assert.equal(disk.args.type, 'gp3')
  assert.equal(disk.args.encrypted, true)
  assert.deepEqual(disk.options.ignoreChanges, ['size', 'iops', 'throughput'])
  assert.equal(disk.options.protect, true)
  assert.equal(disk.options.retainOnDelete, true)
  const attachment = recorded(resources, 'RunnerDataAttachment')
  assert.equal(attachment.args.volumeId, disk.resource.id)
  assert.equal(attachment.options.protect, true)
  const host = recorded(resources, 'Runner')
  assert.equal(host.args.instanceType, 'c8i.12xlarge')
  assert.equal(host.args.rootBlockDevice.volumeSize, 100)
  const boot = Buffer.from(host.args.userDataBase64.value, 'base64').toString()
  assert.ok(boot.includes('RUNNER_DATA_DISK_PROVIDER=aws'))
  assert.ok(boot.includes('RUNNER_DATA_DISK_NAME=' + disk.resource.id.value))
})

test('AWS observes one canary then runs bounded batches with barriers', (t) => {
  const { resources } = captureResources(t)
  for (const count of [1, 4, 8, 16]) {
    resources.clear()
    const request = requestFor()
    request.fleet = Array.from({ length: count }, (_, index) => ({
      slot: {
        resourceName: index ? `Runner-runner-${index + 1}` : 'Runner',
        nameTag: `boxlite-app-dev-runner-${index + 1}`,
        controlPlaneRunnerName: `runner-${index + 1}`,
      },
      token: 'token',
    }))
    awsProvider()(request)
    const checks = [...resources]
      .filter(([name]) => name.startsWith('CheckRunnerHealth'))
      .map(([, value]) => value.resource)
    const upgrades = [...resources].filter(([name]) => name.startsWith('UpgradeRunnerBinary')).map(([, value]) => value)
    assert.equal(upgrades.length, count)
    assert.deepEqual(upgrades[0].options.dependsOn.slice(1), checks)
    assert.match(
      Buffer.from(upgrades[0].args.environment.RUNNER_UPGRADE_PAYLOAD.value, 'base64').toString(),
      /canary_deadline=\$\(\(SECONDS \+ 300\)\)/,
    )
    const size = Math.min(4, Math.max(1, Math.floor(count / 4)))
    for (let index = 1; index < count; index++) {
      const first = 1 + Math.floor((index - 1) / size) * size
      const prior =
        first === 1
          ? [upgrades[0].resource]
          : upgrades.slice(Math.max(1, first - size), first).map((value) => value.resource)
      assert.deepEqual(upgrades[index].options.dependsOn.slice(1), prior)
    }
  }
})

test('AWS supplies the registry proxy and checkpoint bucket to boot and update together', (t) => {
  const { resources, output } = captureResources(t)
  awsProvider()({
    ...requestFor(),
    checkpointBucket: output('checkpoint-bucket'),
    registryProxyHost: 'registry.example.com',
    environment: {
      ...requestFor().environment,
      BOXLITE_RUNNER_ENV: '{"BOXLITE_EXPERIMENTAL":"nested-virtualization"}',
    },
  })
  const boot = Buffer.from(recorded(resources, 'Runner').args.userDataBase64.value, 'base64').toString()
  const update = Buffer.from(
    recorded(resources, 'UpgradeRunnerBinary').args.environment.RUNNER_UPGRADE_PAYLOAD.value,
    'base64',
  ).toString()
  for (const value of ['AWS_DEFAULT_BUCKET=checkpoint-bucket', 'REGISTRY_PROXY_HOST=registry.example.com']) {
    assert.ok(boot.includes(value))
    assert.ok(update.includes(value))
  }
  assert.ok(boot.includes('BOXLITE_EXPERIMENTAL="nested-virtualization"'))
  const managedBlock = update.match(/UNIT_ENV_CUSTOM=.*printf '%s' '([^']+)'/)?.[1]
  assert.ok(managedBlock, 'the update carries the managed environment block')
  assert.ok(Buffer.from(managedBlock, 'base64').toString().includes('BOXLITE_EXPERIMENTAL="nested-virtualization"'))
  const triggers = recorded(resources, 'UpgradeRunnerBinary').args.triggers
  assert.ok(triggers.includes(requestFor().apiUrl))
  assert.ok(triggers.includes(requestFor().otlpUrl))
  const grant = JSON.parse(recorded(resources, 'RunnerCheckpoints').args.policy.value)
  assert.deepEqual(
    grant.Statement.map((statement: any) => statement.Resource),
    [
      'arn:aws:s3:::checkpoint-bucket',
      ['arn:aws:s3:::checkpoint-bucket/checkpoints/*', 'arn:aws:s3:::checkpoint-bucket/box-migrations/*'],
    ],
  )
})

for (const [configured, granted] of [
  ['moving/boxes/', true],
  ['s3://checkpoint-bucket/moving/boxes', true],
  ['s3://external-bucket/moving/boxes', false],
] as const) {
  test('Runner archive grants respect the bucket boundary for ' + configured, (t) => {
    const { resources, output } = captureResources(t)
    awsProvider()({
      ...requestFor(),
      checkpointBucket: output('checkpoint-bucket'),
      migrationArchivePrefix: configured,
    })
    const policy = JSON.parse(recorded(resources, 'RunnerCheckpoints').args.policy.value)
    assert.equal(policy.Statement[1].Resource.includes('arn:aws:s3:::checkpoint-bucket/moving/boxes/*'), granted)
    assert.doesNotMatch(JSON.stringify(policy), /external-bucket/)
  })
}
