import { MigrationInterface, QueryRunner } from 'typeorm'

export class AddRuntimeLogsAllowlist1798600000000 implements MigrationInterface {
  async up(queryRunner: QueryRunner): Promise<void> {
    await queryRunner.query(
      'ALTER TABLE "organization" ADD COLUMN IF NOT EXISTS "runtime_logs_enabled" boolean NOT NULL DEFAULT false',
    )
  }

  async down(queryRunner: QueryRunner): Promise<void> {
    await queryRunner.query('ALTER TABLE "organization" DROP COLUMN IF EXISTS "runtime_logs_enabled"')
  }
}
