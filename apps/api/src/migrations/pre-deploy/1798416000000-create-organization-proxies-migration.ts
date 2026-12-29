import { MigrationInterface, QueryRunner } from 'typeorm'
import { addResourceScope, removeResourceScope } from '../resource-permission-scopes'

export class CreateOrganizationProxies1798416000000 implements MigrationInterface {
  async up(runner: QueryRunner): Promise<void> {
    if (!runner.isTransactionActive) throw new Error('Create organization proxies in a transaction')
    const [preview] = await runner.query(`
      SELECT 1 WHERE EXISTS (
        SELECT 1 FROM migrations WHERE "timestamp" IN
          (1795000000000, 1795000000500, 1795000001000, 1795000002000, 1795153000000, 1797379200000, 1797379200001)
      ) OR to_regclass('box_organization_id_proxy_idx') IS NOT NULL
        OR to_regclass('outbound_proxy_reference') IS NOT NULL
        OR to_regclass('outbound_proxy_revision') IS NOT NULL
        OR to_regclass('outbound_proxy_key_selector') IS NOT NULL
        OR to_regclass('outbound_proxy_key') IS NOT NULL
        OR to_regclass('outbound_proxy_registration') IS NOT NULL
        OR EXISTS (SELECT 1 FROM checkpoint WHERE environment ? 'outboundProxy')
        OR EXISTS (SELECT 1 FROM pg_enum
          WHERE enumtypid IN ('public.api_key_permissions_enum'::regtype, 'public.organization_role_permissions_enum'::regtype)
            AND enumlabel IN ('read:proxies', 'write:proxies', 'delete:proxies'))
    `)
    if (preview) throw new Error('Back up and inspect existing outbound proxy state before migrating')

    await runner.query(`
      CREATE TABLE outbound_proxy_key (
        id text PRIMARY KEY,
        active boolean NOT NULL DEFAULT false,
        retired boolean NOT NULL DEFAULT false,
        CHECK (NOT (active AND retired))
      );
      CREATE UNIQUE INDEX outbound_proxy_active_writer ON outbound_proxy_key (active) WHERE active;
      CREATE TABLE outbound_proxy_registration (
        organization_id uuid NOT NULL REFERENCES organization(id) ON DELETE CASCADE,
        id uuid NOT NULL,
        name text NOT NULL,
        url text NOT NULL,
        envelope jsonb,
        key_id text GENERATED ALWAYS AS (envelope->>'keyId') STORED REFERENCES outbound_proxy_key,
        CHECK (envelope IS NULL OR key_id IS NOT NULL),
        PRIMARY KEY (organization_id, id),
        CONSTRAINT outbound_proxy_org_name_unique UNIQUE (organization_id, name)
      );
      ALTER TABLE box
        ADD COLUMN "outboundProxyId" uuid,
        ADD COLUMN "outboundProxyUdp" boolean NOT NULL DEFAULT false,
        ADD CONSTRAINT box_proxy_udp_binding CHECK (NOT "outboundProxyUdp" OR "outboundProxyId" IS NOT NULL),
        ADD CONSTRAINT box_proxy_owner_fk FOREIGN KEY ("organizationId", "outboundProxyId")
          REFERENCES outbound_proxy_registration (organization_id, id) ON DELETE RESTRICT;
    `)
    await addResourceScope(runner, 'read:proxies')
    await addResourceScope(runner, 'write:proxies')
  }

  async down(runner: QueryRunner): Promise<void> {
    if (!runner.isTransactionActive) throw new Error('Revert organization proxies in a transaction')
    await runner.query(`
      LOCK TABLE box, outbound_proxy_registration, outbound_proxy_key, checkpoint, api_key, organization_role
        IN ACCESS EXCLUSIVE MODE
    `)
    const [retained] = await runner.query(`
      SELECT 1 WHERE EXISTS (SELECT 1 FROM outbound_proxy_registration)
        OR EXISTS (SELECT 1 FROM outbound_proxy_key)
        OR EXISTS (SELECT 1 FROM box WHERE "outboundProxyId" IS NOT NULL)
        OR EXISTS (SELECT 1 FROM checkpoint WHERE environment ? 'outboundProxy')
        OR EXISTS (SELECT 1 FROM api_key WHERE permissions::text[] && ARRAY['read:proxies','write:proxies'])
        OR EXISTS (SELECT 1 FROM organization_role WHERE permissions::text[] && ARRAY['read:proxies','write:proxies'])
    `)
    if (retained) throw new Error('Cannot revert retained outbound proxy state or grants')
    await removeResourceScope(runner, 'write:proxies')
    await removeResourceScope(runner, 'read:proxies')
    await runner.query(`
      ALTER TABLE box DROP COLUMN "outboundProxyUdp", DROP COLUMN "outboundProxyId";
      DROP TABLE outbound_proxy_registration, outbound_proxy_key;
    `)
  }
}
