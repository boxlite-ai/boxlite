/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { IndexDatabase } from '../../../test/index-database'
import { randomUUID } from 'node:crypto'
import { DataSource, QueryRunner } from 'typeorm'
import { AddApiHotPathIndexes1795737600000 } from './1795737600000-add-api-hot-path-indexes-migration'

const describeIfDatabase = process.env.DB_HOST ? describe : describe.skip
const indexDb = new IndexDatabase()
const migration = new AddApiHotPathIndexes1795737600000()
const connectionOptions = {
  type: 'postgres' as const,
  host: process.env.DB_HOST,
  port: Number(process.env.DB_PORT || 5432),
  username: process.env.DB_USERNAME,
  password: process.env.DB_PASSWORD,
  database: indexDb.name,
}

// Definitions mirror the entity decorators on Runner.apiKey and the Job
// indexes; if a decorator changes without this migration following, the
// assertions below fail on the installed database objects. Table names are
// matched without their schema prefix: pg_get_indexdef qualifies the table
// with the schema it landed in, which is exactly what the migration asserts.
const expectedIndexes: Array<{ name: string; contains: string[]; predicate?: string }> = [
  { name: 'idx_runner_api_key', contains: ['USING btree ("apiKey")'] },
  {
    name: 'idx_job_runner_status_created_at',
    contains: ['USING btree ("runnerId", status, "createdAt")'],
  },
  {
    name: 'idx_job_in_progress_updated_at',
    contains: ['USING btree ("updatedAt")'],
    predicate: "status = 'IN_PROGRESS'::text",
  },
  {
    name: 'idx_job_resource_created_at',
    contains: ['USING btree ("resourceType", "resourceId", "createdAt")'],
  },
]
const replacedIndexes = ['job_runnerId_status_index', 'job_resourceType_resourceId_index']

describeIfDatabase('API hot-path indexes (integration, real Postgres)', () => {
  beforeAll(() => indexDb.create())

  let db: DataSource
  let schema: string
  let shadow: string
  let runner: QueryRunner

  async function index(name: string) {
    const [entry] = await db.query(
      `SELECT i.indisvalid AS valid, pg_get_indexdef(i.indexrelid, 0, true) AS definition
      FROM pg_class c
      LEFT JOIN pg_index i ON i.indexrelid = c.oid
      WHERE c.oid = to_regclass($1)`,
      // The legacy names are mixed-case identifiers: unquoted, to_regclass
      // would fold them to lowercase and miss the exact object.
      [`"${schema}"."${name}"`],
    )
    return entry
  }

  beforeEach(async () => {
    const suffix = randomUUID().replaceAll('-', '')
    schema = `api_Migration_${suffix}`
    shadow = `api_shadow_${suffix}`
    db = await new DataSource({
      ...connectionOptions,
      schema,
      extra: { options: `-c search_path=${shadow},public` },
      migrations: [AddApiHotPathIndexes1795737600000],
      migrationsTransactionMode: 'each',
    }).initialize()
    await db.query(`CREATE SCHEMA "${schema}"`)
    await db.query(`CREATE SCHEMA "${shadow}"`)
    // The shadow tables deliberately lack the indexed columns: if the
    // migration's unqualified names resolved against the connection's
    // search_path shadow instead of the DataSource schema, CREATE INDEX would
    // error on the missing column and fail this suite loudly.
    await db.query(`CREATE TABLE "${shadow}".runner (id int)`)
    await db.query(`CREATE TABLE "${shadow}".job (id int)`)
    await db.query(`CREATE TABLE "${schema}".runner (
      id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
      "apiKey" text NOT NULL)`)
    await db.query(`CREATE TABLE "${schema}".job (
      "runnerId" uuid,
      status text NOT NULL,
      "resourceType" text,
      "resourceId" uuid,
      "createdAt" timestamptz NOT NULL DEFAULT now(),
      "updatedAt" timestamptz NOT NULL DEFAULT now())`)
    // The predecessors this migration replaces, exactly as 1741087887225
    // installed them: quoted mixed-case identifiers. An unquoted DROP INDEX
    // would fold the name to lowercase, miss these objects, and — with
    // IF EXISTS — silently leave them in place, which the assertions below
    // exist to catch.
    await db.query(`CREATE INDEX "job_runnerId_status_index" ON "${schema}".job ("runnerId", status)`)
    await db.query(`CREATE INDEX "job_resourceType_resourceId_index" ON "${schema}".job ("resourceType", "resourceId")`)
    runner = db.createQueryRunner()
  })

  afterEach(async () => {
    if (db?.isInitialized) {
      try {
        await runner?.release()
        await db.query(`DROP SCHEMA IF EXISTS "${schema}" CASCADE`)
        await db.query(`DROP SCHEMA IF EXISTS "${shadow}" CASCADE`)
      } finally {
        await db.destroy()
      }
    }
  })

  it('installs the hot-path indexes outside a transaction, retires the predecessors, and round-trips down()', async () => {
    // A successful runMigrations is itself the transactional-compatibility
    // proof: CREATE INDEX CONCURRENTLY cannot run inside a transaction block,
    // so any transaction wrap would abort every statement below.
    expect(await db.runMigrations()).toHaveLength(1)

    for (const expected of expectedIndexes) {
      const installed = await index(expected.name)
      expect(installed).toBeDefined()
      expect(installed.valid).toBe(true)
      for (const fragment of expected.contains) {
        expect(installed.definition).toContain(fragment)
      }
      if (expected.predicate) {
        expect(installed.definition).toContain(`WHERE ${expected.predicate}`)
      } else {
        expect(installed.definition).not.toContain(' WHERE ')
      }
    }
    for (const name of replacedIndexes) {
      expect(await index(name)).toBeUndefined()
    }

    // A mid-deploy rerun (migrations table not yet updated, binaries retried)
    // must keep every index exactly as installed and keep the predecessors
    // gone.
    const before = await Promise.all(expectedIndexes.map(({ name }) => index(name)))
    await migration.up(runner)
    const after = await Promise.all(expectedIndexes.map(({ name }) => index(name)))
    expect(after.map((entry) => entry.definition)).toEqual(before.map((entry) => entry.definition))
    for (const name of replacedIndexes) {
      expect(await index(name)).toBeUndefined()
    }

    await db.undoLastMigration({ transaction: 'none' })
    for (const { name } of expectedIndexes) {
      expect(await index(name)).toBeUndefined()
    }
    for (const name of replacedIndexes) {
      expect(await index(name)).toBeDefined()
    }

    // Re-applying after a rollback rebuilds the same set.
    await migration.up(runner)
    for (const expected of expectedIndexes) {
      expect((await index(expected.name)).valid).toBe(true)
    }
    for (const name of replacedIndexes) {
      expect(await index(name)).toBeUndefined()
    }
  })

  afterAll(() => indexDb.drop())
})
