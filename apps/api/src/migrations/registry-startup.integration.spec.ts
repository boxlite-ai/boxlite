import { randomUUID } from 'node:crypto'
import { join } from 'node:path'
import { createAdvisoryLockedDataSource } from '../database/advisory-locked-migrations'
import { DataSource } from 'typeorm'
import { baseDataSourceOptions } from './data-source'
import { IndexBoxOrganizationForProxy1795000000000 } from './pre-deploy/1795000000000-index-box-organization-for-proxy-migration'

const databaseSuite = process.env.DB_HOST ? describe : describe.skip
const registryMigrations = join(__dirname, 'pre-deploy/179500000[01]*-migration.{ts,js}')

databaseSuite('Registry migration at API startup (PostgreSQL)', () => {
  let schema: string
  let fixture: DataSource
  let sources: DataSource[]

  async function source(
    migrations: Array<string | typeof IndexBoxOrganizationForProxy1795000000000>,
    migrationsRun: boolean,
  ) {
    if (baseDataSourceOptions.type !== 'postgres') throw new Error('Requires PostgreSQL migration options')
    const database = await createAdvisoryLockedDataSource({
      ...baseDataSourceOptions,
      schema,
      entities: [],
      extra: { options: `-c search_path=${schema},public`, max: 1 },
      migrations,
      migrationsRun,
    })
    sources.push(database)
    return database
  }

  beforeEach(async () => {
    if (!['127.0.0.1', 'localhost', '::1'].includes(process.env.DB_HOST ?? '')) {
      throw new Error('Requires loopback PostgreSQL')
    }
    schema = `registry_startup_${randomUUID().replaceAll('-', '')}`
    sources = []
    fixture = await source([], false)
    await fixture.query(`CREATE SCHEMA "${schema}"`)
    await fixture.query('CREATE TABLE organization (id uuid PRIMARY KEY)')
    await fixture.query('CREATE TABLE box (id varchar PRIMARY KEY, "organizationId" uuid NOT NULL)')
  })

  afterEach(async () => {
    if (fixture?.isInitialized) {
      await fixture.query(`DROP SCHEMA IF EXISTS "${schema}" CASCADE`)
    }
    await Promise.all(sources.filter((database) => database.isInitialized).map((database) => database.destroy()))
  })

  function validatedReference() {
    return fixture.query(`
      SELECT convalidated AS validated
      FROM pg_constraint
      WHERE contype = 'f'
        AND conrelid = 'outbound_proxy_reference'::regclass
        AND confrelid = 'box'::regclass
    `)
  }

  it.each(['missing', 'invalid'])('restores a %s index whose migration is recorded', async (indexState) => {
    const initial = await source([IndexBoxOrganizationForProxy1795000000000], true)
    expect(await initial.showMigrations()).toBe(false)
    await fixture.query('DROP INDEX CONCURRENTLY box_organization_id_proxy_idx')
    if (indexState === 'invalid') {
      const blocker = fixture.createQueryRunner()
      const builder = (await source([], false)).createQueryRunner()
      try {
        await blocker.startTransaction()
        await blocker.query('LOCK TABLE box IN ROW EXCLUSIVE MODE')
        await builder.query("SET statement_timeout = '500ms'")
        await expect(new IndexBoxOrganizationForProxy1795000000000().up(builder)).rejects.toMatchObject({
          code: '57014',
        })
      } finally {
        if (blocker.isTransactionActive) await blocker.rollbackTransaction()
        await Promise.all([blocker.release(), builder.release()])
      }
      expect(
        await fixture.query(`
        SELECT indisvalid AS valid FROM pg_index WHERE indexrelid = 'box_organization_id_proxy_idx'::regclass
      `),
      ).toEqual([{ valid: false }])
    }

    await source([registryMigrations], true)

    expect(await validatedReference()).toEqual([{ validated: true }])
    expect(
      await fixture.query(
        `
      SELECT count(*)::int AS records FROM migrations WHERE name = $1
    `,
        [IndexBoxOrganizationForProxy1795000000000.name],
      ),
    ).toEqual([{ records: 1 }])
  })

  it('serializes two startup migrations before they read the same pending history', async () => {
    await Promise.all([source([registryMigrations], true), source([registryMigrations], true)])
    expect(await fixture.query('SELECT name FROM migrations')).toHaveLength(3)
    expect(await validatedReference()).toEqual([{ validated: true }])
    expect(await fixture.query('SELECT name FROM migrations GROUP BY name HAVING count(*) <> 1')).toEqual([])
  }, 15000)

  it('preserves populated Registry tables and history when schema rollback is requested', async () => {
    const registry = await source([registryMigrations], true)
    const org = randomUUID()
    const registration = randomUUID()
    await fixture.query('INSERT INTO organization VALUES ($1)', [org])
    await fixture.query('INSERT INTO box (id, "organizationId") VALUES ($1, $2)', ['test-box', org])
    await fixture.transaction(async (tx) => {
      await tx.query(
        `
        INSERT INTO outbound_proxy_registration (organization_id, id, name, current_revision)
        VALUES ($1, $2, 'proxy-test', 1)
      `,
        [org, registration],
      )
      await tx.query(
        `
        INSERT INTO outbound_proxy_revision (organization_id, registration_id, revision, url)
        VALUES ($1, $2, 1, 'https://example.test')
      `,
        [org, registration],
      )
    })
    await fixture.query(
      `
      INSERT INTO outbound_proxy_reference
        (organization_id, box_id, kind, registration_id, revision, runner_id, runtime_epoch, attempt_id)
      VALUES ($1, 'test-box', 'committed', $2, 1, 'runner', 'epoch', 'committed-attempt'),
             ($1, 'test-box', 'pending', $2, 1, 'runner', 'epoch', 'pending-attempt')
    `,
      [org, registration],
    )

    const history = await fixture.query('SELECT name FROM migrations ORDER BY id')
    await expect(registry.undoLastMigration({ transaction: 'each' })).rejects.toThrow(
      'populated outbound proxy Registry',
    )
    expect(await fixture.query('SELECT kind FROM outbound_proxy_reference ORDER BY kind')).toEqual([
      { kind: 'committed' },
      { kind: 'pending' },
    ])
    expect(await fixture.query('SELECT name FROM migrations ORDER BY id')).toEqual(history)
  })
})
