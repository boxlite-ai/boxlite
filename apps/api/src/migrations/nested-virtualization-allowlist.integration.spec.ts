import { randomUUID } from 'node:crypto'
import { DataSource, Repository } from 'typeorm'
import { CustomNamingStrategy } from '../common/utils/naming-strategy.util'
import { Organization } from '../organization/entities/organization.entity'
import { OrganizationRole } from '../organization/entities/organization-role.entity'
import { OrganizationUser } from '../organization/entities/organization-user.entity'
import { OrganizationInvitation } from '../organization/entities/organization-invitation.entity'
import { OrganizationService } from '../organization/services/organization.service'
import { UserEmailVerifiedEvent } from '../user/events/user-email-verified.event'
import { AddNestedVirtualizationAllowlist1793870400000 } from './pre-deploy/1793870400000-add-nested-virtualization-allowlist-migration'
import { AddNativeVmmAllowlist1797897600000 } from './pre-deploy/1797897600000-add-native-vmm-allowlist-migration'
import PreDeployDataSource from './pre-deploy/data-source'
import { EncryptionService } from '../encryption/encryption.service'

const describeWithDatabase = process.env.DB_HOST ? describe : describe.skip
describeWithDatabase('Organization Box creation policies (real PostgreSQL)', () => {
  const schema = `nested_org_${randomUUID().replaceAll('-', '')}`
  const boxId = randomUUID()
  let database: DataSource
  let organizations: Repository<Organization>
  let organizationId: string
  let existingId: string
  let service: OrganizationService
  const migration = new AddNestedVirtualizationAllowlist1793870400000()
  const nativeMigration = new AddNativeVmmAllowlist1797897600000()
  beforeAll(async () => {
    database = await new DataSource({
      type: 'postgres',
      host: process.env.DB_HOST,
      port: Number(process.env.DB_PORT || 5432),
      username: process.env.DB_USERNAME,
      password: process.env.DB_PASSWORD,
      database: process.env.DB_DATABASE,
      schema,
      entities: [Organization, OrganizationRole, OrganizationUser, OrganizationInvitation],
      namingStrategy: new CustomNamingStrategy(),
      synchronize: false,
      extra: { options: `-c search_path=${schema},public` },
    }).initialize()
    await database.query(`CREATE SCHEMA "${schema}"`)
    await database.synchronize()
    organizations = database.getRepository(Organization)
    existingId = (await organizations.save({ name: 'existing organization', createdBy: 'owner' })).id
    // Restore the pre-change absence of the columns before the production migration.
    await database.query('ALTER TABLE "organization" DROP COLUMN "nestedVirtualizationEnabled"')
    await database.query('ALTER TABLE "organization" DROP COLUMN "nativeVmmEnabled"')
    await database.query('CREATE TABLE "box" (id uuid PRIMARY KEY)')
    await database.query('INSERT INTO "box" (id) VALUES ($1)', [boxId])
    const runner = database.createQueryRunner()
    try {
      await migration.up(runner)
      await nativeMigration.up(runner)
    } finally {
      await runner.release()
    }
    service = Object.create(OrganizationService.prototype)
    // The writers under test invalidate the access caches after they save; the
    // service holds those collaborators as instance fields that `Object.create` skips.
    Object.assign(service, {
      organizationRepository: organizations,
      activeJobs: new Set(),
      configService: { get: () => undefined },
      pendingBoxPolicies: new Map(),
      redis: { eval: async () => 1 },
    })
  })
  beforeEach(async () => {
    organizationId = (await organizations.save({ name: randomUUID(), createdBy: 'owner' })).id
  })
  afterAll(async () => {
    if (!database?.isInitialized) return
    try {
      await database.query(`DROP SCHEMA IF EXISTS "${schema}" CASCADE`)
    } finally {
      await database.destroy()
    }
  })
  it('defaults existing and new organizations to ordinary Boxes without adding Box flags', async () => {
    for (const id of [existingId, organizationId]) {
      expect(await service.findOne(id)).toMatchObject({ nestedVirtualizationEnabled: false, nativeVmmEnabled: false })
    }
    const runner = database.createQueryRunner()
    try {
      expect(await runner.hasColumn('box', 'nestedVirtualization')).toBe(false)
      expect(await runner.hasColumn('box', 'nativeVmm')).toBe(false)
    } finally {
      await runner.release()
    }
  })
  // Cold coverage instrumentation imports the complete production migration
  // chain, whose import cost grows with the migration count and with CI
  // runner speed; the generous timeout absorbs that drift.
  it('discovers both migrations through the production pre-deploy loader', async () => {
    const source = new DataSource({
      ...database.options,
      entities: [],
      migrations: PreDeployDataSource.options.migrations,
    })
    try {
      await source.initialize()
      expect(source.migrations.map((entry) => entry.name ?? entry.constructor.name)).toEqual(
        expect.arrayContaining(['AddNestedVirtualizationAllowlist1793870400000', 'AddNativeVmmAllowlist1797897600000']),
      )
    } finally {
      if (source.isInitialized) await source.destroy()
    }
  }, 90_000)

  it.each(['name', 'suspend', 'unsuspend', 'network', 'region', 'experiments', 'verification'])(
    'keeps an Admin revocation committed after the %s writer reads',
    async (operation) => {
      const encryption = new EncryptionService({ getOrThrow: () => 'nested-regression-fixture' } as any)
      const ciphertext = await encryption.encrypt('saved-header')
      await organizations.save({
        id: organizationId,
        nestedVirtualizationEnabled: true,
        nativeVmmEnabled: true,
        suspended: true,
        suspensionReason: 'Please verify your email address',
        defaultRegionId: null,
        _experimentalConfig: {
          otel: { endpoint: 'https://example.invalid/otel', headers: { authorization: ciphertext } },
        },
      })
      const read = organizations.findOne.bind(organizations)
      const pausedRead = jest.spyOn(organizations, 'findOne').mockImplementationOnce(async (options) => {
        const stale = await read(options)
        await service.setNestedVirtualizationEnabled(organizationId, false)
        await service.setNativeVmmEnabled(organizationId, false)
        return stale
      })
      Object.assign(service, {
        encryptionService: encryption,
        validateOrganizationDefaultRegion: jest.fn().mockResolvedValue({ id: 'region-1' }),
      })
      try {
        if (operation === 'name') {
          const saved = await service.updateName(organizationId, ' renamed ')
          expect(saved.name).toBe('renamed')
          expect(saved.updatedAt).toEqual((await read({ where: { id: organizationId } })).updatedAt)
        } else if (operation === 'suspend') await service.suspend(organizationId, 'hold')
        else if (operation === 'unsuspend') await service.unsuspend(organizationId)
        else if (operation === 'network') await service.updateBoxDefaultLimitedNetworkEgress(organizationId, true)
        else if (operation === 'region') await service.setDefaultRegion(organizationId, 'region-1')
        else if (operation === 'experiments') {
          await service.updateExperimentalConfig(organizationId, {
            otel: {
              endpoint: 'https://example.invalid/new-otel',
              headers: { authorization: '********', extra: 'replacement' },
            },
          })
        } else {
          const manager = database.manager
          const find = jest.spyOn(manager, 'findOne').mockImplementationOnce(async () => {
            const stale = await read({ where: { id: organizationId } })
            await service.setNestedVirtualizationEnabled(organizationId, false)
            await service.setNativeVmmEnabled(organizationId, false)
            return { organization: stale } as any
          })
          try {
            // Driven the way UserService.update drives it: the handler defers its
            // cache invalidation onto the transactional event, which commits afterwards.
            const verified = new UserEmailVerifiedEvent(manager, 'owner')
            await service.handleUserEmailVerifiedEvent(verified)
            await verified.runAfterCommitTasks()
          } finally {
            find.mockRestore()
          }
        }
        const current = await read({ where: { id: organizationId } })
        expect(current.nestedVirtualizationEnabled).toBe(false)
        expect(current.nativeVmmEnabled).toBe(false)
        if (operation === 'name') expect(current.name).toBe('renamed')
        else if (operation === 'suspend') expect(current).toMatchObject({ suspended: true, suspensionReason: 'hold' })
        else if (operation === 'unsuspend' || operation === 'verification') expect(current.suspended).toBe(false)
        else if (operation === 'network') expect(current.boxLimitedNetworkEgress).toBe(true)
        else if (operation === 'region') expect(current.defaultRegionId).toBe('region-1')
        else {
          expect(current._experimentalConfig.otel.endpoint).toBe('https://example.invalid/new-otel')
          expect(current._experimentalConfig.otel.headers.authorization).toBe(ciphertext)
          expect(await encryption.decrypt(current._experimentalConfig.otel.headers.extra)).toBe('replacement')
        }
      } finally {
        pausedRead.mockRestore()
      }
    },
  )

  it('keeps both Admin switches independent of each other and owner experiments', async () => {
    const organization = await organizations.findOneByOrFail({ id: organizationId })
    organization._experimentalConfig = { nestedVirtualizationEnabled: true, nativeVmmEnabled: true }
    await organizations.save(organization)
    const policy = () => service.readBoxCreationPolicy(organizationId, 'dispatch')
    expect(await policy()).toEqual({ nestedVirtualizationEnabled: false, nativeVmmEnabled: false })
    await service.setNestedVirtualizationEnabled(organizationId, true)
    expect(await policy()).toEqual({ nestedVirtualizationEnabled: true, nativeVmmEnabled: false })
    await service.setNativeVmmEnabled(organizationId, true)
    expect(await policy()).toEqual({ nestedVirtualizationEnabled: true, nativeVmmEnabled: true })
    await service.setNestedVirtualizationEnabled(organizationId, false)
    expect(await policy()).toEqual({ nestedVirtualizationEnabled: false, nativeVmmEnabled: true })
    await service.setNativeVmmEnabled(organizationId, false)
    expect(await policy()).toEqual({ nestedVirtualizationEnabled: false, nativeVmmEnabled: false })
  })
  it('returns 404 without inserting an unknown organization', async () => {
    const id = randomUUID()
    await expect(service.setNestedVirtualizationEnabled(id, true)).rejects.toMatchObject({ status: 404 })
    await expect(service.setNativeVmmEnabled(id, true)).rejects.toMatchObject({ status: 404 })
    expect(await organizations.findOneBy({ id })).toBeNull()
  })
  it('rolls back Native independently and preserves existing Boxes', async () => {
    await service.setNestedVirtualizationEnabled(organizationId, true)
    const runner = database.createQueryRunner()
    try {
      await runner.startTransaction()
      await nativeMigration.down(runner)
      expect(await runner.hasColumn('organization', 'nativeVmmEnabled')).toBe(false)
      expect(
        await runner.query('SELECT "nestedVirtualizationEnabled" FROM "organization" WHERE id = $1', [organizationId]),
      ).toEqual([{ nestedVirtualizationEnabled: true }])
      await migration.down(runner)
      expect(await runner.hasColumn('organization', 'nestedVirtualizationEnabled')).toBe(false)
      expect(await runner.hasColumn('box', 'nestedVirtualization')).toBe(false)
      expect(await runner.query('SELECT id FROM "box"')).toEqual([{ id: boxId }])
    } finally {
      if (runner.isTransactionActive) await runner.rollbackTransaction()
      await runner.release()
    }
  })
})
