import { AddBoxCreationAdmission1796083200000 } from './1796083200000-add-box-creation-admission-migration'

describe('AddBoxCreationAdmission1796083200000', () => {
  it('adds compatible admission state without rewriting existing rows or blocking on index creation', async () => {
    const statements: string[] = []
    const runner = {
      query: jest.fn(async (sql: string) => {
        statements.push(sql)
        return sql.startsWith('SELECT indisvalid') ? [] : undefined
      }),
    }
    const migration = new AddBoxCreationAdmission1796083200000()

    await migration.up(runner as any)

    const sql = statements.join('\n')
    expect(migration.transaction).toBe(false)
    expect(sql).toContain('ADD COLUMN IF NOT EXISTS "creationAdmission" text NOT NULL DEFAULT \'admitted\'')
    expect(sql).toContain('ADD COLUMN IF NOT EXISTS "creationAdmissionUpdatedAt" timestamptz')
    expect(sql).not.toContain('DEFAULT now()')
    expect(sql).toContain('NOT VALID')
    expect(sql).toContain('CREATE INDEX CONCURRENTLY IF NOT EXISTS')
    expect(sql).toContain('VALIDATE CONSTRAINT "box_creation_admission_check"')
  })

  it('rebuilds an invalid index left by an interrupted concurrent build', async () => {
    const runner = {
      query: jest.fn(async (sql: string) => (sql.startsWith('SELECT indisvalid') ? [{ indisvalid: false }] : undefined)),
    }

    await new AddBoxCreationAdmission1796083200000().up(runner as any)

    expect(runner.query).toHaveBeenCalledWith('DROP INDEX CONCURRENTLY IF EXISTS "box_creation_admission_cleanup_idx"')
  })

  it('drops the cleanup index and admission columns on rollback', async () => {
    const statements: string[] = []
    const runner = { query: jest.fn(async (sql: string) => statements.push(sql)) }

    await new AddBoxCreationAdmission1796083200000().down(runner as any)

    expect(statements.join('\n')).toContain('DROP INDEX CONCURRENTLY IF EXISTS "box_creation_admission_cleanup_idx"')
    expect(statements.join('\n')).toContain('DROP COLUMN IF EXISTS "creationAdmissionUpdatedAt"')
    expect(statements.join('\n')).toContain('DROP COLUMN IF EXISTS "creationAdmission"')
  })
})
