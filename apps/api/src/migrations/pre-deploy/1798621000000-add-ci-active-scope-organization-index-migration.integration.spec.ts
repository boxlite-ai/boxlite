/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { postgresStateTable } from '@boxlite-ai/ci-listener'
import { DataSource } from 'typeorm'
import { IndexDatabase, testPostgres } from '../../../test/index-database'
import { AddCiActiveScopeOrganizationIndex1798621000000 } from './1798621000000-add-ci-active-scope-organization-index-migration'

const integration = process.env.DB_HOST ? describe : describe.skip
integration('Hosted active-scope index (PostgreSQL)', () => {
  const database = new IndexDatabase()
  const index = 'ci_active_scope_org_idx'
  const previous = 'ci_active_scope_organization_idx'
  let db: DataSource
  beforeAll(() => database.create(['127.0.0.1', 'localhost', '::1']))
  afterAll(() => database.drop())
  beforeEach(async () => {
    db = await new DataSource({
      ...testPostgres(),
      database: database.name,
      schema: 'hosted',
      migrations: [AddCiActiveScopeOrganizationIndex1798621000000],
      migrationsTransactionMode: 'each',
    }).initialize()
    await db.query('CREATE SCHEMA hosted')
    const runner = db.createQueryRunner()
    try {
      await runner.query('SET search_path=hosted')
      await runner.query(postgresStateTable)
      await runner.query(`INSERT INTO ci_listener_state(namespace,record_key,record_version,schema_version,payload)
        VALUES ('app','active-scope/a',gen_random_uuid(),1,'{"active":1}'),
               ('app','box-native/b',gen_random_uuid(),1,'{"box":"b"}')`)
      await runner.query('RESET search_path')
    } finally {
      await runner.release()
    }
  })
  afterEach(async () => {
    if (db?.isInitialized) {
      try {
        await db.query('DROP SCHEMA hosted CASCADE')
      } finally {
        await db.destroy()
      }
    }
  })
  async function installed(name = index) {
    const [row] = await db.query(
      `SELECT indexrelid AS id, indisvalid AS valid, pg_get_indexdef(indexrelid,0,true) AS definition
       FROM pg_index WHERE indrelid='hosted.ci_listener_state'::regclass AND indexrelid=to_regclass($1)`,
      ['hosted.' + name],
    )
    return row
  }
  it('indexes active markers in the configured schema and preserves all records across reruns and rollback', async () => {
    const records = () => db.query('SELECT * FROM hosted.ci_listener_state ORDER BY record_key')
    const before = await records()
    expect(await db.runMigrations()).toHaveLength(1)
    const built = await installed()
    expect(built.valid).toBe(true)
    expect(built.definition).toContain('USING btree (namespace, active_scope_organization)')
    expect(built.definition).toContain("WHERE record_key ~~ 'active-scope/%'::text")
    const runner = db.createQueryRunner()
    try {
      await runner.query('SET quote_all_identifiers=on')
      await new AddCiActiveScopeOrganizationIndex1798621000000().up(runner)
      expect(await installed()).toEqual(built)
    } finally {
      await runner.query('RESET quote_all_identifiers')
      await runner.release()
    }
    await db.undoLastMigration({ transaction: 'none' })
    expect(await installed()).toBeUndefined()
    expect(await records()).toEqual(before)
  })
  it.each([
    '(updated_at)',
    "(namespace, active_scope_organization) WHERE record_key LIKE 'worker/%'",
    "(namespace, active_scope_organization text_pattern_ops) WHERE record_key LIKE 'active-scope/%'",
  ])('preserves a same-table index with the wrong definition %s', async (definition) => {
    await db.query(`CREATE INDEX ${index} ON hosted.ci_listener_state ${definition}`)
    const before = await installed()
    const runner = db.createQueryRunner()
    try {
      const migration = new AddCiActiveScopeOrganizationIndex1798621000000()
      await expect(migration.up(runner)).rejects.toThrow('unexpected definition')
      expect(await installed()).toEqual(before)
    } finally {
      await runner.release()
    }
  })
  it('refuses to roll back a replacement index with a different definition', async () => {
    await db.runMigrations()
    await db.query(`DROP INDEX hosted.${index}`)
    await db.query(`CREATE INDEX ${index} ON hosted.ci_listener_state (updated_at)`)
    const before = await installed()
    await expect(db.undoLastMigration({ transaction: 'none' })).rejects.toThrow('unexpected definition')
    expect(await installed()).toEqual(before)
  })
  it('rejects a conflicting projection column before building any index', async () => {
    await db.query("ALTER TABLE hosted.ci_listener_state ALTER COLUMN active_scope_organization SET DEFAULT 'wrong'")
    await expect(db.runMigrations()).rejects.toThrow('Unexpected active_scope_organization column')
    expect(await installed()).toBeUndefined()
  })
  it('keeps a lease renewal eligible for a heap-only update after migrating', async () => {
    await db.runMigrations()
    await db.query(`INSERT INTO hosted.ci_listener_state(namespace,record_key,record_version,schema_version,payload)
      VALUES ('app','@lease',gen_random_uuid(),1,'{"until":1000}')`)
    // The new tuple fits on this fresh page. Measure only the update in this statement.
    const [stats] = await db.query(`WITH renewed AS (
      UPDATE hosted.ci_listener_state SET record_version=gen_random_uuid(), payload='{"until":2000}',
        updated_at=clock_timestamp(), lease_until=to_timestamp(2), active_scope_organization=NULL
      WHERE namespace='app' AND record_key='@lease'
      RETURNING tableoid
    ) SELECT pg_stat_get_xact_tuples_hot_updated(tableoid)::int AS hot FROM renewed`)
    expect(stats.hot).toBe(1)
  })
  it('preserves an invalid index of a different shape', async () => {
    await expect(
      db.query(`CREATE UNIQUE INDEX CONCURRENTLY ${index} ON hosted.ci_listener_state(namespace)`),
    ).rejects.toMatchObject({ code: '23505' })
    const failed = await installed()
    expect(failed.valid).toBe(false)
    await expect(db.runMigrations()).rejects.toThrow('unexpected definition')
    expect(await installed()).toEqual(failed)
  })
  it('rebuilds a failed concurrent index only when the definition matches', async () => {
    // Force a real failed build with a value too large for a btree entry.
    await db.query(`UPDATE hosted.ci_listener_state SET active_scope_organization =
      (SELECT string_agg(md5(n::text),'') FROM generate_series(1,1024) n)
      WHERE record_key='active-scope/a'`)
    await expect(db.runMigrations()).rejects.toMatchObject({ code: '54000' })
    const failed = await installed()
    expect(failed.valid).toBe(false)
    await db.query(
      "UPDATE hosted.ci_listener_state SET active_scope_organization='tenant-a' WHERE record_key='active-scope/a'",
    )
    expect(await db.runMigrations()).toHaveLength(1)
    expect(await installed()).toMatchObject({ valid: true })
    expect((await installed()).id).not.toEqual(failed.id)
  })
  it('upgrades the dev expression index without rewriting the journal or losing the previous history', async () => {
    await db.query('ALTER TABLE hosted.ci_listener_state DROP COLUMN active_scope_organization')
    await db.query(`CREATE INDEX ${previous} ON hosted.ci_listener_state(namespace, (payload->>'organization'))
      WHERE record_key LIKE 'active-scope/%'`)
    await db.query(
      'CREATE TABLE hosted.migrations(id serial PRIMARY KEY, timestamp bigint NOT NULL, name varchar NOT NULL)',
    )
    const oldName = 'AddCiActiveScopeOrganizationIndex1798620000000'
    await db.query('INSERT INTO hosted.migrations(timestamp, name) VALUES(1798620000000,$1)', [oldName])
    const node = () => db.query("SELECT pg_relation_filenode('hosted.ci_listener_state'::regclass) AS node")
    const before = await node()
    expect(await db.runMigrations()).toHaveLength(1)
    expect(await node()).toEqual(before)
    expect(await installed(previous)).toBeUndefined()
    expect(await installed()).toMatchObject({ valid: true })
    await db.undoLastMigration({ transaction: 'none' })
    expect(await installed()).toBeUndefined()
    expect(await db.query('SELECT name FROM hosted.migrations')).toEqual([{ name: oldName }])
    await expect(db.undoLastMigration({ transaction: 'none' })).rejects.toThrow(oldName)
  })
  it('preserves a conflicting object under the previous dev index name', async () => {
    await db.query(`CREATE INDEX ${previous} ON hosted.ci_listener_state(updated_at)`)
    const before = await installed(previous)
    await expect(db.runMigrations()).rejects.toThrow('unexpected definition')
    expect(await installed(previous)).toEqual(before)
    expect(await installed()).toBeUndefined()
  })
  it('does not adopt or drop a colliding index on a different table', async () => {
    await db.query('CREATE TABLE hosted.unrelated (id int)')
    await db.query(`CREATE INDEX ${index} ON hosted.unrelated(id)`)
    await expect(db.runMigrations()).rejects.toThrow('unexpected definition')
    expect(await db.showMigrations()).toBe(true)
    expect(
      await db.query("SELECT indexname FROM pg_indexes WHERE schemaname='hosted' AND tablename='unrelated'"),
    ).toEqual([{ indexname: index }])
  })
})
