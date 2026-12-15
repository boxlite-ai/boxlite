import { MigrationInterface, QueryRunner } from 'typeorm'

type TableTarget = { qualified: string; schema: string }
type IndexTarget = { index: string; schema: string; definition: string }

export class AddApiHotPathIndexes1795737600000 implements MigrationInterface {
  transaction = false

  async up(queryRunner: QueryRunner): Promise<void> {
    const runnerTable = await this.qualifiedTable(queryRunner, 'runner')
    const jobTable = await this.qualifiedTable(queryRunner, 'job')
    const targets: IndexTarget[] = [
      {
        index: 'idx_runner_api_key',
        schema: runnerTable.schema,
        definition: `ON ${runnerTable.qualified} ("apiKey")`,
      },
      {
        index: 'idx_job_runner_status_created_at',
        schema: jobTable.schema,
        definition: `ON ${jobTable.qualified} ("runnerId", status, "createdAt")`,
      },
      {
        index: 'idx_job_in_progress_updated_at',
        schema: jobTable.schema,
        definition: `ON ${jobTable.qualified} ("updatedAt") WHERE status = 'IN_PROGRESS'`,
      },
      {
        index: 'idx_job_resource_created_at',
        schema: jobTable.schema,
        definition: `ON ${jobTable.qualified} ("resourceType", "resourceId", "createdAt")`,
      },
    ]
    for (const target of targets) {
      const [existing] = await queryRunner.query(
        `SELECT indisvalid FROM pg_index WHERE indexrelid = to_regclass(format('%I.%I', $1::text, $2::text))`,
        [target.schema, target.index],
      )
      if (existing?.indisvalid === false) {
        await queryRunner.query(`DROP INDEX CONCURRENTLY IF EXISTS ${this.qualifiedIndex(target.schema, target.index)}`)
      }
      await queryRunner.query(`CREATE INDEX CONCURRENTLY IF NOT EXISTS ${target.index} ${target.definition}`)
    }
    // The previous indexes stay redundant only once every replacement is
    // valid. A CREATE INDEX CONCURRENTLY aborted by concurrent DDL — the
    // deployment deadlock that left public.job unindexed in production — must
    // not take the old indexes down with it, so this migration can safely
    // rebuild on its next run (a failed migration is not recorded).
    for (const target of targets) {
      const [built] = await queryRunner.query(
        "SELECT indisvalid FROM pg_index WHERE indexrelid = to_regclass(format('%I.%I', $1::text, $2::text))",
        [target.schema, target.index],
      )
      if (built?.indisvalid !== true) {
        const state = built === undefined ? 'missing' : 'invalid'
        throw new Error(
          `Index ${target.schema}.${target.index} is ${state} after its concurrent build; keeping the previous indexes in place`,
        )
      }
    }
    for (const index of ['job_runnerId_status_index', 'job_resourceType_resourceId_index']) {
      await queryRunner.query(`DROP INDEX CONCURRENTLY IF EXISTS ${this.qualifiedIndex(jobTable.schema, index)}`)
    }
  }

  async down(queryRunner: QueryRunner): Promise<void> {
    const runnerTable = await this.qualifiedTable(queryRunner, 'runner')
    const jobTable = await this.qualifiedTable(queryRunner, 'job')
    await queryRunner.query(
      `CREATE INDEX CONCURRENTLY IF NOT EXISTS "job_runnerId_status_index" ON ${jobTable.qualified} ("runnerId", status)`,
    )
    await queryRunner.query(
      `CREATE INDEX CONCURRENTLY IF NOT EXISTS "job_resourceType_resourceId_index" ON ${jobTable.qualified} ("resourceType", "resourceId")`,
    )
    for (const index of [
      'idx_job_resource_created_at',
      'idx_job_in_progress_updated_at',
      'idx_job_runner_status_created_at',
    ]) {
      await queryRunner.query(`DROP INDEX CONCURRENTLY IF EXISTS ${this.qualifiedIndex(jobTable.schema, index)}`)
    }
    await queryRunner.query(
      `DROP INDEX CONCURRENTLY IF EXISTS ${this.qualifiedIndex(runnerTable.schema, 'idx_runner_api_key')}`,
    )
  }

  // PostgreSQL places indexes in the table's schema, even when another schema
  // comes first in search_path, so every name below is qualified with the
  // table's actual schema instead of the connection's search_path. The index
  // name is quoted too: the legacy names are mixed-case identifiers created
  // quoted (e.g. "job_runnerId_status_index"), and an unquoted DROP folds to
  // lowercase, misses the object, and — with IF EXISTS — silently no-ops. The
  // validity lookup quotes through format('%I.%I', …) for the same reason: an
  // unquoted to_regclass argument folds and misses, and the stale index then
  // skips its DROP CONCURRENTLY repair path.
  private qualifiedIndex(schema: string, index: string): string {
    return `"${schema}"."${index}"`
  }

  private async qualifiedTable(queryRunner: QueryRunner, table: 'runner' | 'job'): Promise<TableTarget> {
    const { options } = queryRunner.connection
    const schema = 'schema' in options ? options.schema : undefined
    const [target] = (await queryRunner.query(
      `SELECT format('%I.%I', n.nspname, c.relname) AS qualified, n.nspname AS schemaname
      FROM pg_class c
      JOIN pg_namespace n ON n.oid = c.relnamespace
      WHERE c.oid = to_regclass(CASE WHEN $1::text IS NULL THEN '${table}' ELSE format('%I.${table}', $1) END)`,
      [schema ?? null],
    )) as Array<{ qualified: string; schemaname: string }>
    if (!target) throw new Error(`Could not find the ${table} table for the API hot-path index migration`)
    return { qualified: target.qualified, schema: target.schemaname }
  }
}
