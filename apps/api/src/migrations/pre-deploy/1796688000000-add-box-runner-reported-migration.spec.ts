import { QueryRunner } from 'typeorm'
import { AddBoxRunnerReported1796688000000 } from './1796688000000-add-box-runner-reported-migration'

describe('AddBoxRunnerReported1796688000000', () => {
  it('adds the runner-reported marker column and drops it on rollback', async () => {
    const runner = { query: jest.fn() } as unknown as QueryRunner
    const migration = new AddBoxRunnerReported1796688000000()

    await migration.up(runner)
    expect(runner.query).toHaveBeenCalledWith(`ALTER TABLE "box" ADD "runnerReported" boolean NOT NULL DEFAULT false`)
    // Existing rows keep the control-plane default: the create recovery keys
    // on the false side, and there is no backfill for historical ERROR rows.
    expect(runner.query).not.toHaveBeenCalledWith(expect.stringContaining('UPDATE'))

    await migration.down(runner)
    expect(runner.query).toHaveBeenLastCalledWith(`ALTER TABLE "box" DROP COLUMN "runnerReported"`)
  })
})
