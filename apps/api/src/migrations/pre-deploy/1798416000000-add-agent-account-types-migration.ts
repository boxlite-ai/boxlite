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

/** The accounts that are a key for another provider than OpenAI. */
export class AddAgentAccountTypes1798416000000 implements MigrationInterface {
  name = 'AddAgentAccountTypes1798416000000'

  public async up(queryRunner: QueryRunner): Promise<void> {
    await queryRunner.query("SET LOCAL lock_timeout = '5s'")
    await queryRunner.query('ALTER TABLE agent_account DROP CONSTRAINT agent_account_provider_check')
    await queryRunner.query(allow([...BEFORE, ...ADDED]))
    await queryRunner.query('SET LOCAL lock_timeout = DEFAULT')
  }

  public async down(queryRunner: QueryRunner): Promise<void> {
    await queryRunner.query("SET LOCAL lock_timeout = '5s'")
    await queryRunner.query('ALTER TABLE agent_account DROP CONSTRAINT agent_account_provider_check')
    // Keeps the accounts that people connected meanwhile. An earlier API cannot decrypt them.
    await queryRunner.query(`${allow(BEFORE)} NOT VALID`)
    await queryRunner.query('SET LOCAL lock_timeout = DEFAULT')
  }
}
