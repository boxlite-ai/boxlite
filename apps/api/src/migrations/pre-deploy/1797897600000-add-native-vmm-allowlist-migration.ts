import { MigrationInterface, QueryRunner } from 'typeorm'

export class AddNativeVmmAllowlist1797897600000 implements MigrationInterface {
  async up(queryRunner: QueryRunner): Promise<void> {
    await queryRunner.query('ALTER TABLE "organization" ADD "nativeVmmEnabled" boolean NOT NULL DEFAULT false')
  }

  async down(queryRunner: QueryRunner): Promise<void> {
    await queryRunner.query('ALTER TABLE "organization" DROP COLUMN "nativeVmmEnabled"')
  }
}
