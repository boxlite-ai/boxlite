/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { MigrationInterface, QueryRunner } from 'typeorm'

export class AgentConsole1798000000000 implements MigrationInterface {
  async up(db: QueryRunner) {
    await db.query(`CREATE TABLE console_agent (
      org_id uuid NOT NULL, box_id varchar NOT NULL REFERENCES box(id) ON DELETE CASCADE,
      agent_id text NOT NULL, provider text NOT NULL, created_by text NOT NULL,
      title text, turn_id text, updated_at timestamptz NOT NULL DEFAULT now(),
      PRIMARY KEY (org_id, box_id, agent_id))`)
    await db.query('CREATE INDEX console_agent_recent ON console_agent(org_id, updated_at DESC)')
  }
  async down(db: QueryRunner) {
    await db.query('DROP TABLE console_agent')
  }
}
