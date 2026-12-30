# Database Migrations

This project uses the **Expand and Contract** pattern for database migrations to support zero-downtime deployments.

## Pre-launch Baseline

Because BoxLite has not launched yet, the historical migration chain has been squashed into
the root baseline `1741087887225-migration.ts`. Fresh databases should run this single baseline first.
Future schema changes should use the expand-and-contract workflow below.

### Deprecated objects no entity maps

These database objects have no mapping in the current API. Schedule their removal in a
later release after all older instances that use them have stopped and the rollback window
has closed.

| Object                                               | Present in                                       | Left behind by                                                                 |
| ---------------------------------------------------- | ------------------------------------------------ | ------------------------------------------------------------------------------ |
| table `ssh_access`                                   | databases created before the SSH gateway removal | that removal, which edited the baseline instead of adding a contract migration |
| `region.sshGatewayUrl`                               | same                                             | same                                                                           |
| `region.sshGatewayApiKeyHash` (+ its unique index)   | same                                             | same                                                                           |
| `organization.template_deactivation_timeout_minutes` | every database                                   | the image catalog, which unmapped it and deferred the drop                     |

The SSH objects are absent from fresh databases, so their drop needs `IF EXISTS`.
The baseline creates the template timeout column with `NOT NULL DEFAULT 20160`,
so inserts can omit it until a later release drops it.

### Organization referral attribution

The default organization created at signup can reference the organization that invited it.
The pre-deploy migration adds the nullable UUID `organization.referredByOrganizationId`.
Existing organizations start with null attribution. The old referral code identified its
issuer and supplies no information about who invited that issuer.

The post-deploy migration drops `organization.referralCode` and its unique constraint.
Reverting this migration restores a nullable `varchar(10)` and the original uniqueness
constraint. Restoring historical code values requires a backup taken before the drop.
Reverting the pre-deploy migration drops the attribution column and its partial index.

### Box failure cause

A Box records why it failed. The pre-deploy migration adds the nullable `varchar`
`box.failureCode`, which holds a control plane error code such as `engine_unavailable`
or `image_pull_failed`. Every new failure overwrites it, with null when nothing can
name the cause. For rows with a null code, the API uses the recorded image pull
failure (`422 image_pull_failed`) or the recoverable flag (`429 resource_exhausted`).
Without either signal it returns `500 internal`. No backfill is required.

Reverting the migration drops the column. The API reads it whenever a Box in the
error state is requested, so revert the API before the migration.

### Organization webhooks

Every organization uses its ID as the Svix application UID. No backfill is required.

Apply `AddOrganizationWebhook1797900000000` before the callback API. It adds
`organization_webhook` with one row per organization, encrypted URLs, the Svix
endpoint ID and retry state. The first read imports a compatible existing endpoint.
Before rollback, stop the new API writers and back up any pending changes.
The down migration drops the local configuration and leaves Svix endpoints intact.

Rolling back pre-deploy migration `1797200000000` removes `write:webhooks` from
API keys and their permission enum. It preserves all other labels in their
current order, even if the Region and Runner scopes have already been retired.

Run the post-deploy migration `1797033600000` after all old API instances have
stopped reading `webhook_initialization`. Dropping this table leaves Svix
applications and subscriptions intact. Reverting recreates an empty table.
To roll back to an API that relies on the rows, restore them from a backup
taken before the drop.

## Overview

The expand and contract pattern splits database changes into two phases:

- **Pre-deploy (Expand)**: Additive, non-breaking changes that are backwards compatible with the current API version
- **Post-deploy (Contract)**: Breaking changes that require the new API version to be deployed first

This allows the database and API to be updated independently while maintaining compatibility during the deployment window.

## Migration Folders

- `pre-deploy/` - Migrations that run **before** the API is deployed
- `post-deploy/` - Migrations that run **after** the API is deployed

Note: the root folder is reserved for the pre-launch baseline only. Do not add new root migrations;
use `pre-deploy/` or `post-deploy/` for new changes.

## Developer Workflow

### 1. Make Changes to Database Entities

Modify the TypeORM entity files in `src/**/*.entity.ts` as needed.

### 2. Generate Migrations

