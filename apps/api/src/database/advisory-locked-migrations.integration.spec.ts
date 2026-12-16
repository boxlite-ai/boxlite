import { randomUUID } from 'node:crypto'
import { DataSource, MigrationInterface, QueryRunner } from 'typeorm'
import { createAdvisoryLockedDataSource } from './advisory-locked-migrations'

const describeIfDatabase = process.env.DB_HOST ? describe : describe.skip
const schema = `migration_lock_${process.pid}_${randomUUID().replaceAll('-', '')}`

// The failure mode that destroyed the production job index: concurrent boot
// migrations with a transaction=false CONCURRENTLY build interleaved with a
// table ALTER. The test migrations reproduce that shape on a scratch table.
// TypeORM requires a timestamp suffix on the class name.
class ConcurrentIndex1900000000000 implements MigrationInterface {
  transaction = false
  async up(queryRunner: QueryRunner): Promise<void> {
    await queryRunner.query(`CREATE TABLE IF NOT EXISTS "${schema}"."race" (id text PRIMARY KEY)`)
    await queryRunner.query(`CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_race ON "${schema}"."race" ("id")`)
    await queryRunner.query(`ALTER TABLE "${schema}"."race" ADD COLUMN IF NOT EXISTS "added" boolean DEFAULT false`)
  }
  async down(queryRunner: QueryRunner): Promise<void> {
    await queryRunner.query(`DROP INDEX CONCURRENTLY IF EXISTS "${schema}".idx_race`)
    await queryRunner.query(`DROP TABLE IF EXISTS "${schema}"."race"`)
  }
}

class PlainTable1900000000000 implements MigrationInterface {
  async up(queryRunner: QueryRunner): Promise<void> {
    await queryRunner.query(`CREATE TABLE IF NOT EXISTS "${schema}"."plain" (id text PRIMARY KEY)`)
  }
  async down(queryRunner: QueryRunner): Promise<void> {
    await queryRunner.query(`DROP TABLE IF EXISTS "${schema}"."plain"`)
  }
}

function connection(database: string, max?: number) {
  return {
    type: 'postgres' as const,
    host: process.env.DB_HOST,
    port: Number(process.env.DB_PORT || 5432),
    username: process.env.DB_USERNAME,
    password: process.env.DB_PASSWORD,
    database,
    schema,
    migrations: [PlainTable1900000000000, ConcurrentIndex1900000000000],
    migrationsTransactionMode: 'each' as const,
    migrationsRun: false,
    ...(max === undefined ? {} : { extra: { max } }),
  }
}

describeIfDatabase('advisory-locked startup migrations (integration, real Postgres)', () => {
  let admin: DataSource
  let databaseName: string

  beforeAll(async () => {
    databaseName = `migration_lock_${process.pid}_${randomUUID().replaceAll('-', '')}`
    admin = await new DataSource({
      type: 'postgres',
      host: process.env.DB_HOST,
      port: Number(process.env.DB_PORT || 5432),
      username: process.env.DB_USERNAME,
      password: process.env.DB_PASSWORD,
      database: process.env.DB_DATABASE,
    }).initialize()
    await admin.query(`CREATE DATABASE "${databaseName}"`)
    const bootstrap = await new DataSource({
      type: 'postgres',
      host: process.env.DB_HOST,
      port: Number(process.env.DB_PORT || 5432),
      username: process.env.DB_USERNAME,
      password: process.env.DB_PASSWORD,
      database: databaseName,
      schema,
    }).initialize()
    await bootstrap.query(`CREATE SCHEMA "${schema}"`)
    await bootstrap.destroy()
  })

  afterAll(async () => {
    if (admin?.isInitialized) {
      await admin.query(`DROP DATABASE IF EXISTS "${databaseName}"`)
      await admin.destroy()
    }
  })

  afterEach(async () => {
    delete process.env.MIGRATION_LOCK_TIMEOUT_MS
  })

  it('serializes four concurrent boots, records each migration once, and builds valid indexes', async () => {
    const instances = await Promise.all(
      Array.from({ length: 4 }, () =>
        createAdvisoryLockedDataSource({ ...connection(databaseName), migrationsRun: true }),
      ),
    )
    try {
      const [migrationsTable, raceColumns, indexValid] = await Promise.all([
        instances[0].query(`SELECT name FROM "${schema}"."migrations" ORDER BY name`),
        instances[0].query(
          `SELECT column_name FROM information_schema.columns WHERE table_schema = $1 AND table_name = 'race'`,
          [schema],
        ),
        instances[0].query(`SELECT indisvalid FROM pg_index WHERE indexrelid = to_regclass($1)`, [
          `${schema}.idx_race`,
        ]),
      ])
      // Every instance ran under the lock, so each migration is recorded once
      // — duplicate or partial records mean the boots raced.
      expect(migrationsTable.map((row: { name: string }) => row.name)).toEqual(
        expect.arrayContaining(['PlainTable1900000000000', 'ConcurrentIndex1900000000000']),
      )
      expect(migrationsTable).toHaveLength(2)
      expect(raceColumns.map((row: { column_name: string }) => row.column_name)).toContain('added')
      expect(indexValid[0]?.indisvalid).toBe(true)
    } finally {
      await Promise.all(instances.map((instance) => instance.destroy()))
    }
  })

  it('does not deadlock a max-one pool, because the lock connection is not pooled', async () => {
    const instance = await createAdvisoryLockedDataSource({
      ...connection(databaseName),
      migrationsRun: true,
      extra: { max: 1 },
    })
    try {
      const migrationsTable = await instance.query(`SELECT name FROM "${schema}"."migrations"`)
      expect(migrationsTable).toHaveLength(2)
    } finally {
      await instance.destroy()
    }
  })

  it('times out against a foreign lock holder and succeeds once it releases', async () => {
    const holder = await new DataSource({
      type: 'postgres',
      host: process.env.DB_HOST,
      port: Number(process.env.DB_PORT || 5432),
      username: process.env.DB_USERNAME,
      password: process.env.DB_PASSWORD,
      database: databaseName,
    }).initialize()
    const queryRunner = holder.createQueryRunner()
    await queryRunner.connect()
    // The same key pair createAdvisoryLockedDataSource uses ('BOXL','MIGR').
    await queryRunner.query('SELECT pg_advisory_lock($1, $2)', [0x424f584c, 0x4d494752])
    process.env.MIGRATION_LOCK_TIMEOUT_MS = '1000'
    try {
      await expect(
        createAdvisoryLockedDataSource({ ...connection(databaseName), migrationsRun: true }),
      ).rejects.toThrow(/migration advisory lock/)
      await queryRunner.query('SELECT pg_advisory_unlock($1, $2)', [0x424f584c, 0x4d494752])

      // Already-migrated instances skip the recorded migrations; the point is
      // that a released lock admits the next boot instead of failing it.
      const instance = await createAdvisoryLockedDataSource({
        ...connection(databaseName),
        migrationsRun: true,
      })
      expect(instance.isInitialized).toBe(true)
      await instance.destroy()
    } finally {
      await queryRunner.release()
      await holder.destroy()
    }
  }, 30_000)
})
