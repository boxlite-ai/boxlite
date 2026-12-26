// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { MigrationInterface, QueryRunner } from 'typeorm'

export class AddAgentModelKey1798207200000 implements MigrationInterface {
  name = 'AddAgentModelKey1798207200000'

  public async up(queryRunner: QueryRunner): Promise<void> {
    await queryRunner.query(`CREATE TABLE agent_model_key (
      box_id varchar PRIMARY KEY REFERENCES box(id) ON DELETE CASCADE,
      key_hash text NOT NULL UNIQUE,
      provider text NOT NULL)`)
  }

  public async down(queryRunner: QueryRunner): Promise<void> {
    await queryRunner.query('DROP TABLE agent_model_key')
  }
}
