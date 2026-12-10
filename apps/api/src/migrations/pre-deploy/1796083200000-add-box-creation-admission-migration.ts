import { MigrationInterface, QueryRunner } from 'typeorm'

const INDEX_NAME = 'box_creation_admission_cleanup_idx'

export class AddBoxCreationAdmission1796083200000 implements MigrationInterface {
  transaction = false

  async up(queryRunner: QueryRunner): Promise<void> {
    // Bound the ACCESS EXCLUSIVE wait the column ADD takes on the hot box
    // table. The RESET must happen before the CONCURRENTLY index work below:
    // those statements wait for concurrent old snapshots, PostgreSQL honors
    // lock_timeout inside that wait, and one >5s transaction would abort the
    // build (55P03) and strand an INVALID index.
    await queryRunner.query(`SET lock_timeout = '5s'`)
    try {
      // Constant metadata makes the additive ALTER a metadata-only operation on
      // supported PostgreSQL versions; do not backfill timestamps with now().
      await queryRunner.query(`ALTER TABLE "box"
      ADD COLUMN IF NOT EXISTS "creationAdmission" text NOT NULL DEFAULT 'admitted',
      ADD COLUMN IF NOT EXISTS "creationAdmissionReason" text,
      ADD COLUMN IF NOT EXISTS "creationAdmissionUpdatedAt" timestamptz`)
      await queryRunner.query(`DO $$
      BEGIN
        IF NOT EXISTS (
          SELECT 1 FROM pg_constraint
          WHERE conname = 'box_creation_admission_check' AND conrelid = 'box'::regclass
        ) THEN
          ALTER TABLE "box"
            ADD CONSTRAINT "box_creation_admission_check"
            CHECK ("creationAdmission" IN ('pending', 'admitted', 'rejected')) NOT VALID;
        END IF;
      END $$`)
    } finally {
      await queryRunner.query('RESET lock_timeout')
    }
    const [existing] = await queryRunner.query('SELECT indisvalid FROM pg_index WHERE indexrelid = to_regclass($1)', [
      INDEX_NAME,
    ])
    if (existing?.indisvalid === false) {
      await queryRunner.query(`DROP INDEX CONCURRENTLY IF EXISTS "${INDEX_NAME}"`)
    }
    await queryRunner.query(`CREATE INDEX CONCURRENTLY IF NOT EXISTS "${INDEX_NAME}"
    ON "box" ("creationAdmission", "creationAdmissionUpdatedAt", "id")
    WHERE "creationAdmission" <> 'admitted' AND "state" <> 'destroyed'`)
    await queryRunner.query('ALTER TABLE "box" VALIDATE CONSTRAINT "box_creation_admission_check"')
  }

  async down(queryRunner: QueryRunner): Promise<void> {
    // Dropping the columns strands in-flight speculative work: a pending or
    // rejected Box could never be compensated afterwards. Destroyed rejected
    // tombstones are already compensated and only wait out the cleanup
    // retention window — they must not block the rollback. The scan runs only
    // while the column it reads still exists: a rollback interrupted after
    // the DROP, or run against a table that has already lost the columns, is
    // then retryable instead of failing on a missing column — the drops
    // themselves are all IF EXISTS.
    const admissionColumn = await queryRunner.query(
      `SELECT 1 AS present FROM pg_attribute
      WHERE attrelid = to_regclass('box') AND attname = 'creationAdmission' AND NOT attisdropped`,
    )
    if (admissionColumn.length > 0) {
      const [{ stranded }] = await queryRunner.query(
        `SELECT count(*)::int AS stranded FROM "box" WHERE "creationAdmission" <> 'admitted' AND "state" <> 'destroyed'`,
      )
      if (stranded > 0) {
        throw new Error(
          `Cannot revert box creation admission: ${stranded} box(es) are still pending or rejected; drain or destroy them first`,
        )
      }
    }
    await queryRunner.query('DROP INDEX CONCURRENTLY IF EXISTS "box_creation_admission_cleanup_idx"')
    // Bound the ACCESS EXCLUSIVE wait the column DROP takes on the hot box
    // table, mirroring up(): a rollback must not queue behind long-running
    // transactions either.
    await queryRunner.query(`SET lock_timeout = '5s'`)
    try {
      await queryRunner.query(`ALTER TABLE "box"
      DROP CONSTRAINT IF EXISTS "box_creation_admission_check",
      DROP COLUMN IF EXISTS "creationAdmissionUpdatedAt",
      DROP COLUMN IF EXISTS "creationAdmissionReason",
      DROP COLUMN IF EXISTS "creationAdmission"`)
    } finally {
      await queryRunner.query('RESET lock_timeout')
    }
  }
}
