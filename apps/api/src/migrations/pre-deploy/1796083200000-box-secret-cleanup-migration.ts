import { MigrationInterface, QueryRunner } from 'typeorm'

export class BoxSecretCleanup1796083200000 implements MigrationInterface {
  async up(runner: QueryRunner): Promise<void> {
    await runner.query(`CREATE TABLE box_secret_cleanup (
      organization_id uuid NOT NULL,
      box_id varchar(64) NOT NULL,
      creating boolean NOT NULL DEFAULT false,
      available_at timestamptz NOT NULL DEFAULT now(),
      attempts integer NOT NULL DEFAULT 0,
      PRIMARY KEY (organization_id, box_id)
    )`)
    await runner.query(`CREATE TABLE box_secret_owner_scan (
      singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
      organization_id uuid, box_id varchar(64), complete boolean NOT NULL DEFAULT false
    )`)
    await runner.query('INSERT INTO box_secret_owner_scan DEFAULT VALUES')
    await runner.query('CREATE INDEX box_secret_cleanup_due ON box_secret_cleanup (available_at)')
    await runner.query(`CREATE FUNCTION enqueue_box_secret_cleanup() RETURNS trigger LANGUAGE plpgsql AS $$
      BEGIN
        INSERT INTO box_secret_cleanup (organization_id, box_id) VALUES (OLD."organizationId", OLD.id)
        ON CONFLICT DO NOTHING;
        RETURN NULL;
      END $$`)
    await runner.query(`CREATE TRIGGER retire_destroyed_box_secrets AFTER UPDATE OF state ON box
      FOR EACH ROW WHEN (NEW.state = 'destroyed' AND OLD.state IS DISTINCT FROM NEW.state
        AND OLD.secrets @? '$[*].secretId')
      EXECUTE FUNCTION enqueue_box_secret_cleanup()`)
    await runner.query(`CREATE TRIGGER retire_deleted_box_secrets AFTER DELETE ON box
      FOR EACH ROW WHEN (OLD.secrets @? '$[*].secretId')
      EXECUTE FUNCTION enqueue_box_secret_cleanup()`)
    await runner.query(`INSERT INTO box_secret_cleanup (organization_id, box_id)
      SELECT "organizationId", id FROM box WHERE state = 'destroyed' AND secrets @? '$[*].secretId'
      ON CONFLICT DO NOTHING`)
  }

  async down(runner: QueryRunner): Promise<void> {
    await runner.query('DROP TRIGGER retire_deleted_box_secrets ON box')
    await runner.query('DROP TRIGGER retire_destroyed_box_secrets ON box')
    await runner.query('DROP FUNCTION enqueue_box_secret_cleanup()')
    await runner.query('DROP TABLE box_secret_cleanup, box_secret_owner_scan')
  }
}
