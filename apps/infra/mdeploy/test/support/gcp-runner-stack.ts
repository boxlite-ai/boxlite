import type { TestContext } from 'node:test'
import type { RunnerRequest } from '../../stack/runners.ts'
import { gcpRunnerProvider } from '../../stack/providers/gcp/runners.ts'
import { resolveRunnerBinary } from '../../stack/runner-binary.ts'

export function mockRunnerStack(t: TestContext, runnerZones?: ReadonlyMap<string, string>) {
  const output = (value: any): any => ({ value, apply: (fn: (value: any) => any) => output(fn(value)) })
  const secretInputs = new WeakSet<object>()
  const resources = new Map<string, { args: any; options: any; resource: any }>()
  class Resource {
    [key: string]: any
    constructor(name: string, args: any, options: any = {}) {
      resources.set(name, { args, options, resource: this })
      Object.assign(this, args, { id: output(name), name: output(name) })
      this.diskId = output('2001')
      this.revisionId = output('revision-1')
      this.networkInterfaces = output([{ networkIp: '10.0.0.10' }])
      this.stdout = output('e5544ea7-9af5-4dd6-b7f0-c811a7f01d9b')
      if (args.metadataStartupScript) this.instanceId = output(name === 'Runner' ? '12345' : '67890')
      if (name === 'SecretServerRunnerRegistry') {
        const slots: { name: string }[] = JSON.parse(args.stdin.value)
        const entries = slots.map(({ name }, index) => [index === 0 ? '12345' : String(67890 + index - 1), name])
        this.stdout = output(JSON.stringify({ gcp_iit: Object.fromEntries(entries) }))
      }
    }
  }
  const constructors = new Proxy({}, { get: () => Resource })
  const globals = {
    gcp: new Proxy({}, { get: () => constructors }),
    command: { local: constructors },
    $jsonStringify: (input: unknown) => output(JSON.stringify(input, (_, v) => v?.value ?? v)),
    $app: { name: 'boxlite-app', stage: 'dev' },
    $util: {
      output,
      secret: (value: any) => {
        const input = value?.apply ? value : output(value)
        secretInputs.add(input)
        return input
      },
    },
    $resolve: (values: any[]) => output(values.map((value) => value?.value ?? value)),
  }
  for (const [key, value] of Object.entries(globals)) {
    const previous = Object.getOwnPropertyDescriptor(globalThis, key)
    Object.defineProperty(globalThis, key, { configurable: true, value })
    t.after(() =>
      previous ? Object.defineProperty(globalThis, key, previous) : Reflect.deleteProperty(globalThis, key),
    )
  }
  const providerWith = (options: Partial<Parameters<typeof gcpRunnerProvider>[0]> = {}) =>
    gcpRunnerProvider({
      project: 'project',
      zone: 'us-east5-a',
      runnerZones,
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
      ...options,
    })
  const provider = providerWith()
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
  return { output, globals, resources, provider, providerWith, requestFor, secretInputs }
}
