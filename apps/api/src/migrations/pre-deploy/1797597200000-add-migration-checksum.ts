// SPDX-License-Identifier: AGPL-3.0
import { MigrationInterface, QueryRunner } from 'typeorm'

export class AddMigrationChecksum1797597200000 implements MigrationInterface {
  async up(queryRunner: QueryRunner): Promise<void> {
    await queryRunner.query('ALTER TABLE "box_migration" ADD "archiveSha256" varchar(64) NULL')
  }

  async down(queryRunner: QueryRunner): Promise<void> {
    await queryRunner.query('ALTER TABLE "box_migration" DROP COLUMN "archiveSha256"')
  }
}
