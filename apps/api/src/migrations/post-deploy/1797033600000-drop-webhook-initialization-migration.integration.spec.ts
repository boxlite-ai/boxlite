/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

import { randomUUID } from 'node:crypto'
import { DataSource } from 'typeorm'
import { Migration1741087887225 } from '../1741087887225-migration'
import { DropWebhookInitialization1797033600000 } from './1797033600000-drop-webhook-initialization-migration'

const databaseSuite = process.env.DB_HOST ? describe : describe.skip

databaseSuite('Webhook storage rollout', () => {
  it('drops populated initialization records and restores the baseline schema on rollback', async () => {
    const database = 'webhook_' + randomUUID().replaceAll('-', '')
    const options = {
      type: 'postgres' as const,
      host: process.env.DB_HOST,
      port: Number(process.env.DB_PORT || 5432),
      username: process.env.DB_USERNAME,
      password: process.env.DB_PASSWORD,
      database: process.env.DB_DATABASE,
    }
    const admin = await new DataSource(options).initialize()
    const db = new DataSource({ ...options, database })
    try {
      await admin.query(`CREATE DATABASE "${database}"`)
      await db.initialize()
      const runner = db.createQueryRunner()
      try {
        await new Migration1741087887225().up(runner)
        const columns = () =>
          runner.query(`SELECT column_name, data_type, is_nullable, column_default
          FROM information_schema.columns WHERE table_name = 'webhook_initialization' ORDER BY ordinal_position`)
        const initial = await columns()
        await runner.query(`INSERT INTO webhook_initialization ("organizationId", "svixApplicationId")
          VALUES ('active', 'app_existing'), ('unprovisioned', NULL)`)

        const migration = new DropWebhookInitialization1797033600000()
        await migration.up(runner)
        expect(await columns()).toEqual([])
        await migration.up(runner)
        await migration.down(runner)
        expect(await columns()).toEqual(initial)
        expect(await runner.query('SELECT * FROM webhook_initialization')).toEqual([])
        await runner.query(`INSERT INTO webhook_initialization ("organizationId") VALUES ('existing')`)
        await expect(
          runner.query(`INSERT INTO webhook_initialization ("organizationId") VALUES ('existing')`),
        ).rejects.toMatchObject({ code: '23505' })
      } finally {
        await runner.release()
      }
    } finally {
      if (db.isInitialized) await db.destroy()
      await admin.query(`DROP DATABASE IF EXISTS "${database}"`)
      await admin.destroy()
    }
  }, 30000)
})
