/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

import { MigrationInterface, QueryRunner } from 'typeorm'

export class DropWebhookInitialization1797033600000 implements MigrationInterface {
  async up(runner: QueryRunner): Promise<void> {
    await runner.query('DROP TABLE IF EXISTS "webhook_initialization"')
  }

  async down(runner: QueryRunner): Promise<void> {
    await runner.query(`CREATE TABLE "webhook_initialization" (
      "organizationId" varchar NOT NULL,
      "svixApplicationId" varchar,
      "lastError" text,
      "retryCount" integer NOT NULL DEFAULT 0,
      "createdAt" timestamptz NOT NULL DEFAULT now(),
      "updatedAt" timestamptz NOT NULL DEFAULT now(),
      CONSTRAINT "webhook_initialization_organizationId_pk" PRIMARY KEY ("organizationId")
    )`)
  }
}
