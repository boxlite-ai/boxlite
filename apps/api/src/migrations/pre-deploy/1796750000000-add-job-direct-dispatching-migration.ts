import { MigrationInterface, QueryRunner } from 'typeorm'

export class AddJobDirectDispatching1796750000000 implements MigrationInterface {
  async up(runner: QueryRunner): Promise<void> {
    await runner.query('ALTER TABLE "job" ADD COLUMN "directDispatching" boolean NOT NULL DEFAULT false')
  }

  async down(runner: QueryRunner): Promise<void> {
    await runner.query('ALTER TABLE "job" DROP COLUMN "directDispatching"')
  }
}
