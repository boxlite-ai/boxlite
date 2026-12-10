import { MigrationInterface, QueryRunner } from 'typeorm'

export class AddJobDirectDispatching1796750000000 implements MigrationInterface {
  transaction = true

  async up(runner: QueryRunner): Promise<void> {
    // ADD COLUMN needs a brief ACCESS EXCLUSIVE lock on a high-write table: fail
    // the migration rather than queue every job query behind a long lock holder.
    // IF NOT EXISTS keeps a partially-applied retry idempotent, matching the
    // other pre-deploy migrations.
    await runner.query("SET LOCAL lock_timeout = '5s'")
    await runner.query('ALTER TABLE "job" ADD COLUMN IF NOT EXISTS "directDispatching" boolean NOT NULL DEFAULT false')
    await runner.query('SET LOCAL lock_timeout = DEFAULT')
  }

  async down(runner: QueryRunner): Promise<void> {
    await runner.query("SET LOCAL lock_timeout = '5s'")
    await runner.query('ALTER TABLE "job" DROP COLUMN IF EXISTS "directDispatching"')
    await runner.query('SET LOCAL lock_timeout = DEFAULT')
  }
}
