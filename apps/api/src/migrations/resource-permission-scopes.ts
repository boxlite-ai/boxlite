import { QueryRunner } from 'typeorm'

const SCOPE_ENUMS = [
  { type: 'api_key_permissions_enum', table: 'api_key' },
  { type: 'organization_role_permissions_enum', table: 'organization_role' },
] as const

type ResourceScope = 'write:secrets' | 'read:secrets' | 'read:proxies' | 'write:proxies'

export async function addResourceScope(queryRunner: QueryRunner, scope: ResourceScope) {
  for (const { type } of SCOPE_ENUMS) {
    await queryRunner.query(`ALTER TYPE "public"."${type}" ADD VALUE IF NOT EXISTS '${scope}'`)
  }
}

export async function removeResourceScope(queryRunner: QueryRunner, scope: ResourceScope) {
  for (const { type, table } of SCOPE_ENUMS) {
    await queryRunner.query(
      `UPDATE "${table}" SET permissions=array_remove(permissions, $1::"public"."${type}") WHERE $1::"public"."${type}"=ANY(permissions)`,
      [scope],
    )
    // Preserve unrelated labels and their order even on databases upgraded out of sequence.
    const [{ labels }] = await queryRunner.query(
      `SELECT string_agg(quote_literal(enumlabel), ', ' ORDER BY enumsortorder) AS labels
       FROM pg_enum WHERE enumtypid = $1::regtype AND enumlabel <> $2`,
      ['public.' + type, scope],
    )
    await queryRunner.query(`ALTER TYPE "public"."${type}" RENAME TO "${type}_old"`)
    await queryRunner.query(`CREATE TYPE "public"."${type}" AS ENUM(${labels})`)
    await queryRunner.query(
      `ALTER TABLE "${table}" ALTER COLUMN permissions TYPE "public"."${type}"[] USING permissions::text[]::"public"."${type}"[]`,
    )
    await queryRunner.query(`DROP TYPE "public"."${type}_old"`)
  }
}
