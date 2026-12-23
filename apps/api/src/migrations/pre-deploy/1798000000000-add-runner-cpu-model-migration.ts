/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { MigrationInterface, QueryRunner } from 'typeorm'

export class AddRunnerCpuModel1798000000000 implements MigrationInterface {
  name = 'AddRunnerCpuModel1798000000000'

  public async up(queryRunner: QueryRunner): Promise<void> {
    // Nullable columns with no defaults avoid rewriting either table during rolling upgrades.
    await queryRunner.query(`ALTER TABLE "runner" ADD "cpuModel" character varying`)
    await queryRunner.query(`ALTER TABLE "runner" ADD "cpuFingerprint" character varying`)
    await queryRunner.query(`ALTER TABLE "checkpoint" ADD "sourceCpuModel" character varying`)
    await queryRunner.query(`ALTER TABLE "checkpoint" ADD "sourceCpuFingerprint" character varying`)
  }

  public async down(queryRunner: QueryRunner): Promise<void> {
    await queryRunner.query(`ALTER TABLE "checkpoint" DROP COLUMN "sourceCpuFingerprint"`)
    await queryRunner.query(`ALTER TABLE "checkpoint" DROP COLUMN "sourceCpuModel"`)
    await queryRunner.query(`ALTER TABLE "runner" DROP COLUMN "cpuFingerprint"`)
    await queryRunner.query(`ALTER TABLE "runner" DROP COLUMN "cpuModel"`)
  }
}
