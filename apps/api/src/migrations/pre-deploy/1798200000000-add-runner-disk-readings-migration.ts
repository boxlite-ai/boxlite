/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { MigrationInterface, QueryRunner } from 'typeorm'

export class AddRunnerDiskReadings1798200000000 implements MigrationInterface {
  transaction = true

  async up(runner: QueryRunner): Promise<void> {
    await runner.query("SET LOCAL lock_timeout = '5s'")
    await runner.query(`ALTER TABLE "runner" ADD COLUMN "diskMetricsAt" timestamptz`)
    await runner.query(`ALTER TABLE "runner_disk_usage_sample" ADD COLUMN "recent" jsonb`)
    await runner.query('SET LOCAL lock_timeout = DEFAULT')
  }

  async down(runner: QueryRunner): Promise<void> {
    await runner.query("SET LOCAL lock_timeout = '5s'")
    await runner.query(`ALTER TABLE "runner_disk_usage_sample" DROP COLUMN "recent"`)
    await runner.query(`ALTER TABLE "runner" DROP COLUMN "diskMetricsAt"`)
    await runner.query('SET LOCAL lock_timeout = DEFAULT')
  }
}
