// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { MigrationInterface, QueryRunner } from 'typeorm'

export class AddAgentAccounts1798203600000 implements MigrationInterface {
  name = 'AddAgentAccounts1798203600000'

  public async up(queryRunner: QueryRunner): Promise<void> {
    await queryRunner.query(`CREATE TABLE agent_account (
      org_id uuid NOT NULL REFERENCES organization(id) ON DELETE CASCADE,
      user_id varchar NOT NULL,
      provider text NOT NULL CHECK (provider IN ('chatgpt', 'openai')),
      credential text NOT NULL,
      status text NOT NULL CHECK (status IN ('connected', 'expired')),
      connected_at timestamptz NOT NULL DEFAULT now(),
      renew_at timestamptz,
      expires_at timestamptz,
      PRIMARY KEY (org_id, user_id, provider))`)
    await queryRunner.query(`CREATE TABLE agent_account_attempt (
      state_hash text PRIMARY KEY,
      org_id uuid NOT NULL REFERENCES organization(id) ON DELETE CASCADE,
      user_id varchar NOT NULL,
      attempt text NOT NULL,
      expires_at timestamptz NOT NULL)`)
    await queryRunner.query('CREATE INDEX agent_account_attempt_expires_at ON agent_account_attempt (expires_at)')
    // One row, made here, so the ID stays the same for as long as this installation exists.
    await queryRunner.query('CREATE TABLE agent_account_host (id uuid PRIMARY KEY)')
    await queryRunner.query('INSERT INTO agent_account_host VALUES (gen_random_uuid())')
  }

  public async down(queryRunner: QueryRunner): Promise<void> {
    await queryRunner.query('DROP TABLE agent_account_host')
    await queryRunner.query('DROP TABLE agent_account_attempt')
    await queryRunner.query('DROP TABLE agent_account')
  }
}
