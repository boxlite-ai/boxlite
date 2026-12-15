import { AddApiHotPathIndexes1795737600000 } from './1795737600000-add-api-hot-path-indexes-migration'

describe('AddApiHotPathIndexes1795737600000', () => {
  function queryRunner(neverValid: string[] = []) {
    const options: { schema?: string } = {}
    // A catalog probe answers invalid until this mock session has seen the
    // concurrent build succeed for that index, mirroring real PostgreSQL.
    const built = new Set<string>()
    return {
      connection: { options },
      query: jest.fn().mockImplementation(async (sql: string, params: string[] = []) => {
        const schema = options.schema ?? 'public'
        if (sql.includes('CREATE INDEX CONCURRENTLY')) {
          for (const name of [
            'idx_runner_api_key',
            'idx_job_runner_status_created_at',
            'idx_job_in_progress_updated_at',
            'idx_job_resource_created_at',
          ]) {
            if (sql.includes(name)) built.add(name)
          }
          return []
        }
        if (sql.includes('indisvalid FROM pg_index')) {
          const name =
            (params.find((param) => typeof param === 'string' && param.includes('idx_')) ?? '').split('.').pop() ?? ''
          return [{ indisvalid: built.has(name) && !neverValid.includes(name) }]
        }
        if (sql.includes("THEN 'runner'")) {
          return [{ qualified: `"${schema}".runner`, schemaname: schema }]
        }
        if (sql.includes("THEN 'job'")) {
          return [{ qualified: `"${schema}".job`, schemaname: schema }]
        }
        return []
      }),
    }
  }

  it('rebuilds an invalid index and replaces the redundant two-column job indexes', async () => {
    const runner = queryRunner()
    const migration = new AddApiHotPathIndexes1795737600000()

    await migration.up(runner as never)

    const statements = runner.query.mock.calls.map(([sql]) => sql)
    expect(
      statements.some((sql) => sql.includes('DROP INDEX CONCURRENTLY IF EXISTS "public"."idx_runner_api_key"')),
    ).toBe(true)
    expect(statements.some((sql) => sql.includes('idx_runner_api_key') && sql.includes('ON "public".runner'))).toBe(
      true,
    )
    expect(statements.some((sql) => sql.includes('idx_job_runner_status_created_at'))).toBe(true)
    expect(statements.some((sql) => sql.includes("WHERE status = 'IN_PROGRESS'"))).toBe(true)
    expect(statements.some((sql) => sql.includes('idx_job_resource_created_at'))).toBe(true)
    // The legacy names are quoted mixed-case identifiers: an unquoted DROP
    // would fold to lowercase, miss them, and silently keep them in place.
    expect(
      statements.some((sql) => sql.includes('DROP INDEX CONCURRENTLY IF EXISTS "public"."job_runnerId_status_index"')),
    ).toBe(true)
    expect(
      statements.some((sql) =>
        sql.includes('DROP INDEX CONCURRENTLY IF EXISTS "public"."job_resourceType_resourceId_index"'),
      ),
    ).toBe(true)
  })

  // The production incident: an aborted concurrent build followed by the old
  // indexes being dropped anyway. The guard must fail the migration loudly and
  // leave the redundant-but-working indexes in place for the next boot.
  it('keeps the previous indexes when a concurrent build does not become valid', async () => {
    const runner = queryRunner(['idx_job_resource_created_at'])
    const migration = new AddApiHotPathIndexes1795737600000()

    await expect(migration.up(runner as never)).rejects.toThrow('idx_job_resource_created_at')

    const statements = runner.query.mock.calls.map(([sql]) => sql)
    expect(
      statements.some((sql) =>
        sql.includes('DROP INDEX CONCURRENTLY IF EXISTS "public"."job_resourceType_resourceId_index"'),
      ),
    ).toBe(false)
    expect(
      statements.some((sql) => sql.includes('DROP INDEX CONCURRENTLY IF EXISTS "public"."job_runnerId_status_index"')),
    ).toBe(false)
  })

  it('restores the original indexes before removing their replacements', async () => {
    const runner = queryRunner()
    const migration = new AddApiHotPathIndexes1795737600000()

    await migration.down(runner as never)

    const statements = runner.query.mock.calls.map(([sql]) => sql)
    const restoreFirst = statements.findIndex((sql) => sql.includes('job_runnerId_status_index'))
    const dropNew = statements.findIndex((sql) => sql.includes('DROP INDEX CONCURRENTLY IF EXISTS "public"."idx_job_'))
    expect(restoreFirst).toBeGreaterThanOrEqual(0)
    expect(dropNew).toBeGreaterThan(restoreFirst)
    expect(
      statements.some((sql) => sql.includes('DROP INDEX CONCURRENTLY IF EXISTS "public"."idx_runner_api_key"')),
    ).toBe(true)
    expect(
      statements.some((sql) =>
        sql.includes('CREATE INDEX CONCURRENTLY IF NOT EXISTS "job_runnerId_status_index" ON "public".job'),
      ),
    ).toBe(true)
  })

  it('fails loudly when the runner or job table cannot be found', async () => {
    const runner = queryRunner()
    runner.query.mockImplementation(async (sql: string) =>
      sql.includes("THEN 'runner'") ? [{ qualified: '"public".runner', schemaname: 'public' }] : [],
    )
    const migration = new AddApiHotPathIndexes1795737600000()

    await expect(migration.up(runner as never)).rejects.toThrow('Could not find the job table')
  })

  it('qualifies table and index names with the configured DataSource schema', async () => {
    const runner = queryRunner()
    runner.connection.options.schema = 'tenant_schema'
    const migration = new AddApiHotPathIndexes1795737600000()

    await migration.up(runner as never)

    const statements = runner.query.mock.calls.map(([sql]) => sql)
    expect(statements.some((sql) => sql.includes('ON "tenant_schema".runner ("apiKey")'))).toBe(true)
    expect(statements.some((sql) => sql.includes('ON "tenant_schema".job ("updatedAt")'))).toBe(true)
    expect(statements.some((sql) => sql.includes('"tenant_schema"."idx_runner_api_key"'))).toBe(true)
    expect(statements.some((sql) => sql.includes(`to_regclass(CASE WHEN $1::text IS NULL THEN 'runner'`))).toBe(true)
    expect(runner.query.mock.calls.find(([sql]) => sql.includes("THEN 'runner'"))?.[1]).toEqual(['tenant_schema'])
  })
})
