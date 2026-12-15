/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

import { MigrationInterface, QueryRunner } from 'typeorm'

export class AddWebhookScope1797200000000 implements MigrationInterface {
  async up(runner: QueryRunner): Promise<void> {
    await runner.query(`ALTER TYPE "public"."api_key_permissions_enum" ADD VALUE IF NOT EXISTS 'write:webhooks'`)
  }

  async down(runner: QueryRunner): Promise<void> {
    // Region and Runner scopes may already be retired by a post-deploy migration.
    const [{ labels }] = await runner.query(`
      SELECT string_agg(quote_literal(enumlabel), ', ' ORDER BY enumsortorder) AS labels
      FROM pg_enum
      WHERE enumtypid = 'public.api_key_permissions_enum'::regtype AND enumlabel <> 'write:webhooks'
    `)
    await runner.query(`CREATE TYPE "public"."api_key_permissions_enum_before_webhooks" AS ENUM (${labels})`)
    await runner.query(`ALTER TABLE "public"."api_key" ALTER COLUMN permissions
      TYPE "public"."api_key_permissions_enum_before_webhooks"[]
      USING array_remove(permissions, 'write:webhooks')::text[]::"public"."api_key_permissions_enum_before_webhooks"[]`)
    await runner.query('DROP TYPE "public"."api_key_permissions_enum"')
    await runner.query(
      'ALTER TYPE "public"."api_key_permissions_enum_before_webhooks" RENAME TO "api_key_permissions_enum"',
    )
  }
}
