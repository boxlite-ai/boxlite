// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { randomUUID } from 'node:crypto'
import { DataSource } from 'typeorm'
import { CheckpointDrain1796774400000 } from './1796774400000-checkpoint-drain-migration'

const integration = process.env.DB_HOST ? describe : describe.skip

integration('checkpoint drain protocol upgrade', () => {
  it('preserves Box ownership and blocks both directions while work is active', async () => {
    const db = await new DataSource({
      type: 'postgres',
      host: process.env.DB_HOST,
      port: Number(process.env.DB_PORT || 5432),
      username: process.env.DB_USERNAME,
      password: process.env.DB_PASSWORD,
      database: process.env.DB_DATABASE,
    }).initialize()
    const runner = db.createQueryRunner()
    try {
      await runner.startTransaction()
      await runner.query('SET LOCAL search_path = pg_temp')
      await runner.query('CREATE TEMP TABLE box (id text PRIMARY KEY, "runnerId" uuid)')
      await runner.query('CREATE TEMP TABLE box_migration ("boxId" text PRIMARY KEY REFERENCES box(id), state text)')
      await runner.query('CREATE TEMP TABLE job (type text, "completedAt" timestamptz)')
      const owner = randomUUID()
      await runner.query(`INSERT INTO box VALUES ('parked', $1)`, [owner])
      await runner.query(`INSERT INTO box_migration VALUES ('parked', 'pending_export')`)
      const migration = new CheckpointDrain1796774400000()
      await expect(migration.up(runner)).rejects.toThrow('Finish active runner drains')
      await runner.query(`UPDATE box_migration SET state = 'completed'`)
      await migration.up(runner)
      const [row] = await runner.query('SELECT * FROM box_migration')
      expect(row).toMatchObject({
        boxId: 'parked',
        state: 'completed',
        operationId: expect.any(String),
        targetSequence: 0,
        archive: null,
        activeJobId: null,
      })
      await runner.query(`INSERT INTO job VALUES ('DISCARD_EXPORTED_BOX', NULL)`)
      await expect(migration.down(runner)).rejects.toThrow('Finish active runner drains')
      await runner.query('UPDATE job SET "completedAt" = now()')
      await migration.down(runner)
      expect(await runner.query('SELECT * FROM box_migration')).toEqual([{ boxId: 'parked', state: 'completed' }])
      expect(await runner.query('SELECT * FROM box')).toEqual([{ id: 'parked', runnerId: owner }])
    } finally {
      if (runner.isTransactionActive) await runner.rollbackTransaction()
      await runner.release()
      await db.destroy()
    }
  })
})
