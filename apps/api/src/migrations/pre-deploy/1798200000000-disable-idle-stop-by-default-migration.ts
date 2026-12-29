import { MigrationInterface, QueryRunner } from 'typeorm'

export class DisableIdleStopByDefault1798200000000 implements MigrationInterface {
  name = 'DisableIdleStopByDefault1798200000000'
  transaction = true

  async up(queryRunner: QueryRunner): Promise<void> {
    await queryRunner.query("SET LOCAL lock_timeout = '5s'")
    await queryRunner.query('ALTER TABLE "box" ALTER COLUMN "autoStop" SET DEFAULT 0')
    await queryRunner.query('SET LOCAL lock_timeout = DEFAULT')
  }

  async down(queryRunner: QueryRunner): Promise<void> {
    await queryRunner.query("SET LOCAL lock_timeout = '5s'")
    await queryRunner.query('ALTER TABLE "box" ALTER COLUMN "autoStop" SET DEFAULT 900')
    await queryRunner.query('SET LOCAL lock_timeout = DEFAULT')
  }
}
