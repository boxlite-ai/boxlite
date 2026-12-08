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
    // The ADD takes an ACCESS EXCLUSIVE lock, so it must run under the
    // session-scoped lock_timeout the migration sets and resets itself.
    expect(statements[0]).toBe(`SET lock_timeout = '5s'`)
    expect(statements[statements.length - 1]).toBe('RESET lock_timeout')
    expect(sql).toContain('ADD COLUMN IF NOT EXISTS "creationAdmission" text NOT NULL DEFAULT \'admitted\'')
    expect(sql).toContain('ADD COLUMN IF NOT EXISTS "creationAdmissionUpdatedAt" timestamptz')
    expect(sql).not.toContain('DEFAULT now()')
    expect(sql).toContain(`conrelid = 'box'::regclass`)
    expect(sql).toContain('NOT VALID')
    expect(sql).toContain('CREATE INDEX CONCURRENTLY IF NOT EXISTS')
    expect(sql).toContain(`WHERE "creationAdmission" <> 'admitted' AND "state" <> 'destroyed'`)
    expect(sql).toContain('VALIDATE CONSTRAINT "box_creation_admission_check"')
  })

  it('rebuilds an invalid index left by an interrupted concurrent build', async () => {
    const runner = {
      query: jest.fn(async (sql: string) =>
        sql.startsWith('SELECT indisvalid') ? [{ indisvalid: false }] : undefined,
      ),
    }

    await new AddBoxCreationAdmission1796083200000().up(runner as any)

    expect(runner.query).toHaveBeenCalledWith('DROP INDEX CONCURRENTLY IF EXISTS "box_creation_admission_cleanup_idx"')
  })

  it('drops the cleanup index and admission columns on rollback', async () => {
    const statements: string[] = []
    const runner = {
      query: jest.fn(async (sql: string) => {
        statements.push(sql)
        return sql.includes('SELECT count(*)') ? [{ stranded: 0 }] : undefined
      }),
    }

    await new AddBoxCreationAdmission1796083200000().down(runner as any)

    expect(statements.join('\n')).toContain('DROP INDEX CONCURRENTLY IF EXISTS "box_creation_admission_cleanup_idx"')
    expect(statements.join('\n')).toContain('DROP COLUMN IF EXISTS "creationAdmissionUpdatedAt"')
    expect(statements.join('\n')).toContain('DROP COLUMN IF EXISTS "creationAdmission"')
  })

  it('refuses rollback while boxes remain pending or rejected', async () => {
    const runner = {
      query: jest.fn(async (sql: string) => (sql.includes('SELECT count(*)') ? [{ stranded: 3 }] : undefined)),
    }

    await expect(new AddBoxCreationAdmission1796083200000().down(runner as any)).rejects.toThrow(
      '3 box(es) are still pending or rejected',
    )
    // The guard must fire before any destructive statement runs.
    expect(runner.query).not.toHaveBeenCalledWith(expect.stringContaining('DROP INDEX'))
    expect(runner.query).not.toHaveBeenCalledWith(expect.stringContaining('DROP COLUMN'))
  })
})
