import { DataSource, getMetadataArgsStorage } from 'typeorm'
import { Box } from '../../box/entities/box.entity'
import { DisableIdleStopByDefault1798200000000 } from './1798200000000-disable-idle-stop-by-default-migration'

it('disables idle shutdown in both the Box constructor and column metadata', () => {
  const column = getMetadataArgsStorage().columns.find((c) => c.target === Box && c.propertyName === 'autoStop')
  expect(column?.options.default).toBe(0)
  expect(new Box('us').autoStop).toBe(0)
})

const testWithDatabase = process.env.DB_HOST ? it : it.skip

testWithDatabase('changes only future inserts on upgrade and rollback', async () => {
  const database = await new DataSource({
    type: 'postgres',
    host: process.env.DB_HOST,
    port: Number(process.env.DB_PORT || 5432),
    username: process.env.DB_USERNAME,
    password: process.env.DB_PASSWORD,
    database: process.env.DB_DATABASE,
  }).initialize()
  try {
    await database.transaction(async (manager) => {
      const runner = manager.queryRunner
      if (!runner) throw new Error('Expected a transaction query runner')
      const migration = new DisableIdleStopByDefault1798200000000()
      await runner.query('SET LOCAL search_path TO pg_temp')
      await runner.query('CREATE TEMP TABLE box (id serial, "autoStop" integer NOT NULL DEFAULT 900) ON COMMIT DROP')
      await runner.query('INSERT INTO box ("autoStop") VALUES (DEFAULT), (0), (3600)')
      const timers = async () =>
        (await runner.query('SELECT "autoStop" FROM box ORDER BY id')).map((row: { autoStop: number }) => row.autoStop)
      await migration.up(runner)
      await runner.query('INSERT INTO box ("autoStop") VALUES (DEFAULT), (900)')
      expect(await timers()).toEqual([900, 0, 3600, 0, 900])
      await migration.down(runner)
      await runner.query('INSERT INTO box DEFAULT VALUES')
      expect(await timers()).toEqual([900, 0, 3600, 0, 900, 900])
    })
  } finally {
    await database.destroy()
  }
})
