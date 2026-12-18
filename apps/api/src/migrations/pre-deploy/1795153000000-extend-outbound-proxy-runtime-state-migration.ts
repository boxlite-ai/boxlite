import { MigrationInterface, QueryRunner } from 'typeorm'

export class ExtendOutboundProxyRuntimeState1795153000000 implements MigrationInterface {
  name = 'ExtendOutboundProxyRuntimeState1795153000000'

  async up(runner: QueryRunner): Promise<void> {
    await runner.query(`
      ALTER TABLE outbound_proxy_reference
        DROP CONSTRAINT outbound_proxy_reference_kind_check,
        ALTER COLUMN runtime_epoch DROP NOT NULL,
        ADD COLUMN purpose text NOT NULL DEFAULT 'legacy',
        ADD CONSTRAINT outbound_proxy_reference_kind_check
          CHECK (kind IN ('committed', 'pending', 'retained')),
        ADD CONSTRAINT outbound_proxy_reference_purpose_check
          CHECK (purpose IN ('legacy', 'bootstrap', 'update')),
        ADD CONSTRAINT outbound_proxy_reference_epoch_check
          CHECK (
            (runtime_epoch IS NOT NULL AND length(runtime_epoch) > 0)
            OR (runtime_epoch IS NULL AND kind = 'pending' AND purpose = 'bootstrap')
          );

      ALTER TABLE outbound_proxy_registration
        ADD COLUMN rollout_check_after timestamptz NOT NULL DEFAULT '-infinity';
      CREATE INDEX outbound_proxy_rollout_due_idx
        ON outbound_proxy_registration (rollout_check_after, organization_id, id)
        WHERE rollout_pending;
    `)
  }

  async down(runner: QueryRunner): Promise<void> {
    if (!runner.isTransactionActive) throw new Error('Revert proxy runtime references in a transaction')
    await runner.query(`
      LOCK TABLE outbound_proxy_reference, outbound_proxy_registration IN ACCESS EXCLUSIVE MODE;
      DO $$
      BEGIN
        IF EXISTS (SELECT 1 FROM outbound_proxy_reference WHERE purpose <> 'legacy' OR kind = 'retained')
          OR EXISTS (SELECT 1 FROM outbound_proxy_registration WHERE rollout_pending)
        THEN
          RAISE EXCEPTION 'Cannot revert live proxy runtime references' USING ERRCODE = '55000';
        END IF;
      END $$;
      ALTER TABLE outbound_proxy_reference
        ALTER COLUMN runtime_epoch SET NOT NULL,
        DROP CONSTRAINT outbound_proxy_reference_epoch_check,
        DROP CONSTRAINT outbound_proxy_reference_purpose_check,
        DROP CONSTRAINT outbound_proxy_reference_kind_check,
        DROP COLUMN purpose,
        ADD CONSTRAINT outbound_proxy_reference_kind_check
          CHECK (kind IN ('committed', 'pending'));

      DROP INDEX outbound_proxy_rollout_due_idx;
      ALTER TABLE outbound_proxy_registration DROP COLUMN rollout_check_after;
    `)
  }
}
