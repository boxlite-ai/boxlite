import type { DataSource, EntityManager } from 'typeorm'
import { Job } from '../entities/job.entity'
import { Box } from '../entities/box.entity'

// These suites use per-test schemas. Only the migration suite owns the
// database-wide permission enums. Keep the same ownership checks here.
export async function createProxySchema(db: DataSource) {
  await db.query(`
    CREATE TABLE organization (id uuid PRIMARY KEY);
    CREATE TABLE outbound_proxy_key (
      id text PRIMARY KEY, active boolean NOT NULL DEFAULT false,
      retired boolean NOT NULL DEFAULT false, CHECK (NOT (active AND retired))
    );
    CREATE UNIQUE INDEX outbound_proxy_active_writer ON outbound_proxy_key (active) WHERE active;
    CREATE TABLE outbound_proxy_registration (
      organization_id uuid NOT NULL REFERENCES organization(id) ON DELETE CASCADE,
      id uuid NOT NULL, name text NOT NULL, url text NOT NULL, envelope jsonb,
      key_id text GENERATED ALWAYS AS (envelope->>'keyId') STORED REFERENCES outbound_proxy_key,
      CHECK (envelope IS NULL OR key_id IS NOT NULL),
      PRIMARY KEY (organization_id, id), UNIQUE (organization_id, name)
    )
  `)
  if (!db.hasMetadata(Box)) {
    await db.query(
      'ALTER TABLE box ADD COLUMN "outboundProxyId" uuid, ADD COLUMN "outboundProxyUdp" boolean NOT NULL DEFAULT false',
    )
  }
  await db.query(`ALTER TABLE box
    ADD CONSTRAINT box_proxy_udp_binding CHECK (NOT "outboundProxyUdp" OR "outboundProxyId" IS NOT NULL),
    ADD CONSTRAINT box_proxy_owner_fk FOREIGN KEY ("organizationId", "outboundProxyId")
      REFERENCES outbound_proxy_registration (organization_id, id) ON DELETE RESTRICT`)
  if (!db.hasMetadata(Job)) {
    await db.query(`
      CREATE TABLE job (
        id uuid PRIMARY KEY DEFAULT gen_random_uuid(), version int NOT NULL, type varchar NOT NULL,
        status varchar NOT NULL, "runnerId" varchar NOT NULL, "resourceType" varchar NOT NULL,
        "resourceId" varchar NOT NULL, payload varchar, "resultMetadata" varchar,
        "directDispatching" boolean NOT NULL DEFAULT false,
        "createdAt" timestamptz DEFAULT now(), "updatedAt" timestamptz DEFAULT now(),
        "startedAt" timestamptz, "completedAt" timestamptz
      );
      CREATE UNIQUE INDEX "IDX_UNIQUE_INCOMPLETE_JOB" ON job ("resourceType","resourceId","runnerId")
        WHERE "completedAt" IS NULL
    `)
  }
}

export async function seedProxyJob(
  tx: EntityManager,
  boxId: string,
  registration: string,
  key: { attempt: string; organization: string; runner: string; udp: string },
  phase: 'running' | 'stopped',
) {
  await tx.query(
    "INSERT INTO outbound_proxy_registration(organization_id,id,name,url) VALUES($1,$2,$3,'https://proxy.example.org')",
    [key.organization, registration, boxId],
  )
  await tx.query('UPDATE box SET "outboundProxyId"=$1,"outboundProxyUdp"=$2 WHERE id=$3', [
    registration,
    key.udp === 'proxy',
    boxId,
  ])
  await tx.query(
    `INSERT INTO job(id,version,type,status,"runnerId","resourceType","resourceId",payload,"resultMetadata","completedAt")
     VALUES($1,1,'OUTBOUND_PROXY','COMPLETED',$2,'BOX',$3,$4,$5,now())`,
    [key.attempt, key.runner, boxId, { pin: registration, purpose: 'update', udp: key.udp }, { phase, key }],
  )
}

export async function readProxyOwner(db: DataSource, boxId: string) {
  const [row] = await db.query(
    `SELECT j."runnerId" AS runner_id,b."outboundProxyId" AS registration_id,
    CASE WHEN b."outboundProxyUdp" THEN 'proxy' ELSE 'blocked' END AS udp,j."resultMetadata"::jsonb AS intent
    FROM job j JOIN box b ON b.id=j."resourceId" WHERE b.id=$1 AND j."resourceType"='BOX' AND j.type='OUTBOUND_PROXY' AND j."completedAt" IS NOT NULL`,
    [boxId],
  )
  return row
}
