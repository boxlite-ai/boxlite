/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { postgresStateTable } from '@boxlite-ai/ci-listener'
import { DataSource } from 'typeorm'
import { IndexDatabase, testPostgres } from '../../../test/index-database'
import { AddCiActiveScopeOrganizationIndex1798620000000 } from './1798620000000-add-ci-active-scope-organization-index-migration'

const integration = process.env.DB_HOST ? describe : describe.skip
integration('Hosted active-scope index (PostgreSQL)', () => {
  const database = new IndexDatabase()
  const index = 'ci_active_scope_organization_idx'
  let db: DataSource
  beforeAll(() => database.create(['127.0.0.1', 'localhost', '::1']))
  afterAll(() => database.drop())
  beforeEach(async () => {
    db = await new DataSource({
      ...testPostgres(),
      database: database.name,
      schema: 'hosted',
      migrations: [AddCiActiveScopeOrganizationIndex1798620000000],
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
  async function installed() {
    const [row] = await db.query(
      `SELECT indexrelid AS id, indisvalid AS valid, pg_get_indexdef(indexrelid,0,true) AS definition
       FROM pg_index WHERE indrelid='hosted.ci_listener_state'::regclass AND indexrelid=to_regclass($1)`,
      ['hosted.' + index],
    )
    return row
  }
  it('indexes active markers in the configured schema and preserves all records across reruns and rollback', async () => {
    const records = () => db.query('SELECT * FROM hosted.ci_listener_state ORDER BY record_key')
    const before = await records()
    expect(await db.runMigrations()).toHaveLength(1)
    const built = await installed()
    expect(built.valid).toBe(true)
    expect(built.definition).toContain("USING btree (namespace, (payload ->> 'organization'::text))")
    expect(built.definition).toContain("WHERE record_key ~~ 'active-scope/%'::text")
    const runner = db.createQueryRunner()
    try {
      await new AddCiActiveScopeOrganizationIndex1798620000000().up(runner)
      expect(await installed()).toEqual(built)
    } finally {
      await runner.release()
    }
    await db.undoLastMigration({ transaction: 'none' })
    expect(await installed()).toBeUndefined()
    expect(await records()).toEqual(before)
  })
  it('rebuilds an invalid index left by a failed concurrent build', async () => {
    await expect(
      db.query(`CREATE UNIQUE INDEX CONCURRENTLY ${index} ON hosted.ci_listener_state(namespace)`),
    ).rejects.toMatchObject({ code: '23505' })
    expect(await installed()).toMatchObject({ valid: false })
    expect(await db.runMigrations()).toHaveLength(1)
    expect(await installed()).toMatchObject({ valid: true })
  })
  it('does not adopt or drop a colliding index on a different table', async () => {
    await db.query('CREATE TABLE hosted.unrelated (id int)')
    await db.query(`CREATE INDEX ${index} ON hosted.unrelated(id)`)
    await expect(db.runMigrations()).rejects.toThrow('Missing or invalid index')
    expect(await db.showMigrations()).toBe(true)
    expect(
      await db.query("SELECT indexname FROM pg_indexes WHERE schemaname='hosted' AND tablename='unrelated'"),
    ).toEqual([{ indexname: index }])
  })
})
