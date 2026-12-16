/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import type { MigrationInterface, QueryRunner } from 'typeorm'

/**
 * Serves the organization usage-window reads on both usage tables: the
 * organization overview query and the admin usage UNION both filter by
 * organizationId equality plus a startAt range, which none of the existing
 * org-leading indexes covers — the (organizationId, endAt) index is partial on
 * cpu > 0, which these reads do not filter on.
 */
const TARGETS: Array<{ table: string; index: string; definition: string }> = [
  {
    table: 'box_usage_periods',
    index: 'idx_box_usage_periods_org_window',
    definition: '("organizationId", "startAt")',
  },
  {
    table: 'box_usage_periods_archive',
    index: 'idx_box_usage_periods_archive_org_window',
    definition: '("organizationId", "startAt")',
  },
]

export class AddUsageWindowIndexes1796836400001 implements MigrationInterface {
  transaction = false

  async up(queryRunner: QueryRunner): Promise<void> {
    const targets = []
    for (const target of TARGETS) {
      const table = await this.qualifiedTable(queryRunner, target.table)
      targets.push({
        index: target.index,
        schema: table.schema,
        definition: `ON ${table.qualified} ${target.definition}`,
      })
    }
    for (const target of targets) {
      const [existing] = await queryRunner.query(
        "SELECT indisvalid FROM pg_index WHERE indexrelid = to_regclass(format('%I.%I', $1::text, $2::text))",
        [target.schema, target.index],
      )
      // Interrupted concurrent builds leave invalid indexes that IF NOT EXISTS would skip.
      if (existing?.indisvalid === false) {
        await queryRunner.query(`DROP INDEX CONCURRENTLY IF EXISTS ${this.qualifiedIndex(target.schema, target.index)}`)
      }
      await queryRunner.query(`CREATE INDEX CONCURRENTLY IF NOT EXISTS ${target.index} ${target.definition}`)
    }
    for (const target of targets) {
      const [built] = await queryRunner.query(
        "SELECT indisvalid FROM pg_index WHERE indexrelid = to_regclass(format('%I.%I', $1::text, $2::text))",
        [target.schema, target.index],
      )
      if (built?.indisvalid !== true) {
        const state = built === undefined ? 'missing' : 'invalid'
        throw new Error(
          `Index ${target.schema}.${target.index} is ${state} after its concurrent build; the next boot retries the migration`,
        )
      }
    }
  }

  async down(queryRunner: QueryRunner): Promise<void> {
    for (const target of TARGETS) {
      const table = await this.qualifiedTable(queryRunner, target.table)
      await queryRunner.query(`DROP INDEX CONCURRENTLY IF EXISTS ${this.qualifiedIndex(table.schema, target.index)}`)
    }
  }

  // PostgreSQL places indexes in the table's schema even when another schema
  // comes first in search_path, so every name is qualified with the table's
  // actual schema instead of the connection's search_path.
  private qualifiedIndex(schema: string, index: string): string {
    return `"${schema}"."${index}"`
  }

  private async qualifiedTable(
    queryRunner: QueryRunner,
    table: string,
  ): Promise<{ qualified: string; schema: string }> {
    const { options } = queryRunner.connection
    const schema = 'schema' in options ? options.schema : undefined
    const [target] = (await queryRunner.query(
      `SELECT format('%I.%I', n.nspname, c.relname) AS qualified, n.nspname AS schemaname
      FROM pg_class c
      JOIN pg_namespace n ON n.oid = c.relnamespace
      WHERE c.oid = to_regclass(CASE WHEN $1::text IS NULL THEN '${table}' ELSE format('%I.${table}', $1) END)`,
      [schema ?? null],
    )) as Array<{ qualified: string; schemaname: string }>
    if (!target) throw new Error(`Could not find the ${table} table for the usage window index migration`)
    return { qualified: target.qualified, schema: target.schemaname }
  }
}
