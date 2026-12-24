/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { QueryRunner } from 'typeorm'
import { AddRunnerCpuModel1798100000000 } from './1798100000000-add-runner-cpu-model-migration'

describe('AddRunnerCpuModel1798100000000', () => {
  it('adds nullable cpu metadata columns without defaults and drops them in reverse order', async () => {
    const runner = { query: jest.fn() } as unknown as QueryRunner
    const migration = new AddRunnerCpuModel1798100000000()

    await migration.up(runner)
    expect(runner.query).toHaveBeenNthCalledWith(1, "SET LOCAL lock_timeout = '5s'")
    expect(runner.query).toHaveBeenNthCalledWith(
      2,
      `ALTER TABLE "runner" ADD COLUMN IF NOT EXISTS "cpuModel" character varying`,
    )
    expect(runner.query).toHaveBeenNthCalledWith(
      3,
      `ALTER TABLE "runner" ADD COLUMN IF NOT EXISTS "cpuFingerprint" character varying`,
    )
    expect(runner.query).toHaveBeenNthCalledWith(
      4,
      `ALTER TABLE "checkpoint" ADD COLUMN IF NOT EXISTS "sourceCpuModel" character varying`,
    )
    expect(runner.query).toHaveBeenNthCalledWith(
      5,
      `ALTER TABLE "checkpoint" ADD COLUMN IF NOT EXISTS "sourceCpuFingerprint" character varying`,
    )
    expect(runner.query).toHaveBeenNthCalledWith(6, 'SET LOCAL lock_timeout = DEFAULT')
    expect(runner.query).not.toHaveBeenCalledWith(expect.stringContaining('UPDATE'))

    await migration.down(runner)
    expect(runner.query).toHaveBeenNthCalledWith(7, "SET LOCAL lock_timeout = '5s'")
    expect(runner.query).toHaveBeenNthCalledWith(
      8,
      `ALTER TABLE "checkpoint" DROP COLUMN IF EXISTS "sourceCpuFingerprint"`,
    )
    expect(runner.query).toHaveBeenNthCalledWith(9, `ALTER TABLE "checkpoint" DROP COLUMN IF EXISTS "sourceCpuModel"`)
    expect(runner.query).toHaveBeenNthCalledWith(10, `ALTER TABLE "runner" DROP COLUMN IF EXISTS "cpuFingerprint"`)
    expect(runner.query).toHaveBeenNthCalledWith(11, `ALTER TABLE "runner" DROP COLUMN IF EXISTS "cpuModel"`)
    expect(runner.query).toHaveBeenNthCalledWith(12, 'SET LOCAL lock_timeout = DEFAULT')
  })
})