Run the migration generator:

```bash
npm run migration:generate
```

This creates the **same autogenerated migration in both** `pre-deploy/` and `post-deploy/` folders with a timestamp prefix.

### 3. Analyze and Adjust Migrations

**This is the critical step.** You MUST analyze the generated migrations and determine:

- Which changes are safe to run before the API deployment (pre-deploy)
- Which changes require the new API to be running first (post-deploy)
- Whether manual adjustments are needed for zero-downtime compatibility

#### Example Scenarios

**Adding a new field (Pre-deploy only)**

When adding a new nullable column or a column with a default value:

```typescript
// pre-deploy/migration.ts
public async up(queryRunner: QueryRunner): Promise<void> {
  await queryRunner.query(`ALTER TABLE "workspace" ADD "description" varchar NULL`);
}
```

```typescript
// post-deploy/migration.ts
// DELETE the generated migration - no post-deploy changes needed
```

The new column can be added before the API deployment since the old API will simply ignore it.

---

**Dropping a field (Post-deploy only)**

When removing a column:

```typescript
// pre-deploy/migration.ts
// DELETE the generated migration - no pre-deploy changes needed
```

```typescript
// post-deploy/migration.ts
public async up(queryRunner: QueryRunner): Promise<void> {
  await queryRunner.query(`ALTER TABLE "workspace" DROP COLUMN "legacy_field"`);
}
```

The column must only be dropped after the new API is deployed, since the old API may still be reading from it.

---

**Renaming a field (Expand then Contract)**

Renaming requires both phases to maintain zero-downtime. Use a **database trigger** to keep columns synchronized automatically:

```typescript
// pre-deploy/migration.ts (Expand)
public async up(queryRunner: QueryRunner): Promise<void> {
  // Add new column
  await queryRunner.query(`ALTER TABLE "workspace" ADD "display_name" varchar NULL`);
  // Copy existing data
  await queryRunner.query(`UPDATE "workspace" SET "display_name" = "name"`);
  // Create trigger to keep columns in sync during transition
  await queryRunner.query(`
    CREATE OR REPLACE FUNCTION sync_workspace_name()
    RETURNS TRIGGER AS $$
    BEGIN
      IF NEW.display_name IS NOT NULL THEN
        NEW.name := NEW.display_name;
      ELSIF NEW.name IS NOT NULL THEN
        NEW.display_name := NEW.name;
      END IF;
      RETURN NEW;
    END;
    $$ LANGUAGE plpgsql;
  `);
  await queryRunner.query(`
    CREATE TRIGGER workspace_name_sync
    BEFORE INSERT OR UPDATE ON "workspace"
    FOR EACH ROW EXECUTE FUNCTION sync_workspace_name();
  `);
}
```

```typescript
// post-deploy/migration.ts (Contract)
public async up(queryRunner: QueryRunner): Promise<void> {
  // Remove trigger and old column
  await queryRunner.query(`DROP TRIGGER workspace_name_sync ON "workspace"`);
  await queryRunner.query(`DROP FUNCTION sync_workspace_name()`);
  await queryRunner.query(`ALTER TABLE "workspace" DROP COLUMN "name"`);
}
```

**How the trigger works:**

The trigger intercepts every INSERT and UPDATE on the table and automatically copies the value between columns:

| API Version | Writes to      | Trigger copies to | Result                      |
| ----------- | -------------- | ----------------- | --------------------------- |
| Old API     | `name`         | `display_name`    | Both columns have the value |
| New API     | `display_name` | `name`            | Both columns have the value |

**Deployment timeline:**

1. **Pre-deploy migration runs** → Trigger is active, both columns exist
2. **Rolling deployment begins** → Mix of old and new API instances, trigger keeps data in sync
3. **Rolling deployment completes** → All instances are new API
4. **Post-deploy migration runs** → Trigger and old column are removed

**New API code changes:**

The new API should read from and write to `display_name` only. The trigger handles backward compatibility with old API instances—no dual-write logic needed in application code.

## Migration Scripts

### `npm run migration:run:init`

Runs **all migrations** from both pre-deploy and post-deploy folders. Use this for:

