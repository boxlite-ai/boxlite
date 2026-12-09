import type { MigrationInterface, QueryRunner } from 'typeorm'

const tables = ['api_key', 'organization_role'] as const
const retired = ['write:regions', 'delete:regions', 'read:runners', 'write:runners', 'delete:runners']

export class RetireRegionRunnerScopes1796601600000 implements MigrationInterface {
  async up(queryRunner: QueryRunner): Promise<void> {
    for (const table of tables) {
      const type = `"${table}_permissions_enum"`
      const oldType = `"${table}_permissions_enum_old"`
      await queryRunner.query(`ALTER TYPE public.${type} RENAME TO ${oldType}`)
      // Preserve unrelated labels and their ordering, including deployment-specific additions.
      const [{ labels }] = await queryRunner.query(
        `SELECT string_agg(quote_literal(enumlabel), ', ' ORDER BY enumsortorder) AS labels
         FROM pg_enum WHERE enumtypid = $1::regtype AND enumlabel::text <> ALL($2::text[])`,
        [`public.${oldType}`, retired],
      )
      await queryRunner.query(`CREATE TYPE public.${type} AS ENUM (${labels})`)
      const remaining = retired.reduce((array, scope) => `array_remove(${array}, '${scope}')`, 'permissions::text[]')
      await queryRunner.query(
        `ALTER TABLE public."${table}" ALTER COLUMN permissions TYPE public.${type}[] USING (${remaining})::public.${type}[]`,
      )
      await queryRunner.query(`DROP TYPE public.${oldType}`)
    }
  }

  async down(queryRunner: QueryRunner): Promise<void> {
    // Re-enable the schema labels without regranting privileges to any principal.
    for (const table of tables) {
      for (const scope of retired) {
        await queryRunner.query(
          `ALTER TYPE public."${table}_permissions_enum" ADD VALUE '${scope}' BEFORE 'read:audit_logs'`,
        )
      }
    }
  }
}
