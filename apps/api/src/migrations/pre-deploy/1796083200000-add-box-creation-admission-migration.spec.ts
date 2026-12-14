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
    // session-scoped lock_timeout the migration sets — and that timeout must
    // end before the CONCURRENTLY index work: their old-snapshot waits honor
    // lock_timeout, and one >5s transaction would abort the build (55P03) and
    // strand an INVALID index.
    expect(statements[0]).toBe(`SET lock_timeout = '5s'`)
    const resetAt = statements.indexOf('RESET lock_timeout')
    expect(resetAt).toBeGreaterThan(0)
    expect(statements[resetAt - 1]).toContain('NOT VALID')
    const createIndexAt = statements.findIndex((statement) => statement.includes('CREATE INDEX CONCURRENTLY'))
    const validateAt = statements.findIndex((statement) => statement.includes('VALIDATE CONSTRAINT'))
    expect(createIndexAt).toBeGreaterThan(resetAt)
    expect(validateAt).toBeGreaterThan(resetAt)
    expect(statements.slice(0, resetAt).join('\n')).not.toContain('CREATE INDEX CONCURRENTLY')
    expect(sql).toContain('ADD COLUMN IF NOT EXISTS "creationAdmission" text NOT NULL DEFAULT \'admitted\'')
    expect(sql).toContain('ADD COLUMN IF NOT EXISTS "creationAdmissionUpdatedAt" timestamptz')
    expect(sql).not.toContain('DEFAULT now()')
    expect(sql).toContain(`conrelid = 'box'::regclass`)
    expect(sql).toContain('NOT VALID')
    expect(sql).toContain('CREATE INDEX CONCURRENTLY IF NOT EXISTS')
    // The id tiebreak keeps the compensation scan's (updatedAt, id) tuple
    // ordering fully index-served within the partial prefix.
    expect(sql).toContain(`ON "box" ("creationAdmission", "creationAdmissionUpdatedAt", "id")`)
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
        return sql.includes('pg_attribute')
          ? [{ present: 1 }]
          : sql.includes('SELECT count(*)')
            ? [{ stranded: 0 }]
            : undefined
      }),
      startTransaction: jest.fn(async () => undefined),
      commitTransaction: jest.fn(async () => undefined),
      rollbackTransaction: jest.fn(async () => undefined),
    }

    await new AddBoxCreationAdmission1796083200000().down(runner as any)

    expect(statements.join('\n')).toContain('DROP INDEX CONCURRENTLY IF EXISTS "box_creation_admission_cleanup_idx"')
    expect(statements.join('\n')).toContain('DROP COLUMN IF EXISTS "creationAdmissionUpdatedAt"')
    expect(statements.join('\n')).toContain('DROP COLUMN IF EXISTS "creationAdmission"')
    // The drain and the drop share one transaction: the lock is taken under
    // the bounded timeout, the guarded columns drop inside it, and the
    // timeout resets only after the commit.
    const setAt = statements.indexOf(`SET lock_timeout = '5s'`)
    const lockAt = statements.indexOf('LOCK TABLE "box" IN ACCESS EXCLUSIVE MODE')
    const alterAt = statements.findIndex((statement) => statement.includes('DROP COLUMN IF EXISTS "creationAdmission"'))
    const resetAt = statements.indexOf('RESET lock_timeout')
    expect(setAt).toBeGreaterThan(-1)
    expect(lockAt).toBeGreaterThan(setAt)
    expect(alterAt).toBeGreaterThan(lockAt)
    expect(resetAt).toBeGreaterThan(alterAt)
    expect(runner.commitTransaction).toHaveBeenCalled()
  })

  it('skips the stranded scan when the admission column is already gone', async () => {
    const statements: string[] = []
    const runner = {
      query: jest.fn(async (sql: string) => {
        statements.push(sql)
        return sql.includes('pg_attribute') ? [] : undefined
      }),
      startTransaction: jest.fn(async () => undefined),
      commitTransaction: jest.fn(async () => undefined),
      rollbackTransaction: jest.fn(async () => undefined),
    }

    await new AddBoxCreationAdmission1796083200000().down(runner as any)

    // A rollback interrupted after the DROP stays retryable: no stranded scan
    // against a missing column, and the guarded drops still run.
    expect(statements.join('\n')).not.toContain('SELECT count(*)')
    expect(statements.join('\n')).toContain('DROP INDEX CONCURRENTLY IF EXISTS "box_creation_admission_cleanup_idx"')
    expect(statements.join('\n')).toContain('DROP COLUMN IF EXISTS "creationAdmission"')
  })

  it('refuses rollback while boxes remain pending or rejected', async () => {
    const statements: string[] = []
    const runner = {
      query: jest.fn(async (sql: string) => {
        statements.push(sql)
        return sql.includes('pg_attribute')
          ? [{ present: 1 }]
          : sql.includes('SELECT count(*)')
            ? [{ stranded: 3 }]
            : undefined
      }),
    }

    await expect(new AddBoxCreationAdmission1796083200000().down(runner as any)).rejects.toThrow(
      '3 box(es) are still pending or rejected',
    )
    // Destroyed rejected tombstones are already compensated and only wait out
    // the 24h cleanup retention window — they must not block the rollback.
    const strandedAt = statements.findIndex((statement) => statement.includes('SELECT count(*)'))
    expect(statements[strandedAt]).toContain(`AND "state" <> 'destroyed'`)
    // The guard must fire before any destructive statement runs.
    expect(runner.query).not.toHaveBeenCalledWith(expect.stringContaining('DROP INDEX'))
    expect(runner.query).not.toHaveBeenCalledWith(expect.stringContaining('DROP COLUMN'))
  })
})