- Initial database setup
- Development environments
- Fresh database instances

### `npm run migration:run:pre-deploy`

Runs only migrations in the `pre-deploy/` folder. Use this:

- **Before** deploying a new API version
- As part of your CI/CD pipeline, before the rolling update begins

### `npm run migration:run:post-deploy`

Runs only migrations in the `post-deploy/` folder. Use this:

- **After** the new API version is fully deployed
- As part of your CI/CD pipeline, after the rolling update completes

### Speculative create admission

Pre-deploy migration `1796083200000` adds `creationAdmission`, an optional rejection reason, and
its update timestamp to `box`. Existing and old-writer rows default to `admitted`; the additive
CHECK accepts `pending`, `admitted`, and `rejected`. A partial index on non-admitted rows orders
compensation by `creationAdmissionUpdatedAt`. Admission transitions update only these columns —
they do not overwrite lifecycle columns, but both writes can contend for the same Box row lock.
Rollback drops the partial index, CHECK, and three columns.

### API hot-path indexes

Pre-deploy migration `1795737600000` builds Runner API-key and Job scheduling,
stale-job, and resource-history indexes concurrently. The three-column Job
scheduling and resource-history indexes replace their old two-column versions;
the new prefixes serve the old predicates, so retaining both would only add write
amplification. Rollback recreates the original two-column indexes before dropping
the replacements. All builds and drops require a nontransactional migration run.

## Member Scopes and Invitation Retries

The historical tenant-scope migration remains in the chain. The Admin migration
renames both enum labels to `read:members` and `write:members` for API keys and
organization roles, preserving existing grants without adding permissions to
unscoped keys. Rollback restores the old labels. The unmerged Tenant HTTP API is
replaced directly; no compatibility deployment with that API is required.

API-key validation moved its entries to the versioned `api-key:validation:v2:` name.
Every fill in this release double-writes the previous release's flat
`api-key:validation:` payload alongside it, so replicas on both releases read fresh
data, and every invalidation in this release deletes both names. The previous release
deletes the flat name only, so while the fleet runs mixed, a v2 entry can outlive a
change made on an old replica and keep serving the pre-change values until its TTL
expires: the first rollout therefore runs a short
`API_KEY_VALIDATION_CACHE_TTL_SECONDS` (see the first-release rollout runbook in
`apps/api/README.md`) to bound that window. Old cached scope labels still translate
on read, so membership removal, key revocation, and identity linking need no
compatibility deployment on the PostgreSQL side.

A separate pre-deploy migration adds `organization_invitation_request`. Creating
an invite and saving its replay snapshot share a transaction and an advisory lock
scoped to organization, user, and idempotency key. Replay records expire after
24 hours; subsequent keyed requests clean expired records for their organization.
Deleting an organization cascades to its replay records. Rollback drops this table
and loses retry history, so coordinate rollback with stopping Admin writes.

The integration tests run actual PostgreSQL migrations and services. Set
`DB_HOST`, `DB_PORT`, `DB_USERNAME`, `DB_PASSWORD`, and `DB_DATABASE`; the migration
suite needs permission to create temporary databases. Run
`make coverage:api FILTER='AddTenantScopes1792497600000|Admin organization storage'`.
The suites clean their temporary databases or schemas and run in API CI.

### Organization proxies

`CreateOrganizationProxies1798416000000` adds the registry, writer metadata, Box binding and two permission labels in one transaction.
Use the new labels only after commit.
An existing Box starts with a null proxy ID and proxy UDP disabled.

Back up the database before upgrading a preview installation.
If the migration detects preview history, objects, permission labels or checkpoint bindings, stop and inspect the records with the matching application.
Preserve encrypted credentials and their reader keys during recovery.

