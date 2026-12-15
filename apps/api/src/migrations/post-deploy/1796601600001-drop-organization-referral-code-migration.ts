import { MigrationInterface, QueryRunner } from 'typeorm'

export class DropOrganizationReferralCode1796601600001 implements MigrationInterface {
  async up(runner: QueryRunner): Promise<void> {
    await runner.query('ALTER TABLE "organization" DROP COLUMN "referralCode"')
  }

  async down(runner: QueryRunner): Promise<void> {
    await runner.query(`ALTER TABLE "organization"
      ADD COLUMN "referralCode" varchar(10),
      ADD CONSTRAINT "organization_referral_code_uq" UNIQUE ("referralCode")`)
  }
}
