import { MigrationInterface, QueryRunner } from 'typeorm'

export class AddBoxRunnerReported1796688000000 implements MigrationInterface {
  transaction = true

  // ADD COLUMN and DROP COLUMN each take ACCESS EXCLUSIVE on "box" even though
  // the change itself is quick, so the lock wait is bounded: a deploy that
  // arrives behind a long transaction fails fast instead of holding every
  // later query on the table behind its queue position. The bound lives in
  // SET LOCAL, scoped to this migration's transaction — commit or rollback
  // clears it, so a lock-timeout abort surfaces as its own 55P03 instead of
  // an unconditional RESET raising 25P02 over it in a finally block.
  // IF NOT EXISTS keeps a retried deploy that already applied the change a
  // no-op.
  private async guard(queryRunner: QueryRunner): Promise<void> {
    await queryRunner.query("SET LOCAL lock_timeout = '5s'")
  }

  public async up(queryRunner: QueryRunner): Promise<void> {
    // The column answers "whose words the errorReason carries": the create
    // recovery keys on its false side, so rows keep the control-plane default.
    // No backfill — pre-existing ERROR rows age out of the recovery window.
    await this.guard(queryRunner)
    await queryRunner.query(
      `ALTER TABLE "box" ADD COLUMN IF NOT EXISTS "runnerReported" boolean NOT NULL DEFAULT false`,
    )
    // A later statement sharing this transaction (suite bootstrap) runs unguarded.
    await queryRunner.query('SET LOCAL lock_timeout = DEFAULT')
  }

  public async down(queryRunner: QueryRunner): Promise<void> {
    await this.guard(queryRunner)
    await queryRunner.query(`ALTER TABLE "box" DROP COLUMN IF EXISTS "runnerReported"`)
    await queryRunner.query('SET LOCAL lock_timeout = DEFAULT')
  }
}
