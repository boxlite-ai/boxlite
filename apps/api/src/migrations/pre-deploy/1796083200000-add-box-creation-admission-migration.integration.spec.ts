import { IndexDatabase, testPostgres } from '../../../test/index-database'
import { randomUUID } from 'node:crypto'
import { DataSource } from 'typeorm'
import { AddBoxCreationAdmission1796083200000 } from './1796083200000-add-box-creation-admission-migration'

const describeIfDatabase = process.env.DB_HOST ? describe : describe.skip
const indexDb = new IndexDatabase()
const connectionOptions = {
  type: 'postgres' as const,
  host: process.env.DB_HOST,
  port: Number(process.env.DB_PORT || 5432),
  username: process.env.DB_USERNAME,
  password: process.env.DB_PASSWORD,
  database: indexDb.name,
}

async function waitingForReversion(observer: DataSource, pid: number) {
  const [waiter] = await observer.query(
    `SELECT 1 FROM pg_stat_activity
     WHERE datname = current_database() AND pid = $1 AND wait_event_type = 'Lock'
       AND (query LIKE '%LOCK TABLE "box" IN ACCESS EXCLUSIVE MODE%'
         OR query LIKE '%DROP INDEX CONCURRENTLY IF EXISTS "box_creation_admission_cleanup_idx"%')`,
    [pid],
  )
  return Boolean(waiter)
}

const schema = `admission_migration_${process.pid}_${randomUUID().replaceAll('-', '')}`

