// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { MigrationInterface, QueryRunner } from 'typeorm'

/** Named keys are separate so earlier APIs cannot read or replace them by provider. */
export class AddAgentKeys1798502400000 implements MigrationInterface {
  name = 'AddAgentKeys1798502400000'

  async up(runner: QueryRunner): Promise<void> {
    await runner.query("SET LOCAL lock_timeout = '5s'")
    // An organization key has no user_id. A personal key goes away with the membership.
    await runner.query(`CREATE TABLE IF NOT EXISTS agent_key (
      id uuid PRIMARY KEY,
      org_id uuid NOT NULL REFERENCES organization(id) ON DELETE CASCADE,
      user_id varchar CHECK (user_id <> ''),
      label varchar(80) NOT NULL,
      provider text NOT NULL CHECK (provider <> 'chatgpt'),
      credential text NOT NULL,
      models text[] NOT NULL,
      allowed_models text[],
      is_default boolean NOT NULL,
      connected_at timestamptz NOT NULL DEFAULT now(),
      expired boolean NOT NULL DEFAULT false,
      FOREIGN KEY (org_id, user_id) REFERENCES organization_user("organizationId","userId") ON DELETE CASCADE)`)
    await runner.query(`CREATE UNIQUE INDEX IF NOT EXISTS agent_key_name ON agent_key
      (org_id, COALESCE(user_id,''), provider, label)`)
    await runner.query(`CREATE UNIQUE INDEX IF NOT EXISTS agent_key_default ON agent_key
      (org_id, COALESCE(user_id,''), provider) WHERE is_default`)
    await runner.query(`CREATE TABLE agent_key_grant (
      box_id varchar PRIMARY KEY REFERENCES box(id) ON DELETE CASCADE,
      org_id uuid NOT NULL,
      user_id varchar NOT NULL,
      key_hash text NOT NULL UNIQUE,
      agent text NOT NULL,
      model text NOT NULL,
      key_ids uuid[] NOT NULL,
      position integer NOT NULL DEFAULT 0 CHECK (position >= 0 AND position < cardinality(key_ids)),
      generation integer NOT NULL DEFAULT 0,
      quota_version integer NOT NULL DEFAULT 0,
      status text NOT NULL DEFAULT 'active' CHECK (status IN ('active','expired','quota')),
      usage jsonb,
      reported_at timestamptz,
      FOREIGN KEY (org_id, user_id) REFERENCES organization_user("organizationId","userId") ON DELETE CASCADE)`)
    await runner.query('CREATE INDEX agent_key_grant_actor ON agent_key_grant (org_id, user_id)')
    await runner.query('SET LOCAL lock_timeout = DEFAULT')
  }

  async down(runner: QueryRunner): Promise<void> {
    await runner.query("SET LOCAL lock_timeout = '5s'")
    // Keep encrypted keys for a later upgrade. Old APIs do not serve named grants.
    await runner.query(`DO $$ BEGIN
      LOCK TABLE agent_key_grant IN ACCESS EXCLUSIVE MODE;
      IF EXISTS (SELECT 1 FROM agent_key_grant) THEN
        RAISE EXCEPTION 'Drain named agent key grants before rollback';
      END IF;
      DROP TABLE agent_key_grant;
    END $$`)
    await runner.query('SET LOCAL lock_timeout = DEFAULT')
  }
}
