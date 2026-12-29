/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { IndexDatabase } from '../../../test/index-database'
import { randomUUID } from 'node:crypto'
import { DataSource, QueryRunner } from 'typeorm'
import { AddUsageWindowIndexes1796836400001 } from './1796836400001-add-usage-window-indexes-migration'

const describeIfDatabase = process.env.DB_HOST ? describe : describe.skip
const indexDb = new IndexDatabase()
const migration = new AddUsageWindowIndexes1796836400001()
const connectionOptions = {
  type: 'postgres' as const,
  host: process.env.DB_HOST,
  port: Number(process.env.DB_PORT || 5432),
  username: process.env.DB_USERNAME,
  password: process.env.DB_PASSWORD,
  database: indexDb.name,
}
const INDEXES = ['idx_box_usage_periods_org_window', 'idx_box_usage_periods_archive_org_window']

describeIfDatabase('Usage window indexes (integration, real Postgres)', () => {
  beforeAll(() => indexDb.create())

  let db: DataSource
  let schema: string
  let shadow: string
  let runner: QueryRunner

  async function index(name: string) {
    const [entry] = await db.query(
      `SELECT c.oid, i.indisvalid AS valid, am.amname AS method,
        pg_get_indexdef(i.indexrelid, 0, true) AS definition
      FROM pg_class c
      LEFT JOIN pg_index i ON i.indexrelid = c.oid
      LEFT JOIN pg_am am ON am.oid = c.relam
      WHERE c.oid = to_regclass($1)`,
      [`"${schema}"."${name}"`],
    )
    return entry
  }

  beforeEach(async () => {
    const suffix = randomUUID().replaceAll('-', '')
    schema = `usage_window_${suffix}`
    shadow = `usage_window_shadow_${suffix}`
    db = await new DataSource({
      ...connectionOptions,
      schema,
      extra: { options: `-c search_path=${shadow},public` },
      migrations: [AddUsageWindowIndexes1796836400001],
      migrationsTransactionMode: 'each',
    }).initialize()
    await db.query(`CREATE SCHEMA "${schema}"`)
    await db.query(`CREATE SCHEMA "${shadow}"`)
    for (const table of ['box_usage_periods', 'box_usage_periods_archive']) {
      await db.query(`CREATE TABLE "${schema}"."${table}" (
        id uuid PRIMARY KEY, "organizationId" uuid NOT NULL,
        "startAt" timestamptz NOT NULL, "endAt" timestamptz NOT NULL, cpu float, disk float)`)
    }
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

  it('installs both org-window indexes as valid and stays idempotent on re-run', async () => {
    expect(await db.runMigrations()).toHaveLength(1)
    for (const name of INDEXES) {
      const installed = await index(name)
      expect(installed).toMatchObject({ oid: expect.any(Number), valid: true, method: 'btree' })
      expect(installed.definition).toContain('("organizationId", "startAt")')
    }
    await migration.up(runner)
    for (const name of INDEXES) {
      expect((await index(name)).valid).toBe(true)
    }
  })

  it('plans the org-window read through the new archive index', async () => {
    await db.runMigrations()
    await db.query('SET enable_seqscan = off')
    try {
      const plan = await db.query(
        `EXPLAIN (FORMAT JSON)
        SELECT "startAt", "endAt", cpu, disk FROM "${schema}"."box_usage_periods_archive"
        WHERE "organizationId" = $1 AND "startAt" < $2 AND "endAt" > $3`,
        ['00000000-0000-4000-8000-000000000001', '2026-12-01', '2026-11-01'],
      )
      expect(JSON.stringify(plan)).toContain('idx_box_usage_periods_archive_org_window')
    } finally {
      await db.query('RESET enable_seqscan')
    }
  })

  it('plans the org-window read through the new live-table index', async () => {
    await db.runMigrations()
    await db.query('SET enable_seqscan = off')
    try {
      const plan = await db.query(
        `EXPLAIN (FORMAT JSON)
        SELECT "startAt", "endAt", cpu, disk FROM "${schema}"."box_usage_periods"
        WHERE ("organizationId" = $1 AND "startAt" < $2 AND "endAt" IS NULL)
          OR ("organizationId" = $1 AND "startAt" < $2 AND "endAt" > $3)
        ORDER BY id ASC`,
        ['00000000-0000-4000-8000-000000000001', '2026-12-01', '2026-11-01'],
      )
      expect(JSON.stringify(plan)).toContain('idx_box_usage_periods_org_window')
    } finally {
      await db.query('RESET enable_seqscan')
    }
  })

  it('removes both indexes on down and rebuilds them on the next up', async () => {
    await db.runMigrations()
    // undoLastMigration runs down() and un-records the migration, so the
    // follow-up runMigrations() actually re-applies it.
    await db.undoLastMigration({ transaction: 'none' })
    for (const name of INDEXES) {
      expect(await index(name)).toBeUndefined()
    }
    expect(await db.runMigrations()).toHaveLength(1)
    for (const name of INDEXES) {
      expect((await index(name)).valid).toBe(true)
    }
  }, 20000)

  afterAll(() => indexDb.drop())
})
