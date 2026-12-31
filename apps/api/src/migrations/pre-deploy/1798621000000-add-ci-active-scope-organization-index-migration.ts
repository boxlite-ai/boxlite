/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import type { MigrationInterface, QueryRunner } from 'typeorm'

const index = 'ci_active_scope_org_idx'
const expressionIndex = 'ci_active_scope_organization_idx'

interface Target {
  table: string
  name: string
  id: number | null
  valid: boolean | null
  matches: boolean | null
  columnReady: boolean | null
}

export class AddCiActiveScopeOrganizationIndex1798621000000 implements MigrationInterface {
  transaction = false

  async up(runner: QueryRunner): Promise<void> {
    const previous = await this.inspect(runner, expressionIndex)
    const target = await this.inspect(runner, index)
    if (!target.columnReady) {
      // Release the metadata lock before the concurrent build waits for older snapshots.
      const [{ lock_timeout: timeout }] = await runner.query('SHOW lock_timeout')
      try {
        await runner.query("SET lock_timeout = '1s'")
        await runner.query(`ALTER TABLE ${target.table} ADD COLUMN active_scope_organization text`)
      } finally {
        await runner.query("SELECT set_config('lock_timeout',$1,false)", [timeout])
      }
    }

    if (!target.valid) {
      if (target.id !== null) await runner.query(`DROP INDEX CONCURRENTLY ${target.name}`)
      await runner.query(`CREATE INDEX CONCURRENTLY ${index}
        ON ${target.table} (namespace, active_scope_organization) WHERE record_key LIKE 'active-scope/%'`)
    }
    const built = await this.inspect(runner, index)
    if (!built.valid || !built.columnReady) throw new Error(`Missing or invalid index ${target.name}`)

    // Dev can have the expression index from the earlier build of this PR.
    const current = await this.inspect(runner, expressionIndex)
    if (current.id !== previous.id) throw new Error(`Index changed during migration: ${current.name}`)
    if (current.id !== null) await runner.query(`DROP INDEX CONCURRENTLY ${current.name}`)
  }

  async down(runner: QueryRunner): Promise<void> {
    const target = await this.inspect(runner, index)
    if (target.id !== null) await runner.query(`DROP INDEX CONCURRENTLY ${target.name}`)
  }

  // Match PostgreSQL's complete definition, including its identifier quoting and schema qualification.
  private async inspect(runner: QueryRunner, name: string): Promise<Target> {
    const { options } = runner.connection
    const [target]: Target[] = await runner.query(
      `SELECT format('%I.%I', n.nspname, t.relname) AS "table",
              format('%I.%I', n.nspname, $2::text) AS name, c.oid AS id, i.indisvalid AS valid,
              a.atttypid='text'::regtype AND NOT a.attnotnull AND NOT a.atthasdef
                AND a.attgenerated='' AND a.attcollation='pg_catalog."default"'::regcollation AS "columnReady",
              i.indrelid=t.oid AND pg_get_indexdef(i.indexrelid) =
                format('CREATE INDEX %I ON %I.%I USING %I (%I, %s) WHERE (%I ~~ %L::%s)',
                  $2::text, n.nspname, t.relname, 'btree', 'namespace',
                  CASE WHEN $3::boolean THEN format('((%I ->> %L::%s))', 'payload', 'organization', format_type('text'::regtype,NULL))
                       ELSE quote_ident('active_scope_organization') END,
                  'record_key', 'active-scope/%', format_type('text'::regtype,NULL)) AS matches
       FROM pg_class t JOIN pg_namespace n ON n.oid=t.relnamespace
       LEFT JOIN pg_attribute a ON a.attrelid=t.oid AND a.attname='active_scope_organization' AND NOT a.attisdropped
       LEFT JOIN pg_class c ON c.relnamespace=n.oid AND c.relname=$2
       LEFT JOIN pg_index i ON i.indexrelid=c.oid
       WHERE t.relkind='r' AND t.oid=to_regclass(CASE WHEN $1::text IS NULL THEN 'ci_listener_state'
                                   ELSE format('%I.ci_listener_state', $1) END)`,
      ['schema' in options ? options.schema : null, name, name === expressionIndex],
    )
    if (!target) throw new Error(`Could not find ci_listener_state for ${name}`)
    if (target.columnReady === false) throw new Error(`Unexpected active_scope_organization column on ${target.table}`)
    if (target.id !== null && !target.matches) throw new Error(`${target.name} exists with an unexpected definition`)
    return target
  }
}