An empty installation can revert before key initialization.
Rollback refuses to discard registrations, key metadata, Box bindings, retained checkpoint references or granted proxy permissions.
Keep compatible readers available and follow the [rotation procedure](../../../../docs/contributing/architecture/outbound-contract.md#credential-rotation).

Run `NX_SKIP_NX_CACHE=true make test:apps:api TEST_FILES=registry-startup.integration.spec.ts` on a loopback PostgreSQL server.
This checks competing API starts, preview detection and rollback protection.

Integration tests that build a Box schema manually must include the proxy columns for full entity reads.
Finish concurrent index creation outside a transaction and release the setup query runner.
Run `AddCheckpoints` then `CreateOrganizationProxies` through TypeORM's `runMigrations()` so the proxy checks see checkpoint data and migration history.

### Hosted CI runner inventory

Pre-deploy migration `1798621000000` adds nullable text column `active_scope_organization`
to existing `ci_listener_state` tables without rewriting historical rows.
Fresh tables include the column.

Adding the column takes a brief exclusive table lock with a one-second lock timeout.
Retry later on lock timeout.

The migration concurrently builds `ci_active_scope_org_idx` on
`(namespace, active_scope_organization)` for `active-scope/%` keys.
The build scans the table and may wait for older snapshots.

Keeping `payload` out
of the index lets lease renewals use heap-only updates when the page has room.
The Listener fills missing organizations during recovery.

Use a single migration runner and exclude manual schema changes because
concurrent index drops address indexes by name. On a definition mismatch, inspect
the conflicting object before retrying. A retry rebuilds only a matching invalid index.

Dev databases that ran migration `1798620000000` keep its history entry.
The migration verifies the replacement and rechecks the identity and definition of
`ci_active_scope_organization_idx` before dropping that expression index concurrently.

[Reverting with transaction mode `none`](#reverting-migrations) drops only the matching
new index. The column remains available to writers.

If dev needs to revert past
`1798620000000`, use the build containing that migration after the first revert.
TypeORM stops at the missing migration class if you run a second revert with this build.

### Concurrent index tests

Run `NX_SKIP_NX_CACHE=true make test:apps:api TEST_FILES=1795737600000-add-api-hot-path-indexes-migration.integration.spec.ts`
with the PostgreSQL settings above to exercise concurrent index creation and reversal.
The quota and Admin usage suites also require a test Redis server.

An older snapshot in another schema can delay a concurrent index build. Each
affected suite creates a temporary database and runs its migrations, intentional
blockers and competing connections there. The admission test checks the database
and backend PID so another suite's lock cannot satisfy its wait.

The suite closes its pools before dropping the database it created. If teardown
fails, check the reported database and its sessions before manual cleanup.
Do not increase the test timeout to mask a shared snapshot.

## Reverting Migrations

CLI and application startup run pending migrations in `each` mode: each ordinary
migration has its own transaction, while an explicit `transaction = false` allows
operations such as concurrent index builds. A later failure leaves earlier completed
migrations recorded; fix the failure and rerun to resume. The activation facts migration
still creates its table and backfill atomically.

```bash
npm run migration:revert
```

This reverts the **last executed migration** from either folder (based on the combined migration history in the database).

When the last applied migration declares `transaction = false` and reverts with
concurrent DDL, use:

```bash
npm run migration:revert -- --transaction none
```

For example, `AddAdminUsageWindowIndexes1792470000000` and
`AddBoxCreationQuotaIndex1795478400000` both drop their indexes concurrently.
TypeORM 0.3.31 starts a transaction for `undoLastMigration` in `each` mode despite
the migration's `transaction = false`. Use the default command for transactional
migrations.

Rerun an interrupted concurrent index build or drop. A retry keeps valid indexes,
rebuilds invalid builds, and skips missing indexes on drop.
Serialize migration runners; concurrent DDL still waits for older transactions and
is not a production capacity guarantee.

**Important behaviors:**

- Reverts one migration at a time - run multiple times to revert multiple migrations
- Uses the combined data-source that sees all migrations
- The revert order follows the execution timestamp, not the folder structure
- Always test revert scripts in development before relying on them in production

**Recommendation:** After reverting, you may need to also revert the corresponding entity changes and regenerate migrations to keep everything in sync.

## Organization Region and Runner permissions

After the new API is serving traffic, the post-deploy migration removes the five
Region and Runner grants from API keys and organization roles, and removes their
labels from both PostgreSQL enums. A key or role with only those grants keeps
its identity and has an empty permission list. The migration rewrites the two
permissions columns under table locks. Rollback restores the enum labels only.
