import { MigrationInterface, QueryRunner } from 'typeorm'

export class AddBoxExtendedOutbound1797426000000 implements MigrationInterface {
  transaction = true

  async up(runner: QueryRunner): Promise<void> {
    await runner.query("SET LOCAL lock_timeout = '5s'")
    await runner.query(`ALTER TABLE "box"
      ADD COLUMN "outboundDenyNet" text[]`)
    await runner.query('SET LOCAL lock_timeout = DEFAULT')
  }

  async down(runner: QueryRunner): Promise<void> {
    await runner.query("SET LOCAL lock_timeout = '5s'")
    await runner.query(`ALTER TABLE "box" DROP COLUMN "outboundDenyNet"`)
    await runner.query('SET LOCAL lock_timeout = DEFAULT')
  }
}
