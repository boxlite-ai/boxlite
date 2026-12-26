import { MigrationInterface, QueryRunner } from 'typeorm'

export class AddHubSpotClaim1798100000000 implements MigrationInterface {
  async up(runner: QueryRunner): Promise<void> {
    await runner.query(
      'ALTER TABLE product_analytics_consent ADD COLUMN hubspot_claimed boolean NOT NULL DEFAULT false',
    )
  }

  async down(runner: QueryRunner): Promise<void> {
    await runner.query('ALTER TABLE product_analytics_consent DROP COLUMN hubspot_claimed')
  }
}
