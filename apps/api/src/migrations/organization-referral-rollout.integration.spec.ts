import { randomUUID } from 'node:crypto'
import { basename, join } from 'node:path'
import { globSync } from 'glob'
import { DataSource, MigrationExecutor } from 'typeorm'
import type { PostgresConnectionOptions } from 'typeorm/driver/postgres/PostgresConnectionOptions'
import { OrganizationInvitation } from '../organization/entities/organization-invitation.entity'
import { OrganizationRole } from '../organization/entities/organization-role.entity'
import { OrganizationUser } from '../organization/entities/organization-user.entity'
import { Organization } from '../organization/entities/organization.entity'
import appDataSource from './data-source'

const describeWithDatabase = process.env.DB_HOST ? describe : describe.skip

describeWithDatabase('organization referral storage rollout', () => {
  const database = `org_referral_${randomUUID().replaceAll('-', '')}`
  const options = appDataSource.options as PostgresConnectionOptions
  const admin = new DataSource({ ...options, entities: [], migrations: [] })
  const connection = { ...options, database, migrationsRun: true }
  const inviterId = randomUUID()
  const expansion = '1796601600000-add-organization-referrer-migration.ts'
  const contraction = '1796601600001-drop-organization-referral-code-migration.ts'
  const preDeploy = join(__dirname, 'pre-deploy', expansion)
  const postDeploy = join(__dirname, 'post-deploy', contraction)
  const attributionColumns = (db: DataSource) =>
    db.query(`SELECT table_name, data_type, is_nullable FROM information_schema.columns
      WHERE table_schema = current_schema() AND column_name = 'referredByOrganizationId'`)
  const attributionIndex = (db: DataSource) =>
    db.query(`SELECT indisvalid, pg_get_indexdef(indexrelid) AS indexdef FROM pg_index
      WHERE indexrelid = to_regclass('organization_referred_by_organization_idx')`)

  async function interruptIndexBuild(previous: DataSource, expanded: DataSource) {
    const writer = previous.createQueryRunner()
    const builder = expanded.createQueryRunner()
    try {
      await writer.startTransaction()
      await writer.query("SET LOCAL lock_timeout = '500ms'")
      const query = builder.query.bind(builder)
      jest.spyOn(builder, 'query').mockImplementation(async (...args) => {
        if (args[0].startsWith('CREATE INDEX')) {
          // Observe the committed column, then hold a write open to interrupt the index build.
          expect(
            await writer.query('SELECT "referredByOrganizationId" FROM organization WHERE id = $1', [inviterId]),
          ).toEqual([{ referredByOrganizationId: null }])
          await writer.query('UPDATE organization SET name = name WHERE id = $1', [inviterId])
          await query("SET statement_timeout = '1s'")
        }
        return query(...args)
      })
      const executor = new MigrationExecutor(expanded, builder)
      executor.transaction = options.migrationsTransactionMode ?? 'all'
      await expect(executor.executePendingMigrations()).rejects.toMatchObject({ code: '57014' })
    } finally {
      try {
        if (writer.isTransactionActive) await writer.rollbackTransaction()
        await builder.query('RESET statement_timeout')
      } finally {
        await Promise.all([writer.release(), builder.release()])
      }
    }
  }

  beforeAll(async () => {
    await admin.initialize()
    await admin.query(`CREATE DATABASE "${database}"`)
  })

  afterAll(async () => {
    if (!admin.isInitialized) return
    try {
      await admin.query(`DROP DATABASE IF EXISTS "${database}"`)
    } finally {
      await admin.destroy()
    }
  })

  it('adds attribution to organizations, retires the old codes and restores their schema on rollback', async () => {
    const releasedMigrations = globSync(join(__dirname, '**/*-migration.ts')).filter(
      (file) => basename(file) < expansion,
    )
    const previous = new DataSource({ ...connection, entities: [], migrations: releasedMigrations })
    const expanded = new DataSource({ ...connection, entities: [], migrations: [preDeploy], migrationsRun: false })
    const current = new DataSource({
      ...connection,
      entities: [Organization, OrganizationInvitation, OrganizationRole, OrganizationUser],
      migrations: [preDeploy, postDeploy],
    })
    const readOldCode = (db: DataSource) =>
      db.query('SELECT "referralCode" FROM organization WHERE id = $1', [inviterId])
    try {
      await previous.initialize()
      await previous.query(
        `INSERT INTO organization (id, name, "createdBy", "referralCode")
        VALUES ($1, 'Inviter', 'owner', 'ABCD2345EF')`,
        [inviterId],
      )

      await expanded.initialize()
      await interruptIndexBuild(previous, expanded)
      expect(await attributionIndex(expanded)).toMatchObject([{ indisvalid: false }])
      await expect(expanded.runMigrations()).resolves.toHaveLength(1)
      expect(await attributionColumns(expanded)).toEqual([
        { table_name: 'organization', data_type: 'uuid', is_nullable: 'YES' },
      ])
      expect(await readOldCode(expanded)).toEqual([{ referralCode: 'ABCD2345EF' }])
      expect(await attributionIndex(expanded)).toEqual([
        {
          indisvalid: true,
          indexdef: expect.stringContaining(
            '("referredByOrganizationId") WHERE ("referredByOrganizationId" IS NOT NULL)',
          ),
        },
      ])

      await current.initialize()
      const organizations = current.getRepository(Organization)
      await expect(readOldCode(current)).rejects.toMatchObject({ code: '42703' })
      expect(await organizations.findOneByOrFail({ id: inviterId })).toMatchObject({
        name: 'Inviter',
        referredByOrganizationId: null,
      })
      const invited = await organizations.save({
        name: 'Invited',
        createdBy: 'new-user',
        referredByOrganizationId: inviterId,
      })

      await current.undoLastMigration()
      expect(await readOldCode(current)).toEqual([{ referralCode: null }])
      await current.query(`UPDATE organization SET "referralCode" = 'ABCD2345EF' WHERE id = $1`, [inviterId])
      await expect(
        current.query(`UPDATE organization SET "referralCode" = 'ABCD2345EF' WHERE id = $1`, [invited.id]),
      ).rejects.toMatchObject({ code: '23505', constraint: 'organization_referral_code_uq' })

      await organizations.delete(inviterId)
      expect(await organizations.findOneByOrFail({ id: invited.id })).toMatchObject({
        referredByOrganizationId: inviterId,
      })
      await current.undoLastMigration()
      expect(await attributionColumns(current)).toEqual([])
    } finally {
      for (const db of [current, expanded, previous]) {
        if (db.isInitialized) await db.destroy()
      }
    }
  }, 120_000)
})
