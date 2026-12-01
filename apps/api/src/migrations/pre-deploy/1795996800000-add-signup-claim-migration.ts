import { MigrationInterface, QueryRunner } from 'typeorm'

export class AddSignupClaim1795996800000 implements MigrationInterface {
  async up(runner: QueryRunner): Promise<void> {
    await runner.query('ALTER TABLE product_analytics_consent ADD COLUMN signup_claimed boolean NOT NULL DEFAULT false')
  }

  async down(runner: QueryRunner): Promise<void> {
    await runner.query('ALTER TABLE product_analytics_consent DROP COLUMN signup_claimed')
  }
}
