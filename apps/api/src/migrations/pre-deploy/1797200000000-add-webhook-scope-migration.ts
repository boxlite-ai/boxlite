/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

import { MigrationInterface, QueryRunner } from 'typeorm'

export class AddWebhookScope1797200000000 implements MigrationInterface {
  async up(runner: QueryRunner): Promise<void> {
    await runner.query(`ALTER TYPE "public"."api_key_permissions_enum" ADD VALUE IF NOT EXISTS 'write:webhooks'`)
  }

  async down(runner: QueryRunner): Promise<void> {
    // PostgreSQL cannot remove one enum label. Preserve the previous order,
    // including retired labels that can still be present on existing keys.
    await runner.query(`CREATE TYPE "public"."api_key_permissions_enum_before_webhooks" AS ENUM (
      'write:registries', 'delete:registries', 'write:templates', 'delete:templates',
      'write:boxes', 'delete:boxes', 'read:volumes', 'write:volumes', 'delete:volumes',
      'write:regions', 'delete:regions', 'read:runners', 'write:runners', 'delete:runners',
      'read:audit_logs', 'read:images', 'delete:images', 'read:registries', 'write:images',
      'read:members', 'write:members', 'read:apps', 'write:apps', 'delete:apps',
      'write:secrets', 'read:secrets'
    )`)
    await runner.query(`ALTER TABLE "public"."api_key" ALTER COLUMN permissions
      TYPE "public"."api_key_permissions_enum_before_webhooks"[]
      USING array_remove(permissions, 'write:webhooks')::text[]::"public"."api_key_permissions_enum_before_webhooks"[]`)
    await runner.query('DROP TYPE "public"."api_key_permissions_enum"')
    await runner.query(
      'ALTER TYPE "public"."api_key_permissions_enum_before_webhooks" RENAME TO "api_key_permissions_enum"',
    )
  }
}
