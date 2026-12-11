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
    // themselves are all IF EXISTS. This first count is advisory: it fails
    // fast before the CONCURRENTLY index work below, and the authoritative
    // check runs again inside the exclusive lock.
    const admissionColumn = await queryRunner.query(
      `SELECT 1 AS present FROM pg_attribute
      WHERE attrelid = to_regclass('box') AND attname = 'creationAdmission' AND NOT attisdropped`,
    )
    const columnPresent = admissionColumn.length > 0
    if (columnPresent) {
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
    // transactions. The lock timeout makes the whole down() retryable — the
    // session SET below is what bounds LOCK TABLE inside the transaction, and
    // the transaction retries from its start on expiry.
    await queryRunner.query(`SET lock_timeout = '5s'`)
    try {
      // The drain and the drop commit atomically: the advisory count above
      // cannot see an insert that lands between the count and the DROP, so
      // the row that would survive as an unrecoverable pending/rejected Box
      // is caught only by recounting once every conflicting writer has
      // drained. ACCESS EXCLUSIVE conflicts with the writers' RowExclusive
      // locks: a pending insert that committed before LOCK TABLE is visible
      // to the recount, and one still running holds the lock until its
      // transaction ends — it cannot commit into the window the recount and
      // the DROP share. A statement blocked behind this lock fails against
      // the dropped columns instead of slipping a row past them.
      await queryRunner.startTransaction()
      try {
        await queryRunner.query('LOCK TABLE "box" IN ACCESS EXCLUSIVE MODE')
        if (columnPresent) {
          const [{ stranded }] = await queryRunner.query(
            `SELECT count(*)::int AS stranded FROM "box" WHERE "creationAdmission" <> 'admitted' AND "state" <> 'destroyed'`,
          )
          if (stranded > 0) {
            throw new Error(
              `Cannot revert box creation admission: ${stranded} box(es) are still pending or rejected; drain or destroy them first`,
            )
          }
        }
        await queryRunner.query(`ALTER TABLE "box"
        DROP CONSTRAINT IF EXISTS "box_creation_admission_check",
        DROP COLUMN IF EXISTS "creationAdmissionUpdatedAt",
        DROP COLUMN IF EXISTS "creationAdmissionReason",
        DROP COLUMN IF EXISTS "creationAdmission"`)
        await queryRunner.commitTransaction()
      } catch (error) {
        if (queryRunner.isTransactionActive) await queryRunner.rollbackTransaction()
        throw error
      }
    } finally {
      await queryRunner.query('RESET lock_timeout')
    }
  }
}
