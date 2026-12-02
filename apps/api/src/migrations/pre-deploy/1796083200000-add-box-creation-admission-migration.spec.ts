import { AddBoxCreationAdmission1796083200000 } from './1796083200000-add-box-creation-admission-migration'

describe('AddBoxCreationAdmission1796083200000', () => {
  it('adds admitted-by-default admission state and a partial cleanup index', async () => {
    const statements: string[] = []
    const runner = { query: jest.fn(async (sql: string) => statements.push(sql)) }

    await new AddBoxCreationAdmission1796083200000().up(runner as any)

    const sql = statements.join('\n')
    expect(sql).toContain('"creationAdmission" text NOT NULL DEFAULT \'admitted\'')
    expect(sql).toContain('"creationAdmissionReason" text')
    expect(sql).toContain('"creationAdmissionUpdatedAt" timestamptz NOT NULL DEFAULT now()')
    expect(sql).toContain("CHECK (\"creationAdmission\" IN ('pending', 'admitted', 'rejected'))")
    expect(sql).toContain('WHERE "creationAdmission" <> \'admitted\'')
  })

  it('drops the cleanup index and admission columns on rollback', async () => {
    const statements: string[] = []
    const runner = { query: jest.fn(async (sql: string) => statements.push(sql)) }

    await new AddBoxCreationAdmission1796083200000().down(runner as any)

    expect(statements.join('\n')).toContain('DROP INDEX IF EXISTS "box_creation_admission_cleanup_idx"')
    expect(statements.join('\n')).toContain('DROP COLUMN IF EXISTS "creationAdmissionUpdatedAt"')
    expect(statements.join('\n')).toContain('DROP COLUMN IF EXISTS "creationAdmission"')
  })
})
