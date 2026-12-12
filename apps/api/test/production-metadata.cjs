// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

const assert = require('node:assert/strict')
const { execFileSync, spawnSync } = require('node:child_process')
const { randomUUID } = require('node:crypto')
const { cpSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } = require('node:fs')
const { test } = require('node:test')
const { Socket } = require('node:net')
const { join } = require('node:path')
const { globSync } = require('glob')
const { NestFactory } = require('@nestjs/core')
const { TypeOrmModule } = require('@nestjs/typeorm')
const { Client } = require('pg')
const { DataSource, getMetadataArgsStorage } = require('typeorm')

test('the API package contains the Applet contract used by Swagger', () => {
  const shipped = readFileSync(join(__dirname, '../../dist/apps/api/assets/openapi/apps.openapi.yaml'))
  assert.deepEqual(shipped, readFileSync(join(__dirname, '../../../openapi/apps.openapi.yaml')))
})

test('production API bundle includes every timestamped migration', () => {
  const expected = globSync('**/[0-9]*.ts', {
    cwd: join(__dirname, '../src/migrations'),
    ignore: '**/*.spec.ts',
  }).map((file) => file.split('/').at(-1).replace(/\.ts$/, '.js'))
  const bundled = globSync('*-migration.js', { cwd: join(__dirname, '../../dist/apps/api/migrations') })

  assert.ok(expected.length > 0)
  assert.deepEqual(bundled.sort(), expected.sort())
})

test('the shipped migration CLI reports exactly the source identities for each phase', () => {
  const source = join(__dirname, '../src/migrations')
  const cli = join(__dirname, '../../dist/apps/api/migrate.js')
  for (const phase of ['all', 'pre-deploy', 'post-deploy']) {
    const pattern = phase === 'all' ? '**/*-migration.ts' : `${phase}/*-migration.ts`
    const expected = globSync(pattern, { cwd: source }).map((file) => {
      const match = readFileSync(join(source, file), 'utf8').match(/export class (\w+\d{13})\b/)
      assert.ok(match, file)
      return match[1]
    })
    const output = execFileSync(process.execPath, [cli, 'list', phase], { encoding: 'utf8' })
    assert.deepEqual(JSON.parse(output), expected.sort(), phase)
  }
  assert.throws(
    () => execFileSync(process.execPath, [cli, 'run', 'post-deploy'], { stdio: 'pipe' }),
    /Post-deploy requires --old-replicas-retired/,
  )
})

test('release phase commands reject an omitted migration before connecting to PostgreSQL', (t) => {
  const source = join(__dirname, '../src/migrations')
  const original = join(__dirname, '../../dist/apps/api')
  const copy = mkdtempSync(join(original, '../release-migrations-'))
  t.after(() => rmSync(copy, { recursive: true, force: true }))
  for (const name of ['migrate.js', 'migrations', 'migration-phases.json']) {
    cpSync(join(original, name), join(copy, name), { recursive: true })
  }
  const phasePath = join(copy, 'migration-phases.json')
  const phases = JSON.parse(readFileSync(phasePath, 'utf8'))
  const patterns = {
    baseline: '*-migration.ts',
    'pre-deploy': 'pre-deploy/*-migration.ts',
    'post-deploy': 'post-deploy/*-migration.ts',
  }
  const expected = Object.fromEntries(
    Object.entries(patterns).map(([phase, pattern]) => [
      phase,
      globSync(pattern, { cwd: source }).map((file) => {
        const match = readFileSync(join(source, file), 'utf8').match(/export class (\w+\d{13})\b/)
        assert.ok(match, file)
        return match[1]
      }),
    ]),
  )
  const omitted = phases['post-deploy'].shift()
  assert.ok(omitted)
  rmSync(join(copy, omitted))
  writeFileSync(phasePath, JSON.stringify(phases))
  const env = {
    ...process.env,
    DB_HOST: '127.0.0.1',
    DB_PORT: '1',
    BOXLITE_EXPECTED_MIGRATIONS: JSON.stringify(expected),
  }
  for (const args of [
    ['check-bundle'],
    ['verify', 'post-deploy'],
    ['run', 'post-deploy', '--old-replicas-retired'],
    ['run', 'pre-deploy', '--include-baseline'],
  ]) {
    assert.throws(
      () => execFileSync(process.execPath, [join(copy, 'migrate.js'), ...args], { env, stdio: 'pipe', timeout: 5000 }),
      /Migration bundle does not match the expected post-deploy identities/,
    )
  }
  assert.match(
    execFileSync(process.execPath, [join(original, 'migrate.js'), 'check-bundle'], {
      env,
      encoding: 'utf8',
      timeout: 5000,
    }),
    /Migration bundle verified/,
  )
})

