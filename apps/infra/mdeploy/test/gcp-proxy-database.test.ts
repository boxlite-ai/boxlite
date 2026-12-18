// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import assert from 'node:assert/strict'
import test from 'node:test'
import { databaseCheck, recordedWriters, runDatabaseCommand, type Request } from '../src/gcp-proxy-database.ts'

const scope = { app: 'boxlite-app', stage: 'dev', project: 'cloud-test', region: 'us-east5' }
const image = 'us-east5-docker.pkg.dev/cloud-test/api/app@sha256:' + 'b'.repeat(64)
const writers = { ...scope, image }
const ring = 'projects/cloud-test/secrets/ring/versions/7'
const secret = (name: string, secret: string, version: string) => ({
  name,
  valueSource: { secretKeyRef: { secret, version } },
})
function reader() {
  return {
    latestReadyRevision: 'rev1',
    latestCreatedRevision: 'rev1',
    trafficStatuses: [{ revision: 'rev1', percent: 100 }],
    terminalCondition: { state: 'CONDITION_SUCCEEDED' },
    template: {
      serviceAccount: 'api@cloud-test',
      vpcAccess: { egress: 'PRIVATE_RANGES_ONLY', networkInterfaces: [{ subnetwork: 'private' }] },
      containers: [
        {
          image,
          env: [
            { name: 'DB_HOST', value: '/cloudsql/cloud-test:us-east5:db' },
            { name: 'DB_PORT', value: '5432' },
            { name: 'DB_USERNAME', value: 'api' },
            { name: 'DB_DATABASE', value: 'boxlite' },
            { name: 'DB_TLS_ENABLED', value: 'false' },
            { name: 'DEFAULT_RUNNER_API_KEY', value: 'exclude-this' },
            secret('DB_PASSWORD', 'database', '1'),
            secret('OUTBOUND_PROXY_REGISTRY_KEYS', 'ring', '7'),
          ],
        },
      ],
    },
  }
}
const done = (response: object) => ({ done: true, response })

test('the selected API and Runner need compatible protocols after first use', () => {
  assert.equal(databaseCheck('11', 'api+runner', true), '--check-proxy-state')
  assert.equal(databaseCheck('10', 'api', true), '--check-proxy-state')
  assert.equal(databaseCheck('01', 'runner', false), '--check-proxy-state')
  assert.equal(databaseCheck('01', 'api', false), '--check-proxy-rollback')
  assert.throws(() => databaseCheck('01', 'api', true), /API lacks/)
  assert.throws(() => databaseCheck('10', 'runner', false), /Runner lacks/)
  assert.throws(() => databaseCheck('10', 'api+runner', true), /Runner lacks/)
  assert.throws(() => databaseCheck(undefined, 'api+runner', true))
})

test('serving writers must have the same pinned image in this stack', () => {
  const type = 'gcp:cloudrunv2/service:Service'
  const resources = ['Api', 'CloudAppWorker'].map((key) => ({
    type,
    urn: 'urn:pulumi:dev::boxlite-app::' + type + '::' + key,
    inputs: { template: { containers: [{ image }] } },
  }))
  assert.deepEqual(recordedWriters(resources, scope), writers)
  assert.throws(() => recordedWriters(resources.slice(1), scope))
  resources[0].inputs.template.containers[0].image = 'floating'
  assert.throws(() => recordedWriters(resources, scope))
})

