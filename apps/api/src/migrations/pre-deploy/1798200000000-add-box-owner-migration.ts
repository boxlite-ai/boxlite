// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { MigrationInterface, QueryRunner } from 'typeorm'

export class AddBoxOwner1798200000000 implements MigrationInterface {
  name = 'AddBoxOwner1798200000000'
  transaction = true

  public async up(queryRunner: QueryRunner): Promise<void> {
    await queryRunner.query("SET LOCAL lock_timeout = '5s'")
    // Nullable with no default: the table is not rewritten, and every existing Box stays shared.
    await queryRunner.query('ALTER TABLE "box" ADD COLUMN IF NOT EXISTS "owner_id" character varying')
    await queryRunner.query('SET LOCAL lock_timeout = DEFAULT')
  }

  public async down(queryRunner: QueryRunner): Promise<void> {
    await queryRunner.query("SET LOCAL lock_timeout = '5s'")
    // Without its owner a private Box would open to the whole organization. The lock keeps one from
    // being saved between the check and the change.
    await queryRunner.query('LOCK TABLE "box" IN ACCESS EXCLUSIVE MODE')
    await queryRunner.query(`DO $$ BEGIN
      IF EXISTS (SELECT 1 FROM "box" WHERE "owner_id" IS NOT NULL AND "state" <> 'destroyed') THEN
        RAISE EXCEPTION 'Delete every private Box before removing its owner';
      END IF;
    END $$`)
    await queryRunner.query('ALTER TABLE "box" DROP COLUMN IF EXISTS "owner_id"')
    await queryRunner.query('SET LOCAL lock_timeout = DEFAULT')
  }
}
