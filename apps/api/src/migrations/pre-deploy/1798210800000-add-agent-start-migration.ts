// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { MigrationInterface, QueryRunner } from 'typeorm'

export class AddAgentStart1798210800000 implements MigrationInterface {
  name = 'AddAgentStart1798210800000'

  public async up(queryRunner: QueryRunner): Promise<void> {
    await queryRunner.query(`CREATE TABLE agent_start (
      id uuid PRIMARY KEY,
      org_id uuid NOT NULL REFERENCES organization(id) ON DELETE CASCADE,
      user_id varchar NOT NULL,
      task text NOT NULL,
      agent text NOT NULL,
      phase text NOT NULL DEFAULT 'box',
      error text,
      box_name varchar NOT NULL,
      box_id varchar,
      agent_id text,
      worker uuid NOT NULL,
      seen_at timestamptz NOT NULL DEFAULT now(),
      created_at timestamptz NOT NULL DEFAULT now())`)
    await queryRunner.query('ALTER TABLE console_agent ADD COLUMN account text, ADD COLUMN repository text')
  }

  public async down(queryRunner: QueryRunner): Promise<void> {
    await queryRunner.query('ALTER TABLE console_agent DROP COLUMN account, DROP COLUMN repository')
    await queryRunner.query('DROP TABLE agent_start')
  }
}