test(
  'running all bundled migrations requires retirement only while a contract is pending',
  {
    skip: process.env.BOXLITE_TEST_BUNDLED_MIGRATIONS_DB !== '1',
    timeout: 20000,
  },
  async (t) => {
    const original = join(__dirname, '../../dist/apps/api')
    const copy = mkdtempSync(join(original, '../release-retirement-'))
    t.after(() => rmSync(copy, { recursive: true, force: true }))
    cpSync(join(original, 'migrate.js'), join(copy, 'migrate.js'))
    mkdirSync(join(copy, 'migrations'))
    writeFileSync(
      join(copy, 'migration-phases.json'),
      JSON.stringify({
        baseline: ['migrations/baseline.js'],
        'pre-deploy': [],
        'post-deploy': ['migrations/contract.js'],
      }),
    )
    const schema = `migration_retirement_${randomUUID().replaceAll('-', '')}`
    writeFileSync(
      join(copy, 'migrations/baseline.js'),
      `
    exports.Expand1796096799000 = class Expand1796096799000 {
      async up(runner) { await runner.query('CREATE TABLE "${schema}".bundle_retirement_state (legacy integer)') }
      async down() {}
    }
  `,
    )
    writeFileSync(
      join(copy, 'migrations/contract.js'),
      `
    exports.Contract1796096800000 = class Contract1796096800000 {
      async up(runner) { await runner.query('ALTER TABLE "${schema}".bundle_retirement_state DROP COLUMN legacy') }
      async down() {}
    }
  `,
    )
    const observer = new Client({
      host: process.env.DB_HOST,
      port: Number(process.env.DB_PORT),
      user: process.env.DB_USERNAME,
      password: process.env.DB_PASSWORD,
      database: process.env.DB_DATABASE,
    })
    await observer.connect()
    t.after(async () => {
      await observer.query(`DROP SCHEMA IF EXISTS "${schema}" CASCADE`)
      await observer.end()
    })
    await observer.query(`CREATE SCHEMA "${schema}"`)
    const env = { ...process.env, PGOPTIONS: `-c search_path=${schema},pg_catalog` }
    delete env.BOXLITE_EXPECTED_MIGRATIONS
    const runAll = (...flags) =>
      spawnSync(process.execPath, [join(copy, 'migrate.js'), 'run', 'all', ...flags], {
        env,
        encoding: 'utf8',
        timeout: 5000,
      })

    const refused = runAll()
    const pending = await observer.query('SELECT to_regclass($1) IS NOT NULL AS present', [
      `${schema}.bundle_retirement_state`,
    ])
    assert.equal(pending.rows[0].present, false, 'run all wrote migration DDL without retirement confirmation')
    assert.notEqual(refused.status, 0)
    assert.match(refused.stderr, /Post-deploy requires --old-replicas-retired/)

    const confirmed = runAll('--old-replicas-retired')
    assert.equal(confirmed.status, 0, confirmed.stderr)
    const saved = await observer.query(`SELECT name FROM "${schema}".migrations ORDER BY timestamp`)
    assert.deepEqual(
      saved.rows.map(({ name }) => name),
      ['Expand1796096799000', 'Contract1796096800000'],
    )
    const retry = runAll()
    assert.equal(retry.status, 0, retry.stderr)
  },
)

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

test('production API discovers the secret permission and lifecycle migrations', async () => {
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
})

test('production startup requires the phase manifest before loading contraction migrations', async (t) => {
  const original = join(__dirname, '../../dist/apps/api')
  const copy = mkdtempSync(join(original, '../startup-migrations-'))
  t.after(() => rmSync(copy, { recursive: true, force: true }))
  cpSync(original, copy, { recursive: true })
  rmSync(join(copy, 'migration-phases.json'))

  t.mock.method(Socket.prototype, 'connect', () => assert.fail('Migration selection must not connect to PostgreSQL'))
  t.mock.method(NestFactory, 'create', () => new Promise(() => {}))
  const orm = t.mock.method(TypeOrmModule, 'forRootAsync', () => TypeOrmModule)
  const originalOtel = process.env.OTEL_ENABLED
  process.env.OTEL_ENABLED = 'false'
  t.after(() => {
    if (originalOtel === undefined) delete process.env.OTEL_ENABLED
    else process.env.OTEL_ENABLED = originalOtel
  })
  require(join(copy, 'main.js'))
  assert.equal(orm.mock.callCount(), 1)
  const [{ useFactory }] = orm.mock.calls[0].arguments
  const config = {
    getOrThrow: (key) => key === 'production',
    get: (key) => key === 'runMigrations',
    getRedisConfig: () => ({}),
  }

  let unphasedOptions
  try {
    unphasedOptions = useFactory(config)
  } catch (error) {
    assert.equal(error.code, 'ENOENT')
    assert.equal(error.path, join(copy, 'migration-phases.json'))
  }
  if (unphasedOptions) {
    const unphased = new DataSource(unphasedOptions)
    await unphased.buildMetadatas()
    assert.fail(`Startup loaded unphased migrations, including ${unphased.migrations
      .map((migration) => migration.constructor.name)
      .filter((name) => name === 'DropBoxNetworkFlags1791000000000')}`)
  }

  cpSync(join(original, 'migration-phases.json'), join(copy, 'migration-phases.json'))
  const options = useFactory(config)
  assert.equal(options.migrationsRun, true)
  const startup = new DataSource(options)
  await startup.buildMetadatas()
  const identities = startup.migrations.map((migration) => migration.constructor.name)
  assert.ok(identities.includes('AddProtectedCheckpointControl1795096807000'))
  assert.ok(!identities.includes('DropBoxNetworkFlags1791000000000'))
})