test('the API task receives only database settings and references, and cleans up on failure', async () => {
  for (const outcome of ['ok', 'error', 'lost', 'incomplete']) {
    const methods: string[] = []
    let job = ''
    const send: Request = async (path, method, data) => {
      methods.push(method)
      if (method === 'GET') return reader()
      if (method === 'DELETE') {
        assert.equal(path, job)
        return done({})
      }
      if (path.endsWith(':run')) {
        assert.equal(path, job + ':run')
        assert.deepEqual(data, { etag: 'v1' })
        if (outcome === 'lost') throw new Error('unknown')
        if (outcome === 'error') return { done: true, error: { code: 1 } }
        return done({ completionTime: 'now', succeededCount: outcome === 'ok' ? 1 : 0 })
      }
      job = path.replace('?jobId=', '/')
      assert.match(job, /jobs\/proxy-db-[a-f0-9-]+$/)
      const task = (data as any).template.template
      assert.equal(task.maxRetries, 0)
      assert.equal(task.serviceAccount, 'api@cloud-test')
      assert.deepEqual(task.vpcAccess, reader().template.vpcAccess)
      assert.equal(task.containers[0].image, image)
      assert.deepEqual(task.containers[0].args, ['--activate-proxy-key'])
      assert.equal(task.volumes[0].cloudSqlInstance.instances[0], 'cloud-test:us-east5:db')
      assert.doesNotMatch(JSON.stringify(data), /exclude-this|DEFAULT_RUNNER|RUN_MIGRATIONS/)
      return done({ etag: 'v1' })
    }
    const operation = runDatabaseCommand(writers, '--activate-proxy-key', ring, send)
    if (outcome === 'ok') await operation
    else await assert.rejects(operation)
    assert.deepEqual(methods, ['GET', 'GET', 'POST', 'POST', 'DELETE'])
  }
})

test('a pinned compatible build can check the keyless primary after rollback to an older API', async () => {
  const digest = 'sha256:' + 'a'.repeat(64)
  const compatible = image.split('@')[0] + '@' + digest
  const send: Request = async (path, method, data) => {
    if (method === 'GET') {
      const old = reader()
      const [container] = old.template.containers
      assert.ok(container)
      container.env.pop()
      return old
    }
    if (method === 'DELETE') return done({})
    if (path.endsWith(':run')) return done({ completionTime: 'now', succeededCount: 1 })
    const task = (data as any).template.template
    assert.equal(task.containers[0].image, compatible)
    assert.deepEqual(task.containers[0].args, ['--check-proxy-state'])
    assert.equal(task.serviceAccount, reader().template.serviceAccount)
    assert.doesNotMatch(JSON.stringify(task), /OUTBOUND_PROXY_REGISTRY_KEYS/)
    return done({ etag: 'pinned' })
  }
  for (const checkImage of [digest, compatible]) {
    const selected = { ...writers, checkImage }
    await runDatabaseCommand(selected, '--check-proxy-state', undefined, send)
  }
  for (const checkImage of ['latest', 'other/api@' + digest]) {
    const selected = { ...writers, checkImage }
    await assert.rejects(runDatabaseCommand(selected, '--check-proxy-state', undefined, send), /Cannot verify/)
  }
})

test('no execution on reader drift, partial traffic or unknown secret version', async () => {
  for (const change of [
    (service: any) => (service.latestCreatedRevision = 'rev2'),
    (service: any) => (service.trafficStatuses[0].percent = 50),
    (service: any) => (service.template.serviceAccount = 'wrong'),
    (service: any) => (service.template.vpcAccess = undefined),
    (service: any) => (service.template.containers[0].image = 'tag'),
    (service: any) => service.template.containers[0].env.pop(),
    (service: any) => (service.template.containers[0].env.at(-1).valueSource.secretKeyRef.version = 'latest'),
  ]) {
    const writes: string[] = []
    let calls = 0
    await assert.rejects(
      runDatabaseCommand(writers, '--activate-proxy-key', ring, async (_, method) => {
        if (method !== 'GET') writes.push(method)
        const service = reader()
        if (++calls === 2) change(service)
        return service
      }),
      /Cannot verify/,
    )
    assert.deepEqual(writes, [])
  }
  await assert.rejects(
    runDatabaseCommand(writers, '--activate-proxy-key', ring + '0', async () => reader()),
    /Cannot verify/,
  )
  await assert.rejects(
    runDatabaseCommand(writers, '--check-proxy-rollback', undefined, async () => reader()),
    /Cannot verify/,
  )
})
