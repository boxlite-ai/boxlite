import { DataSource } from 'typeorm'

// The permission enums live in public. Call only in an isolated test database.
export async function createProxyPrerequisites(db: DataSource) {
  await db.query(`
    CREATE TYPE api_key_permissions_enum AS ENUM ('write:boxes');
    CREATE TYPE organization_role_permissions_enum AS ENUM ('write:boxes');
    CREATE TABLE api_key (permissions api_key_permissions_enum[]);
    CREATE TABLE organization_role (permissions organization_role_permissions_enum[]);
    CREATE TABLE organization (id uuid PRIMARY KEY);
    CREATE TABLE job (type varchar, "resourceType" varchar, "completedAt" timestamptz, payload varchar);
    CREATE TABLE checkpoint ("organizationId" uuid, environment jsonb);
    CREATE TABLE box (id varchar PRIMARY KEY, "organizationId" uuid NOT NULL);
  `)
}
