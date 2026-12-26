// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { MigrationInterface, QueryRunner } from 'typeorm'

/** Agent accounts, the keys with which agent Boxes use them, and agent starts. */
export class AddAgentAccountsAndStarts1798210800000 implements MigrationInterface {
  name = 'AddAgentAccountsAndStarts1798210800000'

  public async up(queryRunner: QueryRunner): Promise<void> {
    await queryRunner.query(`CREATE TABLE agent_account (
      id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
      org_id uuid NOT NULL REFERENCES organization(id) ON DELETE CASCADE,
      user_id varchar NOT NULL,
      provider text NOT NULL CHECK (provider IN ('chatgpt', 'openai')),
      credential text NOT NULL,
      status text NOT NULL CHECK (status IN ('connected', 'expired')),
      connected_at timestamptz NOT NULL DEFAULT now(),
      renew_at timestamptz,
      expires_at timestamptz,
      UNIQUE (org_id, user_id, provider))`)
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
    await queryRunner.query(`CREATE TABLE agent_model_key (
      box_id varchar PRIMARY KEY REFERENCES box(id) ON DELETE CASCADE,
      key_hash text NOT NULL UNIQUE,
      account_id uuid NOT NULL REFERENCES agent_account(id) ON DELETE CASCADE,
      issued_at timestamptz NOT NULL DEFAULT now())`)
    await queryRunner.query('CREATE INDEX agent_model_key_account_idx ON agent_model_key (account_id)')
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
    await queryRunner.query('ALTER TABLE console_agent ADD COLUMN account_provider text, ADD COLUMN repository text')
  }

  public async down(queryRunner: QueryRunner): Promise<void> {
    await queryRunner.query('ALTER TABLE console_agent DROP COLUMN account_provider, DROP COLUMN repository')
    await queryRunner.query('DROP TABLE agent_start')
    await queryRunner.query('DROP TABLE agent_model_key')
    await queryRunner.query('DROP TABLE agent_account_host')
    await queryRunner.query('DROP TABLE agent_account_attempt')
    await queryRunner.query('DROP TABLE agent_account')
  }
}