describeIfDatabase('AddBoxCreationAdmission1796083200000 real PostgreSQL', () => {
  let dataSource: DataSource

  beforeAll(async () => {
    await indexDb.create()
    dataSource = await new DataSource({
      type: 'postgres',
      host: process.env.DB_HOST,
      port: Number(process.env.DB_PORT || 5432),
      username: process.env.DB_USERNAME,
      password: process.env.DB_PASSWORD,
      database: indexDb.name,
      schema,
      extra: { options: `-c search_path=${schema},public` },
    }).initialize()
    await dataSource.query(`CREATE SCHEMA "${schema}"`)
  })

  beforeEach(async () => {
    await dataSource.query(`DROP TABLE IF EXISTS "${schema}"."box"`)
    // `state` is a pre-existing production column; the cleanup index predicate
    // references it, so the fixture table must carry it before up() runs.
    await dataSource.query(
      `CREATE TABLE "${schema}"."box" (id text PRIMARY KEY, "state" text NOT NULL DEFAULT 'started')`,
    )
  })

  afterAll(async () => {
    if (!dataSource?.isInitialized) return
    try {
      await dataSource.query(`DROP SCHEMA IF EXISTS "${schema}" CASCADE`)
    } finally {
      await dataSource.destroy()
    }
  })

  it('adds compatible state, validates the constraint, creates the index, and supports retry', async () => {
    const runner = dataSource.createQueryRunner()
    const migration = new AddBoxCreationAdmission1796083200000()
    await migration.up(runner)
    await migration.up(runner)
    await runner.query(`INSERT INTO "${schema}"."box" (id) VALUES ('box-1')`)

    const rows = await runner.query(`SELECT "creationAdmission" FROM "${schema}"."box" WHERE id = 'box-1'`)
    expect(rows[0].creationAdmission).toBe('admitted')
    await expect(
      runner.query(`INSERT INTO "${schema}"."box" (id, "creationAdmission") VALUES ('box-2', 'unknown')`),
    ).rejects.toThrow()
    const indexes = await runner.query(
      `SELECT indexname FROM pg_indexes WHERE schemaname = '${schema}' AND indexname = 'box_creation_admission_cleanup_idx'`,
    )
    expect(indexes).toHaveLength(1)

    await migration.down(runner)
    const columns = await runner.query(
      `SELECT column_name FROM information_schema.columns WHERE table_schema = '${schema}' AND table_name = 'box'`,
    )
    // Only the admission columns are reverted; the pre-existing state column stays.
    expect(columns.map((row) => row.column_name)).toEqual(['id', 'state'])
  })

  it('refuses rollback while pending or rejected boxes remain', async () => {
    const runner = dataSource.createQueryRunner()
    const migration = new AddBoxCreationAdmission1796083200000()
    await migration.up(runner)
    await runner.query(`INSERT INTO "${schema}"."box" (id, "creationAdmission") VALUES ('box-pending', 'pending')`)

    await expect(migration.down(runner)).rejects.toThrow(/still pending or rejected/)
    // The refused rollback must not have dropped anything.
    const surviving = await runner.query(
      `SELECT column_name FROM information_schema.columns WHERE table_schema = '${schema}' AND table_name = 'box' AND column_name = 'creationAdmission'`,
    )
    expect(surviving).toHaveLength(1)

    await runner.query(`UPDATE "${schema}"."box" SET "creationAdmission" = 'admitted' WHERE id = 'box-pending'`)
    await migration.down(runner)
    const columns = await runner.query(
      `SELECT column_name FROM information_schema.columns WHERE table_schema = '${schema}' AND table_name = 'box'`,
    )
    expect(columns.map((row) => row.column_name)).toEqual(['id', 'state'])
    await runner.release()
  })

  it('stays retryable when the columns are already gone', async () => {
    const runner = dataSource.createQueryRunner()
    const migration = new AddBoxCreationAdmission1796083200000()
    await migration.up(runner)
    await migration.down(runner)
    // A rollback that already ran — or one interrupted after the DROP — must
    // not fail on the missing column the stranded scan reads: it skips the
    // scan and the IF EXISTS drops turn into no-ops.
    await migration.down(runner)
    const columns = await runner.query(
      `SELECT column_name FROM information_schema.columns WHERE table_schema = '${schema}' AND table_name = 'box'`,
    )
    expect(columns.map((row) => row.column_name)).toEqual(['id', 'state'])
    await runner.release()
  })

  it('ignores destroyed rejected tombstones when deciding whether rollback is safe', async () => {
    // Compensation only destroys: a rejected Box's tombstone waits out the 24h
    // cleanup retention as state=destroyed, and blocking the rollback on rows
    // that can never be drained again would pin the migration for a day.
    const runner = dataSource.createQueryRunner()
    const migration = new AddBoxCreationAdmission1796083200000()
    await migration.up(runner)
    await runner.query(
      `INSERT INTO "${schema}"."box" (id, "creationAdmission", "state") VALUES ('box-dead', 'rejected', 'destroyed')`,
    )

    await migration.down(runner)

    const columns = await runner.query(
      `SELECT column_name FROM information_schema.columns WHERE table_schema = '${schema}' AND table_name = 'box'`,
    )
    expect(columns.map((row) => row.column_name)).toEqual(['id', 'state'])
    await runner.release()
  })

  it('replaces an invalid index left by a cancelled concurrent build', async () => {
    const runner = dataSource.createQueryRunner()
    const migration = new AddBoxCreationAdmission1796083200000()
    await migration.up(runner)
    await runner.query('DROP INDEX CONCURRENTLY IF EXISTS "box_creation_admission_cleanup_idx"')

    const snapshot = dataSource.createQueryRunner()
    const builder = dataSource.createQueryRunner()
    let build: Promise<unknown> | undefined
    try {
      await snapshot.startTransaction('REPEATABLE READ')
      await snapshot.query('SELECT * FROM box')
      const [{ pid }] = await builder.query('SELECT pg_backend_pid() AS pid')
      await builder.query("SET statement_timeout = '10s'")
      build = builder.query(`CREATE INDEX CONCURRENTLY "box_creation_admission_cleanup_idx"
        ON box ("creationAdmission", "creationAdmissionUpdatedAt", "id")
        WHERE "creationAdmission" <> 'admitted' AND "state" <> 'destroyed'`)
      void build.catch(() => undefined)
      const deadline = Date.now() + 5000
      let phase: string | undefined
      while (Date.now() < deadline) {
        phase = (await dataSource.query('SELECT phase FROM pg_stat_progress_create_index WHERE pid = $1', [pid]))[0]
          ?.phase
        if (phase === 'waiting for old snapshots') break
        await new Promise((resolve) => setTimeout(resolve, 10))
      }
      expect(phase).toBe('waiting for old snapshots')
      await dataSource.query('SELECT pg_cancel_backend($1)', [pid])
      await expect(build).rejects.toMatchObject({ code: '57014' })
    } finally {
      if (snapshot.isTransactionActive) await snapshot.rollbackTransaction()
      await build?.catch(() => undefined)
      await builder.query('RESET statement_timeout')
      await builder.release()
      await snapshot.release()
    }

    const index = 'box_creation_admission_cleanup_idx'
    const qualifiedIndex = `${schema}.${index}`
    const readValidity = async () =>
      (await runner.query('SELECT indisvalid FROM pg_index WHERE indexrelid = to_regclass($1)', [qualifiedIndex]))[0]
        .indisvalid
    expect(await readValidity()).toBe(false)

    await migration.up(runner)

    expect(await readValidity()).toBe(true)
    await runner.release()
  }, 20_000)

  // The drain and the drop commit atomically: the advisory count reads only
  // committed rows, so an insert that was still uncommitted then cannot slip
  // past the recount taken inside the ACCESS EXCLUSIVE lock. The competing
  // transaction blocks the reversion — on the CONCURRENTLY index drop's
  // old-snapshot wait or on the table lock — and its commit lands before the
  // recount runs, so the reversion refuses instead of stranding a pending Box
  // whose columns are gone, and drains cleanly on the retry.
  it('counts an insert that commits while the reversion waits for the exclusive lock', async () => {
    const runner = dataSource.createQueryRunner()
    const migration = new AddBoxCreationAdmission1796083200000()
    await migration.up(runner)

    const competing = await new DataSource({ ...connectionOptions, extra: {} }).initialize()
    const competingRunner = competing.createQueryRunner()
    let reverting: Promise<void> | undefined
    try {
      // One pooled connection carries the whole competing transaction: its
      // uncommitted RowExclusive lock is what the reversion queues behind.
      await competingRunner.startTransaction()
      await competingRunner.query(
        `INSERT INTO "${schema}"."box" (id, "creationAdmission") VALUES ('box-race', 'pending')`,
      )

      const [{ pid }] = await runner.query('SELECT pg_backend_pid() AS pid')
      const [{ pid: competingPid }] = await competingRunner.query('SELECT pg_backend_pid() AS pid')
      reverting = migration.down(runner)
      void reverting.catch(() => undefined)

      // The reversion first counts committed rows (none); the competing
      // transaction then blocks it — on the CONCURRENTLY index drop's
      // old-snapshot wait or on the ACCESS EXCLUSIVE table lock. Those waits
      // surface as wait_event_type='Lock' on the reversion's own query
      // (the lock request itself rides a virtualxid, invisible as an
      // ungranted relation row), and either way the recount inside the lock
      // has not run yet, so a commit here must be caught by it.
      const deadline = Date.now() + 10_000
      let blocked = false
      while (Date.now() < deadline) {
        const waiter = await waitingForReversion(dataSource, pid)
        if (waiter) {
          blocked = true
          break
        }
        await new Promise((resolve) => setTimeout(resolve, 25))
      }
      expect(blocked).toBe(true)

      const unrelated = await waitingForReversion(dataSource, competingPid)
      const outside = await new DataSource(testPostgres()).initialize()
      try {
        expect(await waitingForReversion(outside, pid)).toBe(false)
      } finally {
        await outside.destroy()
      }
      await competingRunner.commitTransaction()

      await expect(reverting).rejects.toThrow(/still pending or rejected/)
      expect(unrelated).toBe(false)
      const surviving = await runner.query(
        `SELECT column_name FROM information_schema.columns
        WHERE table_schema = '${schema}' AND table_name = 'box' AND column_name = 'creationAdmission'`,
      )
      expect(surviving).toHaveLength(1)

      await runner.query(`DELETE FROM "${schema}"."box" WHERE id = 'box-race'`)
      await migration.down(runner)
      const columns = await runner.query(
        `SELECT column_name FROM information_schema.columns WHERE table_schema = '${schema}' AND table_name = 'box'`,
      )
      expect(columns.map((row) => row.column_name)).toEqual(['id', 'state'])
    } finally {
      try {
        if (competingRunner.isTransactionActive) await competingRunner.rollbackTransaction()
      } finally {
        await competingRunner.release()
        await competing.destroy()
        await reverting?.catch(() => undefined)
        await runner.release()
      }
    }
  }, 30_000)

  afterAll(() => indexDb.drop())
})
