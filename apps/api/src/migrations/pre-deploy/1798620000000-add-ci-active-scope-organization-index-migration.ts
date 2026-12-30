/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import type { MigrationInterface, QueryRunner } from 'typeorm'

const index = 'ci_active_scope_organization_idx'

export class AddCiActiveScopeOrganizationIndex1798620000000 implements MigrationInterface {
  transaction = false

  async up(runner: QueryRunner): Promise<void> {
    const target = await this.target(runner)
    // An interrupted concurrent build leaves an invalid index that IF NOT EXISTS would skip.
    if (target.valid === false) await runner.query(`DROP INDEX CONCURRENTLY IF EXISTS ${target.name}`)
    await runner.query(`CREATE INDEX CONCURRENTLY IF NOT EXISTS ${index}
      ON ${target.table} (namespace, (payload->>'organization'))
      WHERE record_key LIKE 'active-scope/%'`)
    if (!(await this.target(runner)).valid) throw new Error(`Missing or invalid index ${target.name}`)
  }

  async down(runner: QueryRunner): Promise<void> {
    const target = await this.target(runner)
    if (target.valid !== null) await runner.query(`DROP INDEX CONCURRENTLY IF EXISTS ${target.name}`)
  }

  // The index belongs to the table's schema, which may differ from the first schema in search_path.
  private async target(runner: QueryRunner) {
    const { options } = runner.connection
    const [target] = (await runner.query(
      `SELECT format('%I.%I', n.nspname, t.relname) AS "table",
              format('%I.%I', n.nspname, $2::text) AS name, i.indisvalid AS valid
       FROM pg_class t JOIN pg_namespace n ON n.oid=t.relnamespace
       LEFT JOIN pg_index i ON i.indrelid=t.oid AND i.indexrelid=to_regclass(format('%I.%I', n.nspname, $2::text))
       WHERE t.oid=to_regclass(CASE WHEN $1::text IS NULL THEN 'ci_listener_state'
                                   ELSE format('%I.ci_listener_state', $1) END)`,
      ['schema' in options ? options.schema : null, index],
    )) as Array<{ table: string; name: string; valid: boolean | null }>
    if (!target) throw new Error(`Could not find ci_listener_state for ${index}`)
    return target
  }
}
