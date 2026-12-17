import { MigrationInterface, QueryRunner } from 'typeorm'

export class AddRuntimeLogsAllowlistAndEpoch1797500000000 implements MigrationInterface {
  async up(queryRunner: QueryRunner): Promise<void> {
    await queryRunner.query(
      'ALTER TABLE "organization" ADD COLUMN IF NOT EXISTS "main_logs_enabled" boolean NOT NULL DEFAULT false',
    )
    await queryRunner.query(
      'ALTER TABLE "organization" ADD COLUMN IF NOT EXISTS "exec_logs_enabled" boolean NOT NULL DEFAULT false',
    )
    await queryRunner.query('ALTER TABLE "box" ADD COLUMN IF NOT EXISTS "log_epoch" integer NOT NULL DEFAULT 0')
    await queryRunner.query('ALTER TABLE "box" ADD COLUMN IF NOT EXISTS "last_log_runner_id" uuid NULL')
  }

  async down(queryRunner: QueryRunner): Promise<void> {
    await queryRunner.query('ALTER TABLE "box" DROP COLUMN IF EXISTS "last_log_runner_id"')
    await queryRunner.query('ALTER TABLE "box" DROP COLUMN IF EXISTS "log_epoch"')
    await queryRunner.query('ALTER TABLE "organization" DROP COLUMN IF EXISTS "exec_logs_enabled"')
    await queryRunner.query('ALTER TABLE "organization" DROP COLUMN IF EXISTS "main_logs_enabled"')
  }
}
