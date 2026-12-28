import { closeStartupSources, IndexDatabase, settleAll, testPostgres } from '../../test/index-database'
import { createProxyPrerequisites } from '../../test/proxy-schema'
import { randomUUID } from 'node:crypto'
import { createAdvisoryLockedDataSource } from '../database/advisory-locked-migrations'
import { DataSource } from 'typeorm'
import { baseDataSourceOptions } from './data-source'
import { CreateOrganizationProxies1798416000000 } from './pre-deploy/1798416000000-create-organization-proxies-migration'

const databaseSuite = process.env.DB_HOST ? describe : describe.skip

databaseSuite('Registry migration at API startup (PostgreSQL)', () => {
  let indexDb: IndexDatabase
  let fixture: DataSource
  let startups: Promise<DataSource>[]

  function source(migrationsRun = true) {
    if (baseDataSourceOptions.type !== 'postgres') throw new Error('Requires PostgreSQL migration options')
    const startup = createAdvisoryLockedDataSource({
      ...baseDataSourceOptions,
      database: indexDb.name,
      entities: [],
      extra: { max: 1 },
      migrations: [CreateOrganizationProxies1798416000000],
      migrationsRun,
    })
    startups.push(startup)
    return startup
  }

  beforeEach(async () => {
    startups = []
    indexDb = new IndexDatabase({
      ...testPostgres(),
      ssl: baseDataSourceOptions.type === 'postgres' ? baseDataSourceOptions.ssl : false,
    })
    await indexDb.create(['127.0.0.1', 'localhost', '::1'])
    fixture = await source(false)
    await createProxyPrerequisites(fixture)
    await fixture.query('INSERT INTO organization VALUES ($1)', [randomUUID()])
    await fixture.query("INSERT INTO box SELECT 'existing', id FROM organization")
  })

  afterEach(async () => {
    try {
      await closeStartupSources(startups, async () => {})
    } finally {
      await indexDb.drop()
    }
  })

  it('serializes two starts, preserves existing Boxes and reverses the empty registry', async () => {
    await settleAll([source(), source()])
    expect(await fixture.query('SELECT name FROM migrations')).toEqual([
      { name: CreateOrganizationProxies1798416000000.name },
    ])
    expect(await fixture.query('SELECT "outboundProxyId", "outboundProxyUdp" FROM box')).toEqual([
      { outboundProxyId: null, outboundProxyUdp: false },
    ])
    expect(
      await fixture.query(
        "SELECT tablename FROM pg_tables WHERE schemaname='public' AND tablename LIKE 'outbound_proxy_%' ORDER BY 1",
      ),
    ).toEqual([{ tablename: 'outbound_proxy_key' }, { tablename: 'outbound_proxy_registration' }])
    await fixture.undoLastMigration({ transaction: 'each' })
    expect(await fixture.query('SELECT id FROM box')).toEqual([{ id: 'existing' }])
    expect(await fixture.showMigrations()).toBe(true)
    await source()
    expect(await fixture.showMigrations()).toBe(false)
  })

  it.each([
    'CREATE INDEX box_organization_id_proxy_idx ON box (id)',
    'CREATE TABLE outbound_proxy_revision (id uuid)',
    "ALTER TYPE api_key_permissions_enum ADD VALUE 'delete:proxies'",
    'INSERT INTO checkpoint (environment) VALUES (\'{"outboundProxy":{}}\')',
    "INSERT INTO migrations (timestamp,name) VALUES (1795000001000,'AddOutboundProxyRegistry1795000001000')",
  ])('stops before adopting preview state from %s', async (sql) => {
    await fixture.showMigrations()
    await fixture.query(sql)
    await expect(fixture.runMigrations()).rejects.toThrow('Back up and inspect')
    expect(await fixture.query("SELECT to_regclass('outbound_proxy_key') AS key")).toEqual([{ key: null }])
    expect(await fixture.showMigrations()).toBe(true)
  })

  it.each([
    "INSERT INTO outbound_proxy_key (id,active) VALUES ('a',true)",
    "INSERT INTO api_key VALUES ('{read:proxies}')",
    "INSERT INTO organization_role VALUES ('{write:proxies}')",
    'INSERT INTO checkpoint (environment) VALUES (\'{"outboundProxy":{}}\')',
    `INSERT INTO outbound_proxy_registration (organization_id,id,name,url)
       SELECT id, id, 'office', 'https://proxy.example.com' FROM organization`,
  ])('preserves data and migration history on rollback with %s', async (sql) => {
    await source()
    await fixture.query(sql)
    await expect(fixture.undoLastMigration({ transaction: 'each' })).rejects.toThrow('Cannot revert retained')
    expect(await fixture.showMigrations()).toBe(false)
    expect(await fixture.query('SELECT name FROM migrations')).toHaveLength(1)
  })
})
