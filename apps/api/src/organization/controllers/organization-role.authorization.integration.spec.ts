/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { randomUUID } from 'node:crypto'
import { ExecutionContext, INestApplication, ValidationPipe } from '@nestjs/common'
import { EventEmitter2, EventEmitterModule } from '@nestjs/event-emitter'
import { AuthGuard } from '@nestjs/passport'
import { Test } from '@nestjs/testing'
import { getRedisConnectionToken } from '@nestjs-modules/ioredis'
import axios from 'axios'
import { DataSource, Repository } from 'typeorm'
import { ApiKey } from '../../api-key/api-key.entity'
import { ApiKeyService } from '../../api-key/api-key.service'
import { Context } from '../../common/context/context'
import { AuthenticatedRateLimitGuard } from '../../common/guards/authenticated-rate-limit.guard'
import { apiKeyRevokedCacheKey } from '../../common/utils/api-key'
import { CustomNamingStrategy } from '../../common/utils/naming-strategy.util'
import { SystemRole } from '../../user/enums/system-role.enum'
import { OrganizationEvents } from '../constants/organization-events.constant'
import { Organization } from '../entities/organization.entity'
import { OrganizationInvitation } from '../entities/organization-invitation.entity'
import { OrganizationRole } from '../entities/organization-role.entity'
import { OrganizationUser } from '../entities/organization-user.entity'
import { OrganizationMemberRole } from '../enums/organization-member-role.enum'
import { OrganizationResourcePermission as Permission } from '../enums/organization-resource-permission.enum'
import { hasOrganizationResourcePermissions } from '../guards/organization-resource-action.guard'
import { OrganizationRoleService } from '../services/organization-role.service'
import { OrganizationService } from '../services/organization.service'
import { OrganizationUserService } from '../services/organization-user.service'
import { OrganizationRoleController } from './organization-role.controller'
import { checkProxyAuthority } from '../proxy-authority'
import { FakeRedis } from '../../../test/fake-redis'

const describeWithDatabase = process.env.DB_HOST ? describe : describe.skip
const schema = `org_role_${randomUUID().replaceAll('-', '')}`
const initial = { name: 'Custom role', description: 'Role authorization test', permissions: [Permission.WRITE_BOXES] }
const changed = { ...initial, name: 'Updated role', permissions: [Permission.DELETE_BOXES] }

