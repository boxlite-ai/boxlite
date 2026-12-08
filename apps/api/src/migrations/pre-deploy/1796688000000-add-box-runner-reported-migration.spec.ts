import { QueryRunner } from 'typeorm'
import { AddBoxRunnerReported1796688000000 } from './1796688000000-add-box-runner-reported-migration'

describe('AddBoxRunnerReported1796688000000', () => {
  it('adds the runner-reported marker column under a bounded lock and drops it on rollback', async () => {
    const runner = { query: jest.fn() } as unknown as QueryRunner
    const migration = new AddBoxRunnerReported1796688000000()

    await migration.up(runner)
    // The schema lock wait is bounded inside the migration's own transaction:
    // the sibling box migrations scope it with SET LOCAL, which commit or
    // rollback clears — a lock-timeout abort stays the 55P03 it is instead of
    // a finally RESET replacing it with 25P02.
    expect(migration.transaction).toBe(true)
    expect(runner.query).toHaveBeenNthCalledWith(1, "SET LOCAL lock_timeout = '5s'")
    expect(runner.query).toHaveBeenNthCalledWith(
      2,
      `ALTER TABLE "box" ADD COLUMN IF NOT EXISTS "runnerReported" boolean NOT NULL DEFAULT false`,
    )
    // The guard is lifted only once the ALTER has landed, so a later statement
    // sharing the transaction (suite bootstrap) does not inherit the bound.
    expect(runner.query).toHaveBeenLastCalledWith('SET LOCAL lock_timeout = DEFAULT')
    expect(runner.query).not.toHaveBeenCalledWith('RESET lock_timeout')
    // Existing rows keep the control-plane default: the create recovery keys
    // on the false side, and there is no backfill for historical ERROR rows.
    expect(runner.query).not.toHaveBeenCalledWith(expect.stringContaining('UPDATE'))

    await migration.down(runner)
    expect(runner.query).toHaveBeenCalledWith(`ALTER TABLE "box" DROP COLUMN IF EXISTS "runnerReported"`)
  })
})
