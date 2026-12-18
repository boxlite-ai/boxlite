import assert from 'node:assert/strict'
import test from 'node:test'
import { verifyRunnerBoot, type ComputeRequest } from '../src/gcp-runner-boot.ts'
import { PREPARE_HOME } from '../stack/providers/gcp/runners.ts'
import { diskBootPrefix, renderRunnerBoot } from '../stack/runner-boot.ts'
import { runnerInstallLock } from '../stack/runner-registry.ts'
import { runnerDataDiskNameFor, runnerNameFor } from '../stack/runners.ts'

const app = 'boxlite-app'
const stage = 'dev'
const project = 'unit-test'
const zone = 'us-east5-a'
const base = `https://compute.googleapis.com/compute/v1/projects/${project}/zones/${zone}`
const prefix = diskBootPrefix(PREPARE_HOME)
const boot = Buffer.from(
  renderRunnerBoot({
    apiUrl: 'https://api.invalid',
    otlpUrl: 'http://localhost:4318',
    port: 3003,
    environment: { BOXLITE_RUNNER_NAME: 'original' },
    binary: {
      identity: '0.10.0',
      tarballName: 'boxlite-runner-v0.10.0-linux-amd64.tar.gz',
      tarballUrl: 'https://test.invalid/runner',
      checksumUrl: 'https://test.invalid/sum',
      transport: 'https',
    },
    platform: {
      hostAddress: 'HOST_IP=1',
      installVolumeMount: '',
      prepareKvm: '',
      prepareHome: PREPARE_HOME,
      startWrapper: null,
      unitEnvironment: {},
    },
  }),
  'base64',
).toString()
const previous = boot
  .replace(runnerInstallLock, '')
  .replace(PREPARE_HOME, '')
  .replace(/if \[\[ -e \/etc\/systemd[\s\S]*?\nfi\n/, '')
  .replace('tar -xzf', () => runnerInstallLock + '\ntar -xzf')
  .replace('systemctl enable', () => PREPARE_HOME + '\nsystemctl enable')

function fixture() {
  const fleet = [1, 2].map((index) => ({
    resourceName: index === 1 ? 'Runner' : 'Runner-runner-2',
    controlPlaneRunnerName: 'runner-' + index,
    nameTag: runnerNameFor({ app, stage, index }),
  }))
  const zones = new Map(fleet.map((slot) => [slot.resourceName, zone]))
  const instances = fleet.map((slot) => ({
    id: '123',
    labels: { 'boxlite-stage': stage, 'boxlite-runner': slot.controlPlaneRunnerName },
    disks: [
      {
        deviceName: 'boxlite-data',
        source: base + '/disks/' + runnerDataDiskNameFor({ app, stage, host: slot.nameTag }),
      },
    ],
    metadata: {
      fingerprint: 'original',
      items: [
        { key: 'other', value: 'keep' },
        { key: 'startup-script', value: previous },
      ],
    },
  }))
  const resources = fleet.map((slot) => ({
    type: 'gcp:compute/instance:Instance',
    urn: `urn:pulumi:${stage}::${app}::gcp:compute/instance:Instance::${slot.resourceName}`,
    outputs: { instanceId: '123' },
  }))
  let writes = 0
  const request: ComputeRequest = async <T>(url: string, metadata?: (typeof instances)[number]['metadata']) => {
    const i = fleet.findIndex((slot) => url === base + '/instances/' + slot.nameTag + (metadata ? '/setMetadata' : ''))
    const instance = instances[i]
    assert.ok(instance)
    if (!metadata) return structuredClone(instance) as T
    writes++
    assert.equal(metadata.fingerprint, instance.metadata.fingerprint)
    instance.metadata = { ...metadata, fingerprint: 'new' }
    return { status: 'DONE' } as T
  }
  return {
    input: { app, stage, project, zones, fleet, resources, request, update: true },
    instances,
    writes: () => writes,
  }
}

test('an API rollback requires every recorded Runner to be running', async () => {
  const { input, instances } = fixture()
  await verifyRunnerBoot(input)
  const rollback = { ...input, update: false, rollback: true }
  for (const vm of instances) Object.assign(vm, { status: 'RUNNING' })
  await verifyRunnerBoot(rollback)
  const second = instances[1]
  assert.ok(second)
  for (const status of ['TERMINATED', undefined]) {
    Object.assign(second, { status })
    await assert.rejects(verifyRunnerBoot(rollback), /Runner/)
  }
})

test('Runner-only retries supersede the permitted installer and preserve the guarded boot', async () => {
  const { input, instances, writes } = fixture()
  await verifyRunnerBoot({ ...input, proxyApplyRun: '123.1' })
  const prior = instances.map(vm => vm.metadata.items.find(item => item.key === 'startup-script')?.value)
  const replay = { ...input, update: false, proxyApplyRun: '123.2' }
  await verifyRunnerBoot(replay)
  await verifyRunnerBoot(replay)
  assert.equal(writes(), 4)
  for (const [index, vm] of instances.entries()) {
    const items = vm.metadata.items
    assert.equal(items.find(item => item.key === 'startup-script')?.value, prior[index])
    assert.deepEqual(items.filter(item => item.key === 'boxlite-runner-apply').map(item => item.value), ['123.2'])
  }
})

test('combined Apply preserves unrelated metadata and original host settings, then replays without writing', async () => {
  const { input, instances, writes } = fixture()
  await verifyRunnerBoot(input)
  assert.equal(writes(), 2)
  for (const vm of instances) {
    const [other, script] = vm.metadata.items
    assert.deepEqual(other, { key: 'other', value: 'keep' })
    assert.ok(script && script.value.startsWith(prefix))
    assert.match(script.value, /BOXLITE_RUNNER_NAME=original/)
    assert.equal(script.value.split(runnerInstallLock).length, 2)
  }
  await verifyRunnerBoot({ ...input, update: false })
  assert.equal(writes(), 2)
})

test('preflight the entire fleet before mutation, and never rewrite metadata during a partial Apply', async () => {
  for (const problem of ['partial', 'id', 'disk', 'stage', 'unknown', 'alternate']) {
    const { input, instances, writes } = fixture()
    const last = instances[1]
    assert.ok(last && last.disks[0] && last.metadata.items[1])
    if (problem === 'partial') input.update = false
    if (problem === 'id') last.id = '456'
    if (problem === 'disk') last.disks[0].source += '-other'
    if (problem === 'stage') last.labels['boxlite-stage'] = 'stage'
    if (problem === 'unknown') last.metadata.items[1].value = '#!/bin/bash\nexit 0'
    if (problem === 'alternate') last.metadata.items.push({ key: 'startup-script-url', value: 'gs://other' })
    await assert.rejects(verifyRunnerBoot(input), /Runner/)
    assert.equal(writes(), 0)
  }
})

test('a successful operation without matching readback stops before the next host', async () => {
  const { input, writes } = fixture()
  const request: ComputeRequest = (url, data) =>
    data
      ? input.request(url, {
          ...data,
          items: data.items.map((item) => (item.key === 'startup-script' ? { ...item, value: previous } : item)),
        })
      : input.request(url)
  await assert.rejects(verifyRunnerBoot({ ...input, request }), /Cannot confirm/)
  assert.equal(writes(), 1)
})
