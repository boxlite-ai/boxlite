// Copyright 2027 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { MigrationInterface, QueryRunner } from 'typeorm'

export class ClaudePlans1798862400000 implements MigrationInterface {
  name = 'ClaudePlans1798862400000'

  async up(runner: QueryRunner) {
    await runner.query("SET LOCAL lock_timeout = '5s'")
    // A personal plan follows its user. Ordinary keys still belong to one organization and membership.
    await runner.query(`ALTER TABLE agent_key
      ALTER COLUMN org_id DROP NOT NULL,
      ADD COLUMN expires_at timestamptz,
      ADD COLUMN plan_order integer,
      ADD COLUMN plan_usage jsonb,
      ADD COLUMN usage_at timestamptz,
      ADD COLUMN limited_until timestamptz,
      ADD COLUMN limited_window text,
      ADD COLUMN limit_revision integer NOT NULL DEFAULT 0,
      ADD CONSTRAINT agent_key_scope CHECK (CASE WHEN provider='claude-plan'
        THEN (org_id IS NULL) <> (user_id IS NULL) ELSE org_id IS NOT NULL END),
      ADD CONSTRAINT agent_key_user FOREIGN KEY(user_id) REFERENCES "user"(id) ON DELETE CASCADE`)
    await runner.query('CREATE UNIQUE INDEX agent_plan_label ON agent_key(user_id,label) WHERE org_id IS NULL')
    await runner.query(`CREATE TABLE agent_claude_policy (
      org_id uuid PRIMARY KEY REFERENCES organization(id) ON DELETE CASCADE,
      personal_only boolean NOT NULL DEFAULT false,
      automatic_fallback boolean NOT NULL DEFAULT true)`)
  }

  async down(runner: QueryRunner) {
    const [plan] = await runner.query("SELECT 1 FROM agent_key WHERE provider='claude-plan' LIMIT 1")
    if (plan) throw new Error('Disconnect Claude subscriptions before reverting this migration.')
    await runner.query('DROP TABLE agent_claude_policy')
    await runner.query('DROP INDEX agent_plan_label')
    await runner.query(`ALTER TABLE agent_key ALTER COLUMN org_id SET NOT NULL, DROP COLUMN expires_at,
      DROP COLUMN plan_order, DROP COLUMN plan_usage, DROP COLUMN usage_at,
      DROP COLUMN limited_until, DROP COLUMN limited_window, DROP COLUMN limit_revision,
      DROP CONSTRAINT agent_key_scope, DROP CONSTRAINT agent_key_user`)
  }
}
