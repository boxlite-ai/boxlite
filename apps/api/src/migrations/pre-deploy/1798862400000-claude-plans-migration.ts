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
      ADD COLUMN usage_checked_at timestamptz,
      ADD COLUMN auto_renew boolean NOT NULL DEFAULT false,
      ADD COLUMN limited_until timestamptz,
      ADD COLUMN limited_window text,
      ADD COLUMN limit_revision integer NOT NULL DEFAULT 0,
      ADD CONSTRAINT agent_key_scope CHECK (CASE WHEN provider='claude-plan'
        THEN (org_id IS NULL) <> (user_id IS NULL) ELSE org_id IS NOT NULL END),
      ADD CONSTRAINT agent_key_user FOREIGN KEY(user_id) REFERENCES "user"(id) ON DELETE CASCADE`)
    await runner.query('CREATE UNIQUE INDEX agent_plan_label ON agent_key(user_id,label) WHERE org_id IS NULL')
    await runner.query(`CREATE INDEX agent_plan_poll ON agent_key(usage_checked_at NULLS FIRST)
      WHERE provider='claude-plan' AND auto_renew AND NOT expired`)
    await runner.query(`ALTER TABLE agent_key_grant
      ADD COLUMN fallback_hash text UNIQUE,
      ADD COLUMN fallback_agent text CHECK (fallback_agent IN ('codex','opencode')),
      ADD COLUMN fallback_model text,
      ADD COLUMN fallback_connected_at timestamptz,
      ADD COLUMN fallback_key uuid REFERENCES agent_key(id) ON DELETE CASCADE,
      ADD COLUMN fallback_account uuid REFERENCES agent_account(id) ON DELETE CASCADE,
      ADD COLUMN switched_at timestamptz,
      ADD CONSTRAINT one_fallback CHECK (CASE WHEN fallback_hash IS NULL
        THEN fallback_agent IS NULL AND fallback_model IS NULL AND fallback_key IS NULL
          AND fallback_account IS NULL AND switched_at IS NULL
        ELSE agent='claude' AND fallback_agent IS NOT NULL AND fallback_model IS NOT NULL AND fallback_connected_at IS NOT NULL
          AND num_nonnulls(fallback_key,fallback_account)=1 END)`)
    await runner.query(`CREATE TABLE agent_claude_policy (
      org_id uuid PRIMARY KEY REFERENCES organization(id) ON DELETE CASCADE,
      personal_only boolean NOT NULL DEFAULT false,
      automatic_fallback boolean NOT NULL DEFAULT true)`)
  }

  async down(runner: QueryRunner) {
    const [plan] = await runner.query("SELECT 1 FROM agent_key WHERE provider='claude-plan' LIMIT 1")
    if (plan) throw new Error('Disconnect Claude subscriptions before reverting this migration.')
    await runner.query('DROP TABLE agent_claude_policy')
    await runner.query(`ALTER TABLE agent_key_grant DROP CONSTRAINT one_fallback, DROP COLUMN fallback_hash,
      DROP COLUMN fallback_agent, DROP COLUMN fallback_model, DROP COLUMN fallback_key,
      DROP COLUMN fallback_account, DROP COLUMN fallback_connected_at, DROP COLUMN switched_at`)
    await runner.query('DROP INDEX agent_plan_poll')
    await runner.query('DROP INDEX agent_plan_label')
    await runner.query(`ALTER TABLE agent_key ALTER COLUMN org_id SET NOT NULL, DROP COLUMN expires_at,
      DROP COLUMN plan_order, DROP COLUMN plan_usage, DROP COLUMN usage_at, DROP COLUMN usage_checked_at, DROP COLUMN auto_renew,
      DROP COLUMN limited_until, DROP COLUMN limited_window, DROP COLUMN limit_revision,
      DROP CONSTRAINT agent_key_scope, DROP CONSTRAINT agent_key_user`)
  }
}
