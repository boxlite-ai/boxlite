import { MigrationInterface, QueryRunner } from 'typeorm'

// Preview installations already recorded the runtime-reference migration.
// Keep intent on the pin so a lost reply cannot orphan its credential revision.
export class AddProxyReferenceIntent1797379200000 implements MigrationInterface {
  async up(runner: QueryRunner): Promise<void> {
    await runner.query(`
      ALTER TABLE outbound_proxy_reference
        ADD COLUMN udp text NOT NULL DEFAULT 'blocked' CHECK (udp IN ('blocked', 'proxy')),
        ADD COLUMN intent jsonb,
        ADD COLUMN retry_at timestamptz,
        ADD CONSTRAINT outbound_proxy_pending_intent_check CHECK (
          (intent IS NULL AND retry_at IS NULL) OR
          (kind = 'committed' AND retry_at IS NULL AND intent IS NOT NULL
            AND jsonb_typeof(intent) = 'object' AND intent ? 'key'
            AND coalesce(intent->>'phase', '') IN ('running', 'stopped')) OR
          (kind = 'pending' AND purpose <> 'legacy' AND intent IS NOT NULL
            AND jsonb_typeof(intent) = 'object' AND retry_at IS NOT NULL)
        );
      CREATE INDEX outbound_proxy_retry_idx ON outbound_proxy_reference (retry_at, box_id)
        WHERE retry_at IS NOT NULL;
    `)
  }

  async down(runner: QueryRunner): Promise<void> {
    if (!runner.isTransactionActive) throw new Error('Revert proxy intents in a transaction')
    await runner.query(`
      LOCK TABLE outbound_proxy_reference IN ACCESS EXCLUSIVE MODE;
      DO $$
      BEGIN
        IF EXISTS (SELECT 1 FROM outbound_proxy_reference WHERE intent IS NOT NULL OR udp <> 'blocked') THEN
          RAISE EXCEPTION 'Cannot revert outstanding proxy work' USING ERRCODE = '55000';
        END IF;
      END $$;
      ALTER TABLE outbound_proxy_reference
        DROP COLUMN retry_at, DROP COLUMN intent, DROP COLUMN udp;
    `)
  }
}
