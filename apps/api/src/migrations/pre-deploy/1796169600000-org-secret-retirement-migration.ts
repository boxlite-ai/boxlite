import { MigrationInterface, QueryRunner } from 'typeorm'

export class OrgSecretRetirement1796169600000 implements MigrationInterface {
  async up(runner: QueryRunner): Promise<void> {
    await runner.query(`CREATE TABLE org_secret_retirement (
      organization_id uuid NOT NULL, secret_id uuid NOT NULL,
      retry_at timestamptz DEFAULT now(),
      PRIMARY KEY (organization_id, secret_id)
    )`)
    await runner.query(
      'CREATE INDEX org_secret_retirement_due ON org_secret_retirement (retry_at) WHERE retry_at IS NOT NULL',
    )
    // Also protects Box writes from API replicas that predate the delete endpoint.
    await runner.query(`CREATE FUNCTION guard_retired_org_secret() RETURNS trigger LANGUAGE plpgsql AS $$
      DECLARE sid text;
      BEGIN
        FOR sid IN
          SELECT DISTINCT lower(entry->>'secretId') FROM jsonb_array_elements(NEW.secrets) entry
          WHERE entry->>'secretId' IS NOT NULL ORDER BY 1
        LOOP
          IF NOT pg_try_advisory_xact_lock_shared(hashtext(NEW."organizationId"::text), hashtext(sid)) THEN
            RAISE EXCEPTION 'Secret deletion in progress' USING ERRCODE='BS001';
          END IF;
          IF current_setting('transaction_isolation') IN ('repeatable read','serializable') THEN
            -- A fixed snapshot can hide a committed deletion. The primary key still sees it.
            -- Probe keys in order and discard each new row in this same transaction.
            BEGIN
              INSERT INTO org_secret_retirement (organization_id, secret_id) VALUES (NEW."organizationId", sid::uuid);
            EXCEPTION WHEN unique_violation THEN
              RAISE EXCEPTION 'Secret has been retired' USING ERRCODE='BS001';
            END;
            DELETE FROM org_secret_retirement WHERE organization_id=NEW."organizationId" AND secret_id=sid::uuid;
          ELSIF EXISTS (SELECT FROM org_secret_retirement WHERE organization_id=NEW."organizationId" AND secret_id=sid::uuid) THEN
            RAISE EXCEPTION 'Secret has been retired' USING ERRCODE='BS001';
          END IF;
        END LOOP;
        RETURN NEW;
      END $$`)
    await runner.query(`CREATE TRIGGER guard_box_secret_bindings BEFORE INSERT OR UPDATE OF secrets ON box
      FOR EACH ROW WHEN (NEW.secrets @? '$[*].secretId') EXECUTE FUNCTION guard_retired_org_secret()`)
  }

  async down(runner: QueryRunner): Promise<void> {
    await runner.query('DROP TRIGGER guard_box_secret_bindings ON box')
    await runner.query('DROP FUNCTION guard_retired_org_secret()')
    await runner.query('DROP TABLE org_secret_retirement')
  }
}
