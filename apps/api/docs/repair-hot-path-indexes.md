# Repairing the API hot-path indexes

**Audience:** the operator or DBA repairing a database where the API's hot-path
index migration is already recorded but its indexes are missing or invalid.
This runbook lives beside `apps/api/README.md`, which links it from the
startup-migrations section (rule 2 of `CONTRIBUTING.md#documentation`).

## When this runbook applies

`AddApiHotPathIndexes1795737600000`
(`apps/api/src/migrations/pre-deploy/1795737600000-add-api-hot-path-indexes-migration.ts`)
validates its four replacement indexes and rebuilds invalid ones — but TypeORM
never re-runs a recorded migration. A deployment that recorded the migration
before its `CREATE INDEX CONCURRENTLY` builds aborted (the 2026-12-11
concurrent-boot deadlock destroyed `idx_job_resource_created_at` in production)
keeps the damage: the migration's validation loop is inert there, and the boot
lock does not help because the migration body no longer runs. Those databases
need the manual steps below; databases that have not recorded the migration
self-heal on the next boot and skip this runbook.

## Before you start

- Run every statement outside a transaction block (`CREATE/DROP INDEX
  CONCURRENTLY` cannot run inside one; `psql` autocommit is fine).
- The statements below assume the API's configured schema (`public` unless
  `DB_SCHEMA`/the TypeORM `schema` option says otherwise). Qualify names
  exactly as shown: the legacy index names are quoted mixed-case identifiers,
  and an unquoted reference folds to lowercase and silently misses the object.
- A deployment running `RUN_MIGRATIONS=true` holds the boot advisory lock while
  it migrates; the ops CLI (`apps/api/src/migrations/data-source.ts
  migration:run`) bypasses that lock. Coordinate with a running deployment
  before dropping or creating indexes it might be racing.

## 1. Confirm the migration is recorded

```sql
SELECT * FROM "migrations" WHERE name = 'AddApiHotPathIndexes1795737600000';
```

If the row is absent, stop: the next API boot runs the migration and repairs
the indexes itself.

## 2. Inspect the four replacements and the two legacy indexes

```sql
SELECT c.relname AS index_name, i.indisvalid, i.indisready
FROM pg_index i
JOIN pg_class c ON c.oid = i.indexrelid
JOIN pg_namespace n ON n.oid = c.relnamespace
WHERE n.nspname = 'public'
  AND c.relname IN (
    'idx_runner_api_key',
    'idx_job_runner_status_created_at',
    'idx_job_in_progress_updated_at',
    'idx_job_resource_created_at',
    'job_runnerId_status_index',
    'job_resourceType_resourceId_index'
  );
```

## 3. Repair per state

For each replacement index that is **missing**:

```sql
-- Definition mirrors the migration (schema-qualified as needed).
CREATE INDEX CONCURRENTLY IF NOT EXISTS "idx_job_resource_created_at"
  ON "public"."job" ("resourceType", "resourceId", "createdAt");
```

The other three definitions are in the migration file; use exactly the
`definition` recorded there.

For each replacement index that exists but is **invalid** (`indisvalid =
false`, typically a killed or aborted build):

```sql
DROP INDEX CONCURRENTLY IF EXISTS "public"."idx_job_resource_created_at";
CREATE INDEX CONCURRENTLY "idx_job_resource_created_at"
  ON "public"."job" ("resourceType", "resourceId", "createdAt");
```

A failed `CREATE INDEX CONCURRENTLY` can leave an invalid index behind. Repeat
the drop-then-create pair for each invalid replacement, one at a time. Keep
both legacy indexes throughout these repairs.

Rerun the catalog query in step 2. Only when **all four** `idx_` rows are
present with `indisvalid = true` and `indisready = true`, drop the two legacy
indexes:

```sql
DROP INDEX CONCURRENTLY IF EXISTS "public"."job_runnerId_status_index";
DROP INDEX CONCURRENTLY IF EXISTS "public"."job_resourceType_resourceId_index";
```

## 4. Verify

Rerun the `pg_index` query in step 2 after the drops. Expect exactly four
rows, one per replacement, with both flags true. A missing replacement or
either remaining legacy row means the repair is incomplete.

Refresh the statistics and inspect a representative query:

```sql
ANALYZE "public"."job";

EXPLAIN (FORMAT JSON)
SELECT * FROM "public"."job"
WHERE "resourceType" = 'BOX' AND "resourceId" = '<a-recent-box-id>'
ORDER BY "createdAt" DESC LIMIT 1;
```

Use the catalog result to verify the repair. PostgreSQL may prefer a sequential
scan on a small `job` table even when `idx_job_resource_created_at` is valid.
Evaluate the plan with representative data and current statistics.
