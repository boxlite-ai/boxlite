import type { DataSource } from 'typeorm'
import { IndexBoxOrganizationForProxy1795000000000 } from '../../migrations/pre-deploy/1795000000000-index-box-organization-for-proxy-migration'
import { AddOutboundProxyRegistry1795000001000 } from '../../migrations/pre-deploy/1795000001000-add-outbound-proxy-registry-migration'
import { ExtendOutboundProxyRuntimeState1795153000000 } from '../../migrations/pre-deploy/1795153000000-extend-outbound-proxy-runtime-state-migration'
import { AddProxyReferenceIntent1797379200000 } from '../../migrations/pre-deploy/1797379200000-add-proxy-reference-intent-migration'
// TypeORM synchronize creates entities only. Install the production foreign
// keys on Box and registration revisions for lifecycle tests.
export async function createProxySchema(db: DataSource) {
  await db.query('CREATE TABLE organization (id uuid PRIMARY KEY)')
  const q = db.createQueryRunner()
  try {
    await new IndexBoxOrganizationForProxy1795000000000().up(q)
    await new AddOutboundProxyRegistry1795000001000().up(q)
    await new ExtendOutboundProxyRuntimeState1795153000000().up(q)
    await new AddProxyReferenceIntent1797379200000().up(q)
  } finally {
    await q.release()
  }
}
