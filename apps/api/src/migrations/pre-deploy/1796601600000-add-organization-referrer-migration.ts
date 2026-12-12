import { MigrationInterface, QueryRunner } from 'typeorm'

const INDEX_NAME = 'organization_referred_by_organization_idx'

export class AddOrganizationReferrer1796601600000 implements MigrationInterface {
  // Commit the column addition before the index scan so readers and writers can proceed.
  transaction = false

  async up(runner: QueryRunner): Promise<void> {
    await runner.query('ALTER TABLE "organization" ADD COLUMN IF NOT EXISTS "referredByOrganizationId" uuid')

    const [existing] = await runner.query(
      `SELECT indisvalid,
        indrelid = 'organization'::regclass AND NOT indisunique AND indnatts = 1
          AND pg_get_indexdef(indexrelid, 1, true) = '"referredByOrganizationId"'
          AND pg_get_expr(indpred, indrelid) = '("referredByOrganizationId" IS NOT NULL)' AS expected
      FROM pg_index WHERE indexrelid = to_regclass($1)`,
      [INDEX_NAME],
    )
    if (existing) {
      if (!existing.expected) {
        throw new Error(`${INDEX_NAME} exists with an unexpected definition`)
      }
      if (existing.indisvalid) return
      // A canceled concurrent build can leave an invalid index under the same name.
      await runner.query(`DROP INDEX CONCURRENTLY "${INDEX_NAME}"`)
    }
    await runner.query(`CREATE INDEX CONCURRENTLY "${INDEX_NAME}"
      ON "organization" ("referredByOrganizationId") WHERE "referredByOrganizationId" IS NOT NULL`)
  }

  async down(runner: QueryRunner): Promise<void> {
    await runner.query('ALTER TABLE "organization" DROP COLUMN "referredByOrganizationId"')
  }
}
