import { QueryRunner } from 'typeorm'

// Freeze the old order so rollback does not depend on future application enums.
const SCOPES_BEFORE = [
  'write:registries',
  'delete:registries',
  'write:templates',
  'delete:templates',
  'write:boxes',
  'delete:boxes',
  'read:volumes',
  'write:volumes',
  'delete:volumes',
  'write:regions',
  'delete:regions',
  'read:runners',
  'write:runners',
  'delete:runners',
  'read:audit_logs',
  'read:images',
  'delete:images',
  'read:registries',
  'write:images',
  'read:members',
  'write:members',
  'read:apps',
  'write:apps',
  'delete:apps',
] as const

const SCOPE_ENUMS = [
  { type: 'api_key_permissions_enum', table: 'api_key' },
  { type: 'organization_role_permissions_enum', table: 'organization_role' },
] as const

const quoted = (scopes: readonly string[]) => scopes.map((scope) => `'${scope}'`).join(', ')

type SecretScope = 'write:secrets' | 'read:secrets'

export async function addSecretScope(queryRunner: QueryRunner, scope: SecretScope) {
  for (const { type } of SCOPE_ENUMS) {
    await queryRunner.query(`ALTER TYPE "public"."${type}" ADD VALUE IF NOT EXISTS '${scope}'`)
  }
}

export async function removeSecretScope(queryRunner: QueryRunner, scope: SecretScope) {
  const before = scope === 'write:secrets' ? SCOPES_BEFORE : [...SCOPES_BEFORE, 'write:secrets']
  for (const { type, table } of SCOPE_ENUMS) {
    await queryRunner.query(
      `UPDATE "${table}" SET permissions=array_remove(permissions, $1::"public"."${type}") WHERE $1::"public"."${type}"=ANY(permissions)`,
      [scope],
    )
    await queryRunner.query(`ALTER TYPE "public"."${type}" RENAME TO "${type}_old"`)
    await queryRunner.query(`CREATE TYPE "public"."${type}" AS ENUM(${quoted(before)})`)
    await queryRunner.query(
      `ALTER TABLE "${table}" ALTER COLUMN permissions TYPE "public"."${type}"[] USING permissions::text[]::"public"."${type}"[]`,
    )
    await queryRunner.query(`DROP TYPE "public"."${type}_old"`)
  }
}
