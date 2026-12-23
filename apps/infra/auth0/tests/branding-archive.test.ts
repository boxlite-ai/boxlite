// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI

import assert from 'node:assert/strict'
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import test, { after, before } from 'node:test'
import { PutObjectCommand, S3Client } from '@aws-sdk/client-s3'
import { GetCallerIdentityCommand, STSClient } from '@aws-sdk/client-sts'
import { SecretManagerServiceClient } from '@google-cloud/secret-manager'
import { File, type SaveOptions } from '@google-cloud/storage'
import { openArchive } from '../branding-archive.js'

const root = mkdtempSync(join(tmpdir(), 'branding-archive-'))
const env = process.env
after(() => {
  process.env = env
  rmSync(root, { recursive: true, force: true })
})

before(() => {
  const app = join(root, 'app.json')
  const config = join(root, 'stages.json')
  process.env = {
    MSTAGE_ENV_CONFIG: app,
    MSTAGE_CONFIG: config,
    AWS_REGION: 'us-east-1',
    AWS_EC2_METADATA_DISABLED: 'true',
  }
  const stages = {
    dev: { home: 'aws', region: 'eu-west-1' },
    prod: { home: 'gcp', region: 'asia-southeast1', project: 'fixture-prod' },
  }
  writeFileSync(app, JSON.stringify({ app: 'fixture' }))
  writeFileSync(config, JSON.stringify({ stages }))
})

test('AWS writes only new snapshots in the authenticated account and stage region', async (t) => {
  t.mock.method(STSClient.prototype, 'send', async (command: unknown) => {
    assert.ok(command instanceof GetCallerIdentityCommand)
    return { Account: '123456789012' }
  })
  const key = 'auth0-branding/dev/32-1/before.json'
  let writes = 0
  t.mock.method(S3Client.prototype, 'send', async function (this: S3Client, command: unknown) {
    assert.ok(command instanceof PutObjectCommand)
    assert.equal(await this.config.region(), 'eu-west-1')
    assert.deepEqual(command.input, {
      Bucket: 'fixture-dev-artifacts-123456789012',
      Key: key,
      Body: '{}',
      IfNoneMatch: '*',
    })
    if (++writes > 1) throw new Error('PreconditionFailed')
  })
  const archive = await openArchive('dev')
  assert.equal('read' in archive, false)
  await archive.create(key, '{}')
  await assert.rejects(archive.create(key, '{}'), /PreconditionFailed/)
  assert.equal(writes, 2)
})

test('the archive writer refuses a second AWS role before requesting credentials', async (t) => {
  t.mock.method(STSClient.prototype, 'send', async () => ({ Account: '123456789012' }))
  process.env.MSTAGE_AWS_ROLE_ARN = 'arn:aws:iam::123456789012:role/deploy'
  try {
    await assert.rejects(openArchive('dev'), /role chaining/)
  } finally {
    delete process.env.MSTAGE_AWS_ROLE_ARN
  }
})

test('AWS refuses missing and malformed caller accounts before opening a bucket', async (t) => {
  const accounts = [undefined, '12345678901x']
  t.mock.method(STSClient.prototype, 'send', async () => ({ Account: accounts.shift() }))
  await assert.rejects(openArchive('dev'), /Invalid deployment account/)
  await assert.rejects(openArchive('dev'), /Invalid deployment account/)
})

test('GCP writes only new snapshots in the state bucket of the declared project', async (t) => {
  t.mock.method(SecretManagerServiceClient.prototype, 'accessSecretVersion', async ({ name }: { name: string }) => {
    assert.equal(name, 'projects/fixture-prod/secrets/mstage-bootstrap/versions/latest')
    return [{ payload: { data: '{"state":"private-state"}' } }]
  })
  const key = 'auth0-branding/prod/32-1/verified.json'
  let writes = 0
  t.mock.method(File.prototype, 'save', async function (this: File, data: string, options: SaveOptions) {
    assert.equal(this.bucket.name, 'private-state')
    assert.equal(this.bucket.storage.projectId, 'fixture-prod')
    assert.equal(this.name, key)
    assert.equal(data, '{}')
    assert.deepEqual(options, { resumable: false, preconditionOpts: { ifGenerationMatch: 0 } })
    if (++writes > 1) throw new Error('PreconditionFailed')
  })
  const archive = await openArchive('prod')
  assert.equal('read' in archive, false)
  await archive.create(key, '{}')
  await assert.rejects(archive.create(key, '{}'), /PreconditionFailed/)
  assert.equal(writes, 2)
})
