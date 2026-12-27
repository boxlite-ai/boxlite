import { closeStartupSources, IndexDatabase, settleAll, testPostgres } from '../../test/index-database'
import { randomUUID } from 'node:crypto'
import { join } from 'node:path'
import { createAdvisoryLockedDataSource } from '../database/advisory-locked-migrations'
import { DataSource } from 'typeorm'
import { baseDataSourceOptions } from './data-source'
import { IndexBoxOrganizationForProxy1795000000000 } from './pre-deploy/1795000000000-index-box-organization-for-proxy-migration'
import { RepairBoxOrganizationProxyIndex1795000000500 } from './pre-deploy/1795000000500-repair-box-organization-proxy-index-migration'

const databaseSuite = process.env.DB_HOST ? describe : describe.skip
const indexDb = new IndexDatabase({
  ...testPostgres(),
  ssl: baseDataSourceOptions.type === 'postgres' ? baseDataSourceOptions.ssl : false,
})
const registryMigrations = join(__dirname, 'pre-deploy/179500000[01]*-migration.{ts,js}')

databaseSuite('Registry migration at API startup (PostgreSQL)', () => {
  beforeAll(() => indexDb.create(['127.0.0.1', 'localhost', '::1']))

  let schema: string
  let fixture: DataSource
  let startups: Promise<DataSource>[] = []

  async function source(
    migrations: Array<string | typeof IndexBoxOrganizationForProxy1795000000000>,
    migrationsRun: boolean,
  ) {
    if (baseDataSourceOptions.type !== 'postgres') throw new Error('Requires PostgreSQL migration options')
    const startup = createAdvisoryLockedDataSource({
      ...baseDataSourceOptions,
      database: indexDb.name,
      schema,
      entities: [],
      extra: { options: `-c search_path=${schema},public`, max: 1 },
      migrations,
      migrationsRun,
    })
    startups.push(startup)
    return startup
  }

  beforeEach(async () => {
    schema = `registry_startup_${randomUUID().replaceAll('-', '')}`
    startups = []
    fixture = await source([], false)
    await fixture.query(`CREATE SCHEMA "${schema}"`)
    await fixture.query('CREATE TABLE organization (id uuid PRIMARY KEY)')
    await fixture.query('CREATE TABLE box (id varchar PRIMARY KEY, "organizationId" uuid NOT NULL)')
  })

  afterEach(async () => {
    await closeStartupSources(startups, async () => {
      if (fixture?.isInitialized) await fixture.query(`DROP SCHEMA IF EXISTS "${schema}" CASCADE`)
    })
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

  it('refuses to adopt or drop an unrelated same-name index', async () => {
    const runner = fixture.createQueryRunner()
    const index = new IndexBoxOrganizationForProxy1795000000000()
    try {
      await runner.query('CREATE INDEX box_organization_id_proxy_idx ON box (id)')
      await expect(index.up(runner)).rejects.toThrow('Unexpected definition')
      await expect(index.down(runner)).rejects.toThrow('Unexpected definition')
      expect(
        await runner.query(
          "SELECT indisunique FROM pg_index WHERE indexrelid = 'box_organization_id_proxy_idx'::regclass",
        ),
      ).toEqual([{ indisunique: false }])
    } finally {
      await runner.release()
    }
  })

  it('keeps the repaired index until the owning migration reverts', async () => {
    const runner = fixture.createQueryRunner()
    const index = new IndexBoxOrganizationForProxy1795000000000()
    const repair = new RepairBoxOrganizationProxyIndex1795000000500()
    try {
      await index.up(runner)
      await repair.up(runner)
      await repair.down()
      const read = () => runner.query("SELECT to_regclass('box_organization_id_proxy_idx') AS name")
      expect(await read()).toEqual([{ name: 'box_organization_id_proxy_idx' }])
      await index.down(runner)
      await index.down(runner)
      expect(await read()).toEqual([{ name: null }])
      await runner.query('ALTER TABLE box DROP COLUMN "organizationId"')
      await expect(index.up(runner)).rejects.toThrow('Could not find the Box table columns')
    } finally {
      await runner.release()
    }
  })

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
    await settleAll([source([registryMigrations], true), source([registryMigrations], true)])
    expect(await fixture.query('SELECT name FROM migrations')).toHaveLength(3)
    expect(await validatedReference()).toEqual([{ validated: true }])
    expect(await fixture.query('SELECT name FROM migrations GROUP BY name HAVING count(*) <> 1')).toEqual([])
  }, 15000)

  async function seedRegistry() {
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

    return { registry, registration }
  }

  it('keeps preview pins during upgrade and refuses rollback past live work', async () => {
    const { registration } = await seedRegistry()
    const migrations = [
      registryMigrations,
      join(__dirname, 'pre-deploy/1795153000000-*-migration.{ts,js}'),
      join(__dirname, 'pre-deploy/1797379200000-*-migration.{ts,js}'),
    ]
    const registry = await source(migrations, true)
    const pins = await fixture.query(`
      SELECT kind, registration_id, revision, runner_id, runtime_epoch, attempt_id, purpose, udp, intent, retry_at
      FROM outbound_proxy_reference WHERE box_id = 'test-box' ORDER BY kind
    `)
    expect(pins).toEqual(
      ['committed', 'pending'].map((kind) => ({
        kind,
        registration_id: registration,
        revision: 1,
        runner_id: 'runner',
        runtime_epoch: 'epoch',
        attempt_id: kind + '-attempt',
        purpose: 'legacy',
        udp: 'blocked',
        intent: null,
        retry_at: null,
      })),
    )
    await expect(
      fixture.query("UPDATE outbound_proxy_reference SET runtime_epoch = NULL WHERE kind = 'committed'"),
    ).rejects.toMatchObject({ code: '23514' })
    await fixture.query(`
      UPDATE outbound_proxy_reference SET purpose = 'bootstrap', runtime_epoch = NULL,
        intent = '{"phase":"start"}', retry_at = now() WHERE kind = 'pending'
    `)
    const revert = () => registry.undoLastMigration({ transaction: 'each' })
    await expect(revert()).rejects.toThrow('Cannot revert outstanding proxy work')
    expect(await registry.showMigrations()).toBe(false)
    await fixture.query("UPDATE outbound_proxy_reference SET intent = NULL, retry_at = NULL WHERE kind = 'pending'")
    await revert()
    await expect(revert()).rejects.toThrow('Cannot revert live proxy runtime references')
    await fixture.query("DELETE FROM outbound_proxy_reference WHERE kind = 'pending'")
    await revert()
    expect(await fixture.query('SELECT registration_id, attempt_id FROM outbound_proxy_reference')).toEqual([
      { registration_id: registration, attempt_id: 'committed-attempt' },
    ])
  })

  it('preserves populated Registry tables and history when schema rollback is requested', async () => {
    const { registry } = await seedRegistry()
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

  afterAll(() => indexDb.drop())
})
