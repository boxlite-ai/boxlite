// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { MigrationInterface, QueryRunner } from 'typeorm'

const BEFORE = ['chatgpt', 'openai']
const ADDED = [
  'openrouter',
  'anthropic',
  'ollama',
  'opencode-go',
  'grok',
  'muse',
  'aster',
  'foundry',
  'bedrock',
  'openai-compatible',
  'anthropic-compatible',
]
const allow = (providers: string[]) =>
  `ALTER TABLE agent_account ADD CONSTRAINT agent_account_provider_check
   CHECK (provider IN (${providers.map((provider) => `'${provider}'`).join(', ')}))`

/** The accounts that are a key for another provider than OpenAI, and the Boxes a person signs in to a plan in. */
export class AddAgentAccountTypes1798416000000 implements MigrationInterface {
  name = 'AddAgentAccountTypes1798416000000'

  public async up(queryRunner: QueryRunner): Promise<void> {
    await queryRunner.query("SET LOCAL lock_timeout = '5s'")
    await queryRunner.query('ALTER TABLE agent_account DROP CONSTRAINT agent_account_provider_check')
    await queryRunner.query(allow([...BEFORE, ...ADDED]))
    await queryRunner.query(`CREATE TABLE agent_terminal (
      box_id varchar PRIMARY KEY REFERENCES box(id) ON DELETE CASCADE,
      org_id uuid NOT NULL REFERENCES organization(id) ON DELETE CASCADE,
      user_id varchar NOT NULL,
      program text NOT NULL,
      created_at timestamptz NOT NULL DEFAULT now())`)
    await queryRunner.query('CREATE INDEX agent_terminal_org_idx ON agent_terminal (org_id)')
    await queryRunner.query('SET LOCAL lock_timeout = DEFAULT')
  }

  public async down(queryRunner: QueryRunner): Promise<void> {
    await queryRunner.query("SET LOCAL lock_timeout = '5s'")
    await queryRunner.query(`DO $$
      BEGIN
        LOCK TABLE agent_terminal IN ACCESS EXCLUSIVE MODE;
        -- The row of a deleted Box stays for a day.
        IF EXISTS (SELECT 1 FROM agent_terminal t JOIN box b ON b.id = t.box_id WHERE b.state <> 'destroyed') THEN
          RAISE EXCEPTION 'Delete the Boxes in agent_terminal first: without their marks they would count as ordinary Boxes';
        END IF;
        DROP TABLE agent_terminal;
      END $$`)
    await queryRunner.query('ALTER TABLE agent_account DROP CONSTRAINT agent_account_provider_check')
    // Keeps the accounts that people connected meanwhile. An earlier API cannot decrypt them.
    await queryRunner.query(`${allow(BEFORE)} NOT VALID`)
    await queryRunner.query('SET LOCAL lock_timeout = DEFAULT')
  }
}
