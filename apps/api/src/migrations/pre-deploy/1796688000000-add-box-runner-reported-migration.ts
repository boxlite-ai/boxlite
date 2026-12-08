import { MigrationInterface, QueryRunner } from 'typeorm'

export class AddBoxRunnerReported1796688000000 implements MigrationInterface {
  name = 'AddBoxRunnerReported1796688000000'

  public async up(queryRunner: QueryRunner): Promise<void> {
    // The column answers "whose words the errorReason carries": the create
    // recovery keys on its false side, so rows keep the control-plane default.
    // No backfill — pre-existing ERROR rows age out of the recovery window.
    await queryRunner.query(`ALTER TABLE "box" ADD "runnerReported" boolean NOT NULL DEFAULT false`)
  }

  public async down(queryRunner: QueryRunner): Promise<void> {
    await queryRunner.query(`ALTER TABLE "box" DROP COLUMN "runnerReported"`)
  }
}
