import { MigrationInterface, QueryRunner } from 'typeorm'

export class AddBoxRunnerReported1796688000000 implements MigrationInterface {
  name = 'AddBoxRunnerReported1796688000000'

  // ADD COLUMN and DROP COLUMN each take ACCESS EXCLUSIVE on "box" even though
  // the change itself is quick, so the lock wait is bounded: a deploy that
  // arrives behind a long transaction fails fast instead of holding every
  // later query on the table behind its queue position. IF NOT EXISTS keeps a
  // retried deploy that already applied the change a no-op.
  private async guarded(queryRunner: QueryRunner, statement: string): Promise<void> {
    await queryRunner.query(`SET lock_timeout = '5s'`)
    try {
      await queryRunner.query(statement)
    } finally {
      await queryRunner.query(`RESET lock_timeout`)
    }
  }

  public async up(queryRunner: QueryRunner): Promise<void> {
    // The column answers "whose words the errorReason carries": the create
    // recovery keys on its false side, so rows keep the control-plane default.
    // No backfill — pre-existing ERROR rows age out of the recovery window.
    await this.guarded(
      queryRunner,
      `ALTER TABLE "box" ADD COLUMN IF NOT EXISTS "runnerReported" boolean NOT NULL DEFAULT false`,
    )
  }

  public async down(queryRunner: QueryRunner): Promise<void> {
    await this.guarded(queryRunner, `ALTER TABLE "box" DROP COLUMN IF EXISTS "runnerReported"`)
  }
}