describeWithDatabase('Organization role authorization (HTTP and Postgres)', () => {
  let app: INestApplication
  let db: DataSource
  let organizations: Repository<Organization>
  let roles: Repository<OrganizationRole>
  let memberships: Repository<OrganizationUser>
  let roleService: OrganizationRoleService
  let userService: OrganizationUserService
  let orgA: Organization
  let orgB: Organization
  let roleA: OrganizationRole
  let roleB: OrganizationRole
  let globalRole: OrganizationRole
  let redis: FakeRedis
  let events: EventEmitter2

  beforeAll(async () => {
    if (!['127.0.0.1', 'localhost', '::1'].includes(process.env.DB_HOST ?? '')) {
      throw new Error('Organization role tests require a disposable loopback PostgreSQL database')
    }
    db = await new DataSource({
      type: 'postgres',
      host: process.env.DB_HOST,
      port: Number(process.env.DB_PORT || 5432),
      username: process.env.DB_USERNAME,
      password: process.env.DB_PASSWORD,
      database: process.env.DB_DATABASE,
      schema,
      entities: [ApiKey, Organization, OrganizationInvitation, OrganizationRole, OrganizationUser],
      namingStrategy: new CustomNamingStrategy(),
      extra: { options: `-c search_path=${schema},public` },
    }).initialize()
    await db.query(`CREATE SCHEMA "${schema}"`)
    await db.synchronize()
    await db.query(`CREATE TABLE "${schema}"."user" (id varchar PRIMARY KEY)`)
    await db.query(`INSERT INTO "${schema}"."user" VALUES ('owner-a'),('member-a')`)
    organizations = db.getRepository(Organization)
    roles = db.getRepository(OrganizationRole)
    memberships = db.getRepository(OrganizationUser)
    events = new EventEmitter2()
    roleService = new OrganizationRoleService(roles, events)
    // One fake for the service, the membership service and the guard, so their
    // generation-guarded fills and invalidations run as in production.
    redis = new FakeRedis()
    ;(roleService as any).redis = redis
    userService = new OrganizationUserService(memberships, roleService, {} as never, events, db, redis as never)
    const organizationService = new OrganizationService(
      organizations,
      {} as never,
      {} as never,
      { getOrThrow: () => false } as never,
      {} as never,
      {} as never,
      {} as never,
    )
    const moduleRef = await Test.createTestingModule({
      imports: [EventEmitterModule.forRoot()],
      controllers: [OrganizationRoleController],
      providers: [
        { provide: OrganizationRoleService, useValue: roleService },
        // Exercise the production lookup without starting unrelated background organization jobs.
        { provide: OrganizationService, useValue: { findOne: organizationService.findOne.bind(organizationService) } },
        { provide: OrganizationUserService, useValue: userService },
        { provide: getRedisConnectionToken(), useValue: redis },
        // Deletes keys through the listeners it registers in production.
        {
          provide: ApiKeyService,
          useValue: new ApiKeyService(db.getRepository(ApiKey), {} as never, redis as never, {} as never),
        },
      ],
    })
      .overrideProvider(EventEmitter2)
      .useValue(events)
      .overrideGuard(AuthGuard('jwt'))
      .useValue({
        canActivate: (context: ExecutionContext) => {
          const req = context.switchToHttp().getRequest()
          req.user = {
            userId: req.headers['x-test-user'] || 'owner-a',
            email: 'test@example.com',
            role: SystemRole.USER,
          }
          return true
        },
      })
      .overrideGuard(AuthenticatedRateLimitGuard)
      .useValue({ canActivate: () => true })
      .compile()
    app = moduleRef.createNestApplication()
    app.setGlobalPrefix('api')
    app.useGlobalPipes(new ValidationPipe({ whitelist: true, transform: true }))
    await app.listen(0, '127.0.0.1')
  })

  afterAll(async () => {
    try {
      await app?.close()
    } finally {
      if (db?.isInitialized) {
        try {
          await db.query(`DROP SCHEMA IF EXISTS "${schema}" CASCADE`)
        } finally {
          await db.destroy()
        }
      }
    }
  })

  beforeEach(async () => {
    await db.query(`TRUNCATE "${schema}".organization, "${schema}".organization_role, "${schema}".api_key CASCADE`)
    orgA = await organizations.save({ name: 'Organization A', createdBy: 'owner-a' })
    orgB = await organizations.save({ name: 'Organization B', createdBy: 'owner-b' })
    roleA = await roleService.create(orgA.id, initial)
    roleB = await roleService.create(orgB.id, initial)
    globalRole = await roles.save({ ...initial, name: 'Global role', isGlobal: true })
    await memberships.save([
      { organizationId: orgA.id, userId: 'owner-a', role: OrganizationMemberRole.OWNER },
      { organizationId: orgA.id, userId: 'member-a', role: OrganizationMemberRole.MEMBER },
      { organizationId: orgB.id, userId: 'owner-b', role: OrganizationMemberRole.OWNER },
    ])
  })

  it('keeps ordinary admin session grants outside membership without granting proxy rights', async () => {
    const service = app.get(ApiKeyService)
    const issue = (permissions: Permission[], delegated = false) =>
      service.createApiKey(
        orgB.id,
        'owner-a',
        randomUUID(),
        permissions,
        Context.admin({ userId: 'owner-a', authMethod: delegated ? 'api_key' : 'jwt' }),
        undefined,
        randomUUID(),
        delegated ? { keyHash: 'a'.repeat(64) } : undefined,
      )
    await expect(issue([Permission.WRITE_BOXES, Permission.WRITE_PROXIES])).rejects.toMatchObject({ status: 403 })
    await expect(issue([Permission.WRITE_BOXES], true)).rejects.toMatchObject({ status: 403 })
    await expect(issue([Permission.WRITE_BOXES])).resolves.toMatchObject({
      apiKey: { organizationId: orgB.id, permissions: [Permission.WRITE_BOXES] },
    })
  })

  it('serializes key issuance behind a concurrent removal of the assigned permission', async () => {
    await memberships.save({ organizationId: orgA.id, userId: 'member-a', assignedRoles: [roleA] })
    const edit = db.createQueryRunner()
    await edit.connect()
    await edit.startTransaction()
    let issue: Promise<unknown> | undefined
    try {
      await edit.query('SELECT id FROM organization WHERE id=$1 FOR NO KEY UPDATE', [orgA.id])
      const actor = { organizationId: orgA.id, userId: 'member-a' }
      issue = db
        .transaction((tx) => checkProxyAuthority(tx, actor, [Permission.WRITE_BOXES], 'issue'))
        .catch((err) => err)
      const until = Date.now() + 2500
      for (;;) {
        const [waiting] = await edit.query(
          'SELECT 1 FROM pg_locks WHERE NOT granted AND pg_backend_pid()=ANY(pg_blocking_pids(pid)) LIMIT 1',
        )
        if (waiting) break
        if (Date.now() >= until) throw new Error('issuer did not wait for role edit')
        await new Promise((resolve) => setTimeout(resolve, 10))
      }
      await edit.query("UPDATE organization_role SET permissions='{}' WHERE id=$1", [roleA.id])
      await edit.commitTransaction()
      await expect(issue).resolves.toMatchObject({ status: 403 })
    } finally {
      if (edit.isTransactionActive) await edit.rollbackTransaction()
      await edit.release()
      await issue
    }
  })

  function path(roleId?: string) {
    return `/api/organizations/${orgA.id}/roles${roleId ? `/${roleId}` : ''}`
  }

  async function call(method: string, roleId?: string, data?: unknown, userId = 'owner-a') {
    return axios.request({
      baseURL: await app.getUrl(),
      url: path(roleId),
      method,
      data,
      headers: { 'x-test-user': userId },
      validateStatus: () => true,
    })
  }

  it.each(['get', 'post', 'put', 'delete'] as const)('denies a member on %s without changing roles', async (method) => {
    const before = await roles.find({ order: { id: 'ASC' } })
    const response = await call(
      method,
      method === 'put' || method === 'delete' ? roleA.id : undefined,
      method === 'post' || method === 'put' ? changed : undefined,
      'member-a',
    )

    expect(response.status).toBe(403)
    expect(await roles.find({ order: { id: 'ASC' } })).toEqual(before)
  })

  it.each(['post', 'put'])('rejects webhook management on organization roles via %s', async (method) => {
    const before = await roles.find({ order: { id: 'ASC' } })
    const response = await call(method, method === 'put' ? roleA.id : undefined, {
      ...changed,
      permissions: ['write:boxes', 'write:webhooks'],
    })
    expect(response.status).toBe(400)
    expect(await roles.find({ order: { id: 'ASC' } })).toEqual(before)
  })

  it.each(['put', 'delete'] as const)('denies an owner using a foreign custom role on %s', async (method) => {
    const before = await roles.findOneByOrFail({ id: roleB.id })
    const response = await call(method, roleB.id, method === 'put' ? changed : undefined)

    expect(response.status).toBe(404)
    expect(await roles.findOneBy({ id: roleB.id })).toEqual(before)
  })

  it.each(['put', 'delete'] as const)('keeps global roles immutable on %s', async (method) => {
    const before = await roles.findOneByOrFail({ id: globalRole.id })
    const response = await call(method, globalRole.id, method === 'put' ? changed : undefined)

    expect(response.status).toBe(403)
    expect(await roles.findOneBy({ id: globalRole.id })).toEqual(before)
  })

  it.each(['put', 'delete'] as const)(
    'returns 404 for an unknown role on %s despite an unrelated global role',
    async (method) => {
      const before = await roles.find({ order: { id: 'ASC' } })
      const response = await call(method, randomUUID(), method === 'put' ? changed : undefined)
      expect(response.status).toBe(404)
      expect(await roles.find({ order: { id: 'ASC' } })).toEqual(before)
    },
  )

  it('allows an owner to create, list, update and delete roles in their organization', async () => {
    const created = await call('post', undefined, initial)
    expect(created.status).toBe(201)
    expect(await roles.findOneBy({ id: created.data.id })).toMatchObject({ organizationId: orgA.id, ...initial })
    const listed = await call('get')
    expect(listed.status).toBe(200)
    expect(listed.data.map((role: OrganizationRole) => role.id).sort()).toEqual(
      [created.data.id, roleA.id, globalRole.id].sort(),
    )
    expect((await call('put', created.data.id, changed)).status).toBe(200)
    expect(await roles.findOneBy({ id: created.data.id })).toMatchObject({ organizationId: orgA.id, ...changed })
    expect((await call('delete', created.data.id)).status).toBe(200)
    expect(await roles.findOneBy({ id: created.data.id })).toBeNull()
    expect(await roles.findOneBy({ id: roleB.id })).toMatchObject({ organizationId: orgB.id, ...initial })
  })

  it('uses updated role permissions when an assigned membership is reloaded', async () => {
    await memberships.save({ organizationId: orgA.id, userId: 'member-a', assignedRoles: [roleA] })
    const before = await userService.findOne(orgA.id, 'member-a')
    if (!before) throw new Error('Assigned membership must exist before the role update')
    expect(
      hasOrganizationResourcePermissions({ role: SystemRole.USER, organizationUser: before }, [
        Permission.DELETE_BOXES,
      ]),
    ).toBe(false)

    expect((await call('put', roleA.id, changed)).status).toBe(200)

    const after = await userService.findOne(orgA.id, 'member-a')
    if (!after) throw new Error('Assigned membership must exist after the role update')
    expect(
      hasOrganizationResourcePermissions({ role: SystemRole.USER, organizationUser: after }, [Permission.DELETE_BOXES]),
    ).toBe(true)
    expect(
      hasOrganizationResourcePermissions({ role: SystemRole.USER, organizationUser: after }, [Permission.WRITE_BOXES]),
    ).toBe(false)
  })

  // `save()` with a loaded `users` array writes the junction table back from that
  // snapshot, so the snapshot must never be the entity that reaches `save()`.
  describe('assignment changes concurrent with a role write', () => {
    const assign = (userId: string) =>
      db.query(`INSERT INTO organization_role_assignment ("organizationId","userId","roleId") VALUES ($1,$2,$3)`, [
        orgA.id,
        userId,
        roleA.id,
      ])
    const unassign = (userId: string) =>
      db.query(`DELETE FROM organization_role_assignment WHERE "userId"=$1 AND "roleId"=$2`, [userId, roleA.id])
    const assigned = async () =>
      (
        (await db.query(`SELECT "userId" FROM organization_role_assignment WHERE "roleId"=$1 ORDER BY 1`, [
          roleA.id,
        ])) as Array<{ userId: string }>
      ).map((row) => row.userId)

    // Runs the concurrent write after the service's snapshot and before its own write.
    function interleaveInUpdate(write: () => Promise<unknown>) {
      const real = roles.manager.transaction.bind(roles.manager)
      return jest.spyOn(roles.manager, 'transaction').mockImplementationOnce((async (
        operation: (manager: any) => Promise<unknown>,
      ) =>
        real((manager: any) => {
          const save = manager.save.bind(manager)
          manager.save = async (...args: Parameters<typeof save>) => {
            await write()
            return save(...args)
          }
          return operation(manager)
        })) as never)
    }

    it('keeps an assignment made while the role was being updated', async () => {
      await assign('member-a')
      const spy = interleaveInUpdate(() => assign('owner-a'))

      expect((await call('put', roleA.id, changed)).status).toBe(200)

      spy.mockRestore()
      expect(await assigned()).toEqual(['member-a', 'owner-a'])
    })

    it('keeps a removal made while the role was being updated', async () => {
      await assign('member-a')
      await assign('owner-a')
      const spy = interleaveInUpdate(() => unassign('member-a'))

      expect((await call('put', roleA.id, changed)).status).toBe(200)

      spy.mockRestore()
      expect(await assigned()).toEqual(['owner-a'])
    })

    it('deletes a role that still has assignments and invalidates the assigned memberships', async () => {
      await assign('member-a')
      const invalidate = jest.spyOn(redis, 'eval')

      expect((await call('delete', roleA.id)).status).toBe(200)

      expect(await roles.findOneBy({ id: roleA.id })).toBeNull()
      expect(await assigned()).toEqual([])
      expect(invalidate).toHaveBeenCalledWith(
        expect.stringContaining('INCR'),
        2,
        expect.stringContaining(':generation:'),
        `organization-user:${orgA.id}:member-a`,
      )
    })

    // Runs the concurrent write after the service's assignment delete and before its
    // conditional role delete, inside the first delete transaction.
    function interleaveInDelete(write: () => Promise<unknown>) {
      const real = roles.manager.transaction.bind(roles.manager)
      return jest.spyOn(roles.manager, 'transaction').mockImplementationOnce((async (
        operation: (manager: any) => Promise<unknown>,
      ) =>
        real((manager: any) => {
          const query = manager.query.bind(manager)
          let afterFirstStatement = true
          manager.query = async (...args: Parameters<typeof query>) => {
            const result = await query(...args)
            if (afterFirstStatement) {
              afterFirstStatement = false
              await write()
            }
            return result
          }
          return operation(manager)
        })) as never)
    }

    it('retries when an assignment lands during the delete and invalidates that membership too', async () => {
      await assign('member-a')
      const invalidate = jest.spyOn(redis, 'eval')
      const spy = interleaveInDelete(() => assign('owner-a'))

      expect((await call('delete', roleA.id)).status).toBe(200)

      spy.mockRestore()
      expect(await roles.findOneBy({ id: roleA.id })).toBeNull()
      expect(await assigned()).toEqual([])
      for (const userId of ['member-a', 'owner-a']) {
        expect(invalidate).toHaveBeenCalledWith(
          expect.stringContaining('INCR'),
          2,
          expect.stringContaining(':generation:'),
          `organization-user:${orgA.id}:${userId}`,
        )
      }
    })

    // Resolves once a backend is waiting on a lock for the role delete.
    async function roleDeleteWaiting(db: DataSource) {
      for (let i = 0; i < 100; i++) {
        const waiting = (await db.query(
          `SELECT 1 FROM pg_stat_activity WHERE wait_event_type = 'Lock' AND query LIKE 'DELETE FROM organization_role%'`,
        )) as unknown[]
        if (waiting.length > 0) return
        await new Promise((resolve) => setTimeout(resolve, 50))
      }
      throw new Error('the role delete never waited on the held key share')
    }

    it('retries when an assignment commits while the role delete waits on its key share', async () => {
      await assign('member-a')
      const invalidate = jest.spyOn(redis, 'eval')
      const holder = db.createQueryRunner()
      await holder.connect()
      await holder.startTransaction()
      const spy = interleaveInDelete(async () => {
        // Uncommitted: the role delete blocks on this insert's key share until it commits.
        await holder.query(
          `INSERT INTO organization_role_assignment ("organizationId","userId","roleId") VALUES ($1,$2,$3)`,
          [orgA.id, 'owner-a', roleA.id],
        )
        void roleDeleteWaiting(db).then(() => holder.commitTransaction())
      })

      expect((await call('delete', roleA.id)).status).toBe(200)

      spy.mockRestore()
      await holder.release()
      expect(await roles.findOneBy({ id: roleA.id })).toBeNull()
      expect(await assigned()).toEqual([])
      for (const userId of ['member-a', 'owner-a']) {
        expect(invalidate).toHaveBeenCalledWith(
          expect.stringContaining('INCR'),
          2,
          expect.stringContaining(':generation:'),
          `organization-user:${orgA.id}:${userId}`,
        )
      }
    })
  })

  describe('API keys after a role change', () => {
    const boxes = [Permission.WRITE_BOXES]
    const volumes = [Permission.DELETE_VOLUMES]
    let ops: OrganizationRole

    const addKey = (userId: string, name: string, permissions: Permission[], organizationId = orgA.id) =>
      db.getRepository(ApiKey).save({
        organizationId,
        userId,
        name,
        permissions,
        keyHash: `${userId}-${name}-${organizationId}`,
        createdAt: new Date(),
      })
    const keys = async () => {
      const rows = await db.getRepository(ApiKey).find({ order: { userId: 'ASC', name: 'ASC' } })
      return rows.map(({ userId, name }) => `${userId} ${name}`)
    }
    const revoked = (userId: string, name: string) =>
      redis.values.has(apiKeyRevokedCacheKey(`${userId}-${name}-${orgA.id}`))
    // Leaves `volumes` as what remains of the role, or removes the role.
    const change = (method: 'put' | 'delete', role = roleA) =>
      call(method, role.id, method === 'put' ? { ...initial, permissions: volumes } : undefined)

    beforeEach(async () => {
      ops = await roleService.create(orgA.id, { ...initial, name: 'Ops' })
    })

    it('limits delegated proxy grants to the lifetime of the locked issuer', async () => {
      const keyHash = 'c'.repeat(64)
      const expiresAt = new Date(Date.now() + 60000)
      const permissions = [Permission.WRITE_PROXIES]
      await db.getRepository(ApiKey).save({
        organizationId: orgA.id,
        userId: 'owner-a',
        name: 'issuer',
        permissions,
        keyHash,
        expiresAt,
        createdAt: new Date(),
      })
      const actor = { organizationId: orgA.id, userId: 'owner-a', apiKey: { keyHash } }
      const issue = (end?: Date) => db.transaction((tx) => checkProxyAuthority(tx, actor, permissions, 'issue', end))
      await expect(issue()).rejects.toMatchObject({ status: 403 })
      await expect(issue(new Date(expiresAt.getTime() + 1))).rejects.toMatchObject({ status: 403 })
      await expect(issue(expiresAt)).resolves.toBeUndefined()
      await db.getRepository(ApiKey).delete({ keyHash })
      await expect(issue(expiresAt)).rejects.toMatchObject({ status: 403 })
    })

    it('revokes mixed keys on proxy loss and keeps independent Box keys', async () => {
      const proxyPermissions = [Permission.WRITE_PROXIES]
      const id = roleA.id
      expect((await call('put', id, { ...initial, proxyPermissions })).status).toBe(200)
      await memberships.save({ organizationId: orgA.id, userId: 'member-a', assignedRoles: [{ id }] })
      await addKey('member-a', 'mixed', [...boxes, ...proxyPermissions])
      await addKey('member-a', 'boxes', boxes)
      expect((await call('put', id, initial)).status).toBe(200)
      expect(await keys()).toEqual(['member-a boxes', 'member-a mixed'])
      expect((await call('put', id, { ...initial, proxyPermissions: [] })).status).toBe(200)
      expect(await keys()).toEqual(['member-a boxes'])
      expect(revoked('member-a', 'mixed')).toBe(true)
      expect(revoked('member-a', 'boxes')).toBe(false)
    })

    it.each(['put', 'delete'] as const)(
      'deletes only keys with a permission their member lost on %s',
      async (method) => {
        const { id } = await roleService.create(orgA.id, { ...initial, name: 'Volumes', permissions: volumes })
        await memberships.save([
          { organizationId: orgA.id, userId: 'member-a', assignedRoles: [roleA, { id }] },
          { organizationId: orgA.id, userId: 'member-ops', assignedRoles: [roleA, ops] },
          { organizationId: orgA.id, userId: 'member-other', assignedRoles: [ops] },
          { organizationId: orgA.id, userId: 'owner-a', role: OrganizationMemberRole.OWNER, assignedRoles: [roleA] },
        ])
        await addKey('member-a', 'boxes', boxes)
        await addKey('member-a', 'boxes and volumes', [...boxes, ...volumes])
        await addKey('member-a', 'volumes', volumes)
        await addKey('member-a', 'elsewhere', boxes, orgB.id)
        for (const userId of ['member-ops', 'member-other', 'owner-a']) await addKey(userId, 'boxes', boxes)

        expect((await change(method)).status).toBe(200)

        expect(await keys()).toEqual([
          'member-a elsewhere',
          'member-a volumes',
          'member-ops boxes',
          'member-other boxes',
          'owner-a boxes',
        ])
        expect([revoked('member-a', 'boxes'), revoked('member-a', 'volumes')]).toEqual([true, false])
      },
    )

    it('keeps every key when a role is renamed and gains a permission', async () => {
      await memberships.save({ organizationId: orgA.id, userId: 'member-a', assignedRoles: [roleA] })
      await addKey('member-a', 'boxes', boxes)

      const response = await call('put', roleA.id, { ...initial, name: 'New', permissions: [...boxes, ...volumes] })

      expect(response.status).toBe(200)
      expect(await keys()).toEqual(['member-a boxes'])
    })

    it.each(['put', 'delete'] as const)('changes neither role nor keys when a listener fails on %s', async (method) => {
      await memberships.save({ organizationId: orgA.id, userId: 'member-a', assignedRoles: [roleA] })
      await addKey('member-a', 'boxes', boxes)
      const fail = async () => Promise.reject(new Error('listener failed'))
      events.on(OrganizationEvents.PERMISSIONS_UNASSIGNED, fail)

      const response = await change(method).finally(() => events.off(OrganizationEvents.PERMISSIONS_UNASSIGNED, fail))

      expect(response.status).toBe(500)
      expect(await roles.findOneBy({ id: roleA.id })).toMatchObject(initial)
      expect((await userService.findOne(orgA.id, 'member-a'))?.assignedRoles).toHaveLength(1)
      expect(await keys()).toEqual(['member-a boxes'])
      expect(revoked('member-a', 'boxes')).toBe(false)
    })

    // Without turns, each change would still see the permission in the other role.
    it.each(['put', 'delete'] as const)(
      'deletes the key when both roles lose the permission at once on %s',
      async (method) => {
        await memberships.save({ organizationId: orgA.id, userId: 'member-a', assignedRoles: [roleA, ops] })
        await addKey('member-a', 'boxes', boxes)
        const waiting = async () => {
          for (let i = 0; i < 100; i++) {
            const blocked: unknown[] = await db.query(
              `SELECT 1 FROM pg_stat_activity WHERE wait_event_type = 'Lock' AND query LIKE '%FOR NO KEY UPDATE%'`,
            )
            if (blocked.length) return
            await new Promise((resolve) => setTimeout(resolve, 50))
          }
        }
        let second: ReturnType<typeof change> | undefined
        const real = roles.manager.transaction.bind(roles.manager)
        const spy = jest.spyOn(roles.manager, 'transaction').mockImplementationOnce((async (
          operation: (manager: any) => Promise<unknown>,
        ) =>
          real(async (manager: any) => {
            const result = await operation(manager)
            // The first change is written and not committed.
            second = change(method, ops)
            await Promise.race([second, waiting()])
            return result
          })) as never)

        const first = await change(method)

        spy.mockRestore()
        expect([first.status, (await second)?.status]).toEqual([200, 200])
        expect(await keys()).toEqual([])
      },
    )
  })

  it('keeps proxy grants on legacy updates and clears them on an explicit empty array', async () => {
    const proxyPermissions = [Permission.WRITE_PROXIES, Permission.READ_PROXIES]
    const created = await call('post', undefined, { ...initial, proxyPermissions })
    expect(created.status).toBe(201)
    expect(created.data).toMatchObject({ permissions: initial.permissions, proxyPermissions })
    const roleId = created.data.id
    await memberships.save({ organizationId: orgA.id, userId: 'member-a', assignedRoles: [{ id: roleId }] })

    const updated = await call('put', roleId, changed)
    expect(updated.status).toBe(200)
    expect(updated.data).toMatchObject({ permissions: changed.permissions, proxyPermissions })
    const member = await userService.findOne(orgA.id, 'member-a')
    if (!member) throw new Error('Assigned membership must exist after the role update')
    expect(
      hasOrganizationResourcePermissions({ role: SystemRole.USER, organizationUser: member }, proxyPermissions),
    ).toBe(true)

    const cleared = await call('put', roleId, { ...changed, proxyPermissions: [] })
    expect(cleared.status).toBe(200)
    expect(cleared.data).not.toHaveProperty('proxyPermissions')
    expect((await roles.findOneByOrFail({ id: roleId })).permissions).toEqual(changed.permissions)
  })

  it('allows proxy-only roles and rejects an update that would remove their last grant', async () => {
    expect((await call('post', undefined, { ...initial, proxyPermissions: ['delete:proxies'] })).status).toBe(400)
    const input = { ...initial, permissions: [], proxyPermissions: [Permission.WRITE_PROXIES] }
    const created = await call('post', undefined, input)
    expect(created.status).toBe(201)
    expect(created.data).toMatchObject({ permissions: [], proxyPermissions: input.proxyPermissions })

    const roleId = created.data.id
    expect((await call('put', roleId, { ...input, proxyPermissions: null })).status).toBe(400)
    expect((await call('put', roleId, { ...input, proxyPermissions: [] })).status).toBe(400)
    expect((await roles.findOneByOrFail({ id: roleId })).permissions).toEqual(input.proxyPermissions)
  })

  describe.each(['update', 'delete'] as const)('%s identifiers', (operation) => {
    it.each([
      ['organization', undefined],
      ['organization', null],
      ['role', undefined],
      ['role', null],
    ] as const)('rejects a missing %s identifier (%s) before mutation', async (field, missing) => {
      const before = await roles.find({ order: { id: 'ASC' } })
      const organizationId = field === 'organization' ? (missing as unknown as string) : orgA.id
      const roleId = field === 'role' ? (missing as unknown as string) : roleA.id
      const controller = app.get(OrganizationRoleController)

      const result =
        operation === 'update'
          ? controller.updateRole(organizationId, roleId, changed)
          : controller.delete(organizationId, roleId)
      await expect(result).rejects.toMatchObject({ status: 404 })
      expect(await roles.find({ order: { id: 'ASC' } })).toEqual(before)
    })
  })
})
