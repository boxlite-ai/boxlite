/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

import type { MigrationInterface, QueryRunner } from 'typeorm'

export class AddOrganizationWebhook1797900000000 implements MigrationInterface {
  async up(queryRunner: QueryRunner): Promise<void> {
    await queryRunner.query(`
      CREATE TABLE "organization_webhook" (
        "organizationId" uuid PRIMARY KEY REFERENCES "organization" ("id") ON DELETE CASCADE,
        "url" text NOT NULL,
        "appliedUrl" text,
        "svixEndpointId" varchar,
        "syncStatus" varchar NOT NULL,
        "revision" integer NOT NULL,
        "lastErrorCode" varchar,
        "retries" integer NOT NULL DEFAULT 0,
        "nextRetryAt" timestamptz,
        "createdAt" timestamptz NOT NULL DEFAULT now(),
        "updatedAt" timestamptz NOT NULL DEFAULT now()
      )
    `)
    await queryRunner.query(`
      CREATE INDEX "organization_webhook_due" ON "organization_webhook" ("nextRetryAt") WHERE "nextRetryAt" IS NOT NULL
    `)
  }

  async down(queryRunner: QueryRunner): Promise<void> {
    await queryRunner.query('DROP TABLE "organization_webhook"')
  }
}
