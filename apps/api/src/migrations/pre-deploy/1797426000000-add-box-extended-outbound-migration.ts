import { MigrationInterface, QueryRunner } from 'typeorm'

export class AddBoxExtendedOutbound1797426000000 implements MigrationInterface {
  transaction = true

  async up(runner: QueryRunner): Promise<void> {
    await runner.query("SET LOCAL lock_timeout = '5s'")
    await runner.query(`ALTER TABLE "box"
      ADD COLUMN "outboundDenyNet" text[],
      ADD COLUMN "warmPolicyClaimedAt" timestamptz(3),
      ADD CONSTRAINT "warm_policy_unassigned" CHECK ("warmPolicyClaimedAt" IS NULL OR
        "organizationId" IS NOT DISTINCT FROM '00000000-0000-0000-0000-000000000000')`)
    await runner.query('SET LOCAL lock_timeout = DEFAULT')
  }

  async down(runner: QueryRunner): Promise<void> {
    await runner.query("SET LOCAL lock_timeout = '5s'")
    await runner.query(`ALTER TABLE "box" DROP CONSTRAINT "warm_policy_unassigned",
      DROP COLUMN "warmPolicyClaimedAt", DROP COLUMN "outboundDenyNet"`)
    await runner.query('SET LOCAL lock_timeout = DEFAULT')
  }
}
