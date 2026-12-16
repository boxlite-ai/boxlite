/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { randomUUID } from 'node:crypto'
import { join } from 'node:path'
import { DataSource } from 'typeorm'
import { CustomNamingStrategy } from '../../common/utils/naming-strategy.util'
import { Box } from '../entities/box.entity'
import { BoxLastActivity } from '../entities/box-last-activity.entity'

const describeIfDatabase = process.env.DB_HOST ? describe : describe.skip

// The single-statement insert gate maps DEFAULT tokens to entity-decorator
// defaults, while the transactional insert leaves those columns to the table
// defaults the migrations built. The two paths write different values the day
// a migration and the entity disagree, so this spec compares the
// migration-built schema against the entity metadata — a synchronize()-built
// schema would agree by construction and prove nothing.
describeIfDatabase(
  'Box column defaults agree between migrations and entity metadata (integration, real Postgres)',
  () => {
    let dataSource: DataSource
    let databaseName: string

    beforeAll(async () => {
      databaseName = `box_defaults_${process.pid}_${randomUUID().replaceAll('-', '')}`
      const admin = await new DataSource({
        type: 'postgres',
        host: process.env.DB_HOST,
        port: Number(process.env.DB_PORT || 5432),
        username: process.env.DB_USERNAME,
        password: process.env.DB_PASSWORD,
        database: process.env.DB_DATABASE,
      }).initialize()
      try {
        await admin.query(`CREATE DATABASE "${databaseName}"`)
      } finally {
        await admin.destroy()
      }
      dataSource = await new DataSource({
        type: 'postgres',
        host: process.env.DB_HOST,
        port: Number(process.env.DB_PORT || 5432),
        username: process.env.DB_USERNAME,
        password: process.env.DB_PASSWORD,
        database: databaseName,
        // BoxLastActivity joins the metadata graph through Box's relation.
        entities: [Box, BoxLastActivity],
        migrations: [join(__dirname, '../../migrations/**/*-migration.{ts,js}')],
        migrationsTransactionMode: 'each',
        migrationsRun: true,
        namingStrategy: new CustomNamingStrategy(),
        entitySkipConstructor: true,
      }).initialize()
    }, 180_000)

    afterAll(async () => {
      if (dataSource?.isInitialized) await dataSource.destroy()
      if (databaseName) {
        const admin = await new DataSource({
          type: 'postgres',
          host: process.env.DB_HOST,
          port: Number(process.env.DB_PORT || 5432),
          username: process.env.DB_USERNAME,
          password: process.env.DB_PASSWORD,
          database: process.env.DB_DATABASE,
        }).initialize()
        try {
          await admin.query(`DROP DATABASE IF EXISTS "${databaseName}"`)
        } finally {
          await admin.destroy()
        }
      }
    }, 60_000)

    it('gives every Box decorator default the table default the migrations built', async () => {
      const tableRows = (await dataSource.query(
        `SELECT column_name, column_default FROM information_schema.columns
       WHERE table_schema = current_schema() AND table_name = 'box'`,
      )) as Array<{ column_name: string; column_default: string | null }>
      const tableDefaults = new Map(tableRows.map((row) => [row.column_name, row.column_default ?? null]))
      const mismatches: string[] = []

      for (const column of dataSource.getMetadata(Box).columns) {
        // Create/update timestamp columns are always bound as parameters by
        // insert(), never as DEFAULT tokens.
        if (column.isCreateDate || column.isUpdateDate || column.isVersion) continue
        const tableDefault = tableDefaults.get(column.databaseName) ?? null
        if (column.default === undefined || column.default === null) {
          // The insert gate maps such DEFAULT tokens to NULL, so a table
          // default here would make the two insert paths disagree.
          if (tableDefault !== null)
            mismatches.push(`${column.databaseName}: no decorator default but table default ${tableDefault}`)
          continue
        }
        if (
          typeof column.default === 'function' ||
          (typeof column.default === 'string' && /\(\s*\)\s*$/.test(column.default.trim()))
        ) {
          mismatches.push(`${column.databaseName}: declares an SQL-expression default the insert gate cannot express`)
          continue
        }
        // information_schema appends the column type's cast ('900'::integer).
        const literal = (tableDefault ?? '').replace(/::[^:]+$/, '').trim()
        if (literal !== expectedLiteral(column.default)) {
          mismatches.push(
            `${column.databaseName}: decorator default ${JSON.stringify(column.default)} but table default ${tableDefault}`,
          )
        }
      }
      expect(mismatches).toEqual([])
    })
  },
)

function expectedLiteral(value: unknown): string {
  // information_schema prints numeric and boolean defaults bare (900, false)
  // and strings, enums and jsonb documents as single-quoted literals
  // ('small', '{}'), both with the type cast appended.
  if (typeof value === 'number' || typeof value === 'boolean') return String(value)
  if (typeof value === 'string') return `'${value.replaceAll("'", "''")}'`
  if (typeof value === 'object') return `'${JSON.stringify(value).replaceAll("'", "''")}'`
  throw new Error(`Unexpected decorator default: ${String(value)}`)
}
