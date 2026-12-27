/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { IndexDatabase } from '../../../test/index-database'
import { randomUUID } from 'node:crypto'
import { DataSource, QueryRunner } from 'typeorm'
import { AddCheckpointReconcileIndexes1796836400000 } from './1796836400000-add-checkpoint-reconcile-indexes-migration'

const describeIfDatabase = process.env.DB_HOST ? describe : describe.skip
const indexDb = new IndexDatabase()
const migration = new AddCheckpointReconcileIndexes1796836400000()
const connectionOptions = {
  type: 'postgres' as const,
  host: process.env.DB_HOST,
  port: Number(process.env.DB_PORT || 5432),
  username: process.env.DB_USERNAME,
  password: process.env.DB_PASSWORD,
  database: indexDb.name,
}
const INDEXES = ['checkpoint_creating_job_idx', 'checkpoint_operation_pending_job_idx']

describeIfDatabase('Checkpoint reconcile indexes (integration, real Postgres)', () => {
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
    schema = `reconcile_${suffix}`
    shadow = `reconcile_shadow_${suffix}`
    db = await new DataSource({
      ...connectionOptions,
      schema,
      extra: { options: `-c search_path=${shadow},public -c statement_timeout=5s` },
      migrations: [AddCheckpointReconcileIndexes1796836400000],
      migrationsTransactionMode: 'each',
    }).initialize()
    await db.query(`CREATE SCHEMA "${schema}"`)
    await db.query(`CREATE SCHEMA "${shadow}"`)
    await db.query(`CREATE TABLE "${schema}"."checkpoint" (
      id uuid PRIMARY KEY, "activeJobId" uuid, state varchar NOT NULL DEFAULT 'creating')`)
    await db.query(`CREATE TABLE "${schema}"."checkpoint_operation" (
      id uuid PRIMARY KEY, "jobId" uuid NOT NULL, state varchar NOT NULL DEFAULT 'pending')`)
    await db.query(`CREATE TABLE "${schema}"."job" (
      id uuid PRIMARY KEY, status varchar NOT NULL, "completedAt" timestamptz)`)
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

  it('installs both partial indexes as valid and stays idempotent on re-run', async () => {
    expect(await db.runMigrations()).toHaveLength(1)
    for (const [name, key, predicate] of [
      // pg_get_indexdef deparses the varchar comparison with explicit ::text casts.
      ['checkpoint_creating_job_idx', '("activeJobId")', "state::text = 'creating'::text"],
      ['checkpoint_operation_pending_job_idx', '("jobId")', "state::text = 'pending'::text"],
    ] as const) {
      const installed = await index(name)
      expect(installed).toMatchObject({ oid: expect.any(Number), valid: true, method: 'btree' })
      expect(installed.definition).toContain(key)
      expect(installed.definition).toContain(predicate)
    }
    await migration.up(runner)
    for (const name of INDEXES) {
      const still = await index(name)
      expect(still).toMatchObject({ valid: true })
    }
  })

  it('plans both reconcile arms through the partial indexes', async () => {
    await db.runMigrations()
    await db.query('SET enable_seqscan = off')
    try {
      const capturePlan = await db.query(`EXPLAIN (FORMAT JSON)
        SELECT job.* FROM "${schema}"."job" job
        JOIN "${schema}"."checkpoint" checkpoint ON checkpoint."activeJobId" = job.id
        WHERE checkpoint.state = 'creating'
          AND job.status IN ('COMPLETED', 'FAILED')
        ORDER BY job."completedAt" ASC LIMIT 100`)
      const captureText = JSON.stringify(capturePlan)
      expect(captureText).toContain('checkpoint_creating_job_idx')
      const usePlan = await db.query(`EXPLAIN (FORMAT JSON)
        SELECT job.* FROM "${schema}"."job" job
        JOIN "${schema}"."checkpoint_operation" operation ON operation."jobId" = job.id
        WHERE operation.state = 'pending'
          AND job.status IN ('COMPLETED', 'FAILED')
        ORDER BY job."completedAt" ASC LIMIT 100`)
      expect(JSON.stringify(usePlan)).toContain('checkpoint_operation_pending_job_idx')
    } finally {
      await db.query('RESET enable_seqscan')
    }
  })

  it('repairs an invalid index left by an interrupted concurrent build', async () => {
    await db.runMigrations()
    // undoLastMigration un-records the migration so the blocked attempt below
    // actually executes the concurrent build (and stays unrecorded on abort).
    await db.undoLastMigration({ transaction: 'none' })
    // Free the index first: DROP INDEX CONCURRENTLY itself waits on old
    // snapshots, so it must not race the snapshot that blocks the rebuild.
    await runner.query(`DROP INDEX CONCURRENTLY IF EXISTS "${schema}"."checkpoint_creating_job_idx"`)
    const snapshot = db.createQueryRunner()
    try {
      // A concurrent build must wait for this snapshot to finish; the short
      // statement_timeout turns that wait into the abort this runbook covers,
      // and an aborted migration stays unrecorded for the next boot to retry.
      await snapshot.startTransaction('REPEATABLE READ')
      await snapshot.query(`SELECT * FROM "${schema}"."checkpoint"`)
      await expect(db.runMigrations()).rejects.toMatchObject({ code: '57014' })
    } finally {
      if (snapshot.isTransactionActive) await snapshot.rollbackTransaction()
      await snapshot.release()
    }

    expect((await index('checkpoint_creating_job_idx')).valid).toBe(false)
    expect(await db.runMigrations()).toHaveLength(1)
    expect((await index('checkpoint_creating_job_idx')).valid).toBe(true)
  }, 20000)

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
