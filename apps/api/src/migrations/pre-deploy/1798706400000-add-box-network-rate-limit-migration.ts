// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { MigrationInterface, QueryRunner } from 'typeorm'

/** Expand step: earlier APIs ignore the column and read historical Boxes as unlimited. */
export class AddBoxNetworkRateLimit1798706400000 implements MigrationInterface {
  name = 'AddBoxNetworkRateLimit1798706400000'

  async up(runner: QueryRunner): Promise<void> {
    await runner.query("SET LOCAL lock_timeout = '5s'")
    await runner.query(`ALTER TABLE "box" ADD COLUMN "networkRateLimit" jsonb`)
    await runner.query('SET LOCAL lock_timeout = DEFAULT')
  }

  async down(runner: QueryRunner): Promise<void> {
    await runner.query("SET LOCAL lock_timeout = '5s'")
    await runner.query(`ALTER TABLE "box" DROP COLUMN "networkRateLimit"`)
    await runner.query('SET LOCAL lock_timeout = DEFAULT')
  }
}
