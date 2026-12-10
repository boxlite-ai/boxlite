import { randomUUID } from 'node:crypto'
import { DataSource, QueryRunner } from 'typeorm'
import { AddJobDirectDispatching1796750000000 } from './1796750000000-add-job-direct-dispatching-migration'

const describeIfDatabase = process.env.DB_HOST ? describe : describe.skip
const schema = `direct_dispatch_${process.pid}_${randomUUID().replaceAll('-', '')}`

describeIfDatabase('AddJobDirectDispatching1796750000000 (integration, real Postgres)', () => {
  let dataSource: DataSource

  beforeAll(async () => {
    dataSource = await new DataSource({
      type: 'postgres',
      host: process.env.DB_HOST,
      port: Number(process.env.DB_PORT || 5432),
      username: process.env.DB_USERNAME,
      password: process.env.DB_PASSWORD,
      database: process.env.DB_DATABASE,
      schema,
      extra: { options: `-c search_path=${schema},public` },
    }).initialize()
    await dataSource.query(`CREATE SCHEMA "${schema}"`)
    await dataSource.query(`CREATE TABLE "${schema}"."job" (id text PRIMARY KEY)`)
  })

  afterAll(async () => {
    if (!dataSource?.isInitialized) return
    await dataSource.query(`DROP SCHEMA IF EXISTS "${schema}" CASCADE`)
    await dataSource.destroy()
  })

  async function column(): Promise<Record<string, unknown> | undefined> {
    const rows = await dataSource.query(
      `SELECT data_type, is_nullable, column_default FROM information_schema.columns
       WHERE table_schema = $1 AND table_name = 'job' AND column_name = 'directDispatching'`,
      [schema],
    )
    return rows[0]
  }

  it('adds the column with its default, reruns idempotently, and rolls back cleanly', async () => {
    const runner = dataSource.createQueryRunner()
    const migration = new AddJobDirectDispatching1796750000000()

    await migration.up(runner)
    expect(await column()).toMatchObject({ data_type: 'boolean', is_nullable: 'NO', column_default: 'false' })
    await dataSource.query(`INSERT INTO "${schema}"."job" (id) VALUES ('job-1')`)
    const [row] = await dataSource.query(`SELECT "directDispatching" FROM "${schema}"."job" WHERE id = 'job-1'`)
    expect(row.directDispatching).toBe(false)

    // A partially-applied retry must not fail the rerun (IF NOT EXISTS).
    await migration.up(runner)
    expect(await column()).toMatchObject({ data_type: 'boolean', is_nullable: 'NO' })

    await migration.down(runner)
    expect(await column()).toBeUndefined()

    // A rollback rerun is idempotent too (IF EXISTS).
    await migration.down(runner)
    expect(await column()).toBeUndefined()

    await migration.up(runner)
    expect(await column()).toMatchObject({ data_type: 'boolean', is_nullable: 'NO' })
    await runner.release()
  })
})
