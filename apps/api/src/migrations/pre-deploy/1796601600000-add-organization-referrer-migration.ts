import { MigrationInterface, QueryRunner } from 'typeorm'

export class AddOrganizationReferrer1796601600000 implements MigrationInterface {
  async up(runner: QueryRunner): Promise<void> {
    await runner.query('ALTER TABLE "organization" ADD COLUMN "referredByOrganizationId" uuid')
    await runner.query(`CREATE INDEX "organization_referred_by_organization_idx"
      ON "organization" ("referredByOrganizationId") WHERE "referredByOrganizationId" IS NOT NULL`)
  }

  async down(runner: QueryRunner): Promise<void> {
    await runner.query('ALTER TABLE "organization" DROP COLUMN "referredByOrganizationId"')
  }
}
