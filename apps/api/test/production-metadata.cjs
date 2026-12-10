// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

const assert = require('node:assert/strict')
const { readFileSync } = require('node:fs')
const { join } = require('node:path')
const { test } = require('node:test')
const { Socket } = require('node:net')
const { NestFactory } = require('@nestjs/core')
const { DataSource, getMetadataArgsStorage } = require('typeorm')

test('the API package contains the Applet contract used by Swagger', () => {
  const shipped = readFileSync(join(__dirname, '../../dist/apps/api/assets/openapi/apps.openapi.yaml'))
  assert.deepEqual(shipped, readFileSync(join(__dirname, '../../../openapi/apps.openapi.yaml')))
})

test('production API bundle has valid PostgreSQL entity metadata', { timeout: 15000 }, async (t) => {
  process.env.OTEL_ENABLED = 'false'
  delete process.env.CERT_PATH
  delete process.env.CERT_KEY_PATH
  t.mock.method(Socket.prototype, 'connect', () =>
    assert.fail('Metadata validation must not open a network connection'),
  )
  // Load the shipped entrypoint, but stop before Nest initializes services.
  // An unresolved promise holds bootstrap here without keeping Node alive.
  const create = t.mock.method(NestFactory, 'create', () => new Promise(() => {}))
  require('../../dist/apps/api/main.js')
  // The entry dispatches through a dynamic import — the primary's role must
  // stay free of the application's modules — so Nest creation lands a
  // microtask after require returns, inside the bootstrap chunk.
  await new Promise((resolve) => setImmediate(resolve))
  await new Promise((resolve) => setImmediate(resolve))
  assert.equal(create.mock.callCount(), 1, 'The production entrypoint must reach Nest application creation')

  const entities = [...new Set(getMetadataArgsStorage().tables.map((table) => table.target))]
  assert.ok(entities.length > 0, 'The bundle must register entities')
  const dataSource = new DataSource({ type: 'postgres', entities, entitySkipConstructor: true })
  // This is the same metadata builder/validator initialize() uses, without a connection.
  await dataSource.buildMetadatas()

  const checkpoint = dataSource.getMetadata('checkpoint')
  const sourceState = checkpoint.findColumnWithPropertyName('sourceState')
  assert.ok(sourceState, 'The checkpoint source state column must be present')
  assert.equal(dataSource.driver.normalizeType(sourceState), 'character varying')
  console.log(`Validated PostgreSQL metadata for ${dataSource.entityMetadatas.length} production entities`)
})

test('production API discovers the permission and lifecycle migrations', async () => {
  const dataSource = new DataSource({
    type: 'postgres',
    migrations: [join(__dirname, '../../dist/apps/api/migrations/*-migration.js')],
  })
  await dataSource.buildMetadatas()
  const names = dataSource.migrations.map((migration) => migration.constructor.name)
  assert.ok(names.includes('AddSecretScope1795996800000'), 'missing permission migration')
  assert.ok(names.includes('OrgSecretRetirement1796169600000'), 'missing organization secret retirement migration')
  assert.ok(names.includes('AddSecretReadScope1796169600001'), 'missing read permission migration')
  assert.ok(names.includes('BoxSecretCleanup1796083200000'), 'missing cleanup migration')
  assert.ok(names.includes('AddWebhookScope1797200000000'), 'missing webhook permission migration')
})
