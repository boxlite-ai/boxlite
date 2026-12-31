import { ExecutionContext, INestApplication, UnauthorizedException } from '@nestjs/common'
import { Reflector } from '@nestjs/core'
import { Test } from '@nestjs/testing'
import { readFileSync } from 'node:fs'
import { AddressInfo } from 'node:net'
import { join } from 'node:path'
import { CombinedAuthGuard } from '../../auth/combined-auth.guard'
import { RunnerAuthGuard } from '../../auth/runner-auth.guard'
import { ClickHouseService } from '../../clickhouse/clickhouse.service'
import { AuthenticatedRateLimitGuard } from '../../common/guards/authenticated-rate-limit.guard'
import { OrganizationResourceActionGuard } from '../../organization/guards/organization-resource-action.guard'
import { OrganizationMemberRole } from '../../organization/enums/organization-member-role.enum'
import { OrganizationService } from '../../organization/services/organization.service'
import { OrganizationUserService } from '../../organization/services/organization-user.service'
import { SystemRole } from '../../user/enums/system-role.enum'
import { BoxRepository } from '../repositories/box.repository'
import { BoxService } from '../services/box.service'
import { BoxLogController } from './box-log.controller'

describe('BoxLogController', () => {
  let app: INestApplication
  let baseUrl: string

  const boxA = 'BoxA12345678'
  const boxB = 'BoxB12345678'
  const boxOtherRunner = 'BoxC12345678'

  let boxesData = [
    { id: boxA, organizationId: 'org-enabled', runnerId: 'runner-1' },
    { id: boxB, organizationId: 'org-disabled', runnerId: 'runner-1' },
    { id: boxOtherRunner, organizationId: 'org-enabled', runnerId: 'runner-2' },
  ]
  let enabledOrgs = new Set(['org-enabled'])
  let clickhouseConfigured = true

  const boxRepo = {
    find: jest.fn(async ({ where }: any) => {
      const wantedIds = new Set<string>(where.id?.value ?? [])
      return boxesData.filter((b) => b.runnerId === where.runnerId && wantedIds.has(b.id))
    }),
  }

  const boxService = {
    findOneByIdOrName: jest.fn(),
  }

  const orgService = {
    findRuntimeLogsEnabledIds: jest.fn(async (ids: string[]) => new Set(ids.filter((id) => enabledOrgs.has(id)))),
  }

  const clickhouse = {
    isConfigured: jest.fn(() => clickhouseConfigured),
    query: jest.fn(),
  }

  beforeAll(async () => {
    const module = await Test.createTestingModule({
      controllers: [BoxLogController],
      providers: [
        { provide: BoxRepository, useValue: boxRepo },
        { provide: BoxService, useValue: boxService },
        { provide: OrganizationService, useValue: orgService },
        { provide: ClickHouseService, useValue: clickhouse },
      ],
    })
      .overrideGuard(CombinedAuthGuard)
      .useValue({
        canActivate(ctx: ExecutionContext) {
          const req = ctx.switchToHttp().getRequest()
          const runnerId = req.headers['x-test-runner-id']
          const orgId = req.headers['x-test-org-id']
          if (!runnerId && !orgId) throw new UnauthorizedException()
          if (runnerId) {
            req.user = { runnerId }
            req.runnerContext = { runnerId }
          }
          if (orgId) {
            req.user = { organizationId: orgId }
          }
          return true
        },
      })
      .overrideGuard(RunnerAuthGuard)
      .useValue({ canActivate: () => true })
      .overrideGuard(OrganizationResourceActionGuard)
      .useValue({ canActivate: () => true })
      .overrideGuard(AuthenticatedRateLimitGuard)
      .useValue({ canActivate: () => true })
      .compile()

    app = module.createNestApplication()
    app.setGlobalPrefix('api')
    await app.listen(0)
    baseUrl = `http://127.0.0.1:${(app.getHttpServer().address() as AddressInfo).port}/api`
  })

  afterAll(async () => app?.close())

  beforeEach(() => {
    jest.clearAllMocks()
    enabledOrgs = new Set(['org-enabled'])
    clickhouseConfigured = true
    boxesData = [
      { id: boxA, organizationId: 'org-enabled', runnerId: 'runner-1' },
      { id: boxB, organizationId: 'org-disabled', runnerId: 'runner-1' },
      { id: boxOtherRunner, organizationId: 'org-enabled', runnerId: 'runner-2' },
    ]
    boxService.findOneByIdOrName.mockResolvedValue({ id: boxA, organizationId: 'org-enabled' })
    clickhouse.query.mockResolvedValue([])
  })

  const postOwners = (body: unknown, runnerId: string | undefined = 'runner-1') =>
    fetch(`${baseUrl}/runners/me/box-log-owners`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json', ...(runnerId ? { 'x-test-runner-id': runnerId } : {}) },
      body: JSON.stringify(body),
    })

  const getLogs = (boxRef: string, query = '', orgId: string | undefined = 'org-enabled') =>
    fetch(`${baseUrl}/box/${encodeURIComponent(boxRef)}/logs${query ? `?${query}` : ''}`, {
      headers: orgId ? { 'x-test-org-id': orgId } : {},
    })

  describe('POST /runners/me/box-log-owners', () => {
    it('returns authoritative organizationId only for owned boxes with runtime logs enabled', async () => {
      const res = await postOwners([boxA, boxB, boxOtherRunner])
      expect(res.status).toBe(200)
      expect(await res.json()).toEqual({ [boxA]: { organizationId: 'org-enabled' } })
    })

    it('immediately drops boxes when organization disables runtime logs', async () => {
      enabledOrgs = new Set()
      const res = await postOwners([boxA])
      expect(res.status).toBe(200)
      expect(await res.json()).toEqual({})
    })

    it('rejects unauthenticated and invalid payloads', async () => {
      expect((await postOwners([boxA], '')).status).toBe(401)
      expect((await postOwners([])).status).toBe(400)
      expect((await postOwners('not-an-array')).status).toBe(400)
    })
  })

  describe('GET /box/:boxIdOrName/logs', () => {
    it('binds tenant, canonical box ID, filters, reverses newest rows into chronological order, and sets hasMore', async () => {
      const now = Date.now()
      const from = now - 60_000
      clickhouse.query.mockResolvedValue([
        { timestamp_ms: now - 1_000, source: 'exec', stream: 'stderr', execution_id: 'exec-1', body: 'third' },
        { timestamp_ms: now - 2_000, source: 'exec', stream: 'stderr', execution_id: 'exec-1', body: 'second' },
        { timestamp_ms: now - 3_000, source: 'exec', stream: 'stderr', execution_id: 'exec-1', body: 'first' },
      ])

      const res = await getLogs(
        'web-api',
        `from=${from}&to=${now}&source=exec&stream=stderr&executionId=exec-1&limit=2`,
      )
      expect(res.status).toBe(200)
      expect(res.headers.get('cache-control')).toBe('private, no-store')
      expect(await res.json()).toEqual({
        items: [
          {
            timestamp: new Date(now - 2_000).toISOString(),
            source: 'exec',
            stream: 'stderr',
            executionId: 'exec-1',
            body: 'second',
          },
          {
            timestamp: new Date(now - 1_000).toISOString(),
            source: 'exec',
            stream: 'stderr',
            executionId: 'exec-1',
            body: 'third',
          },
        ],
        hasMore: true,
      })

      expect(clickhouse.query).toHaveBeenCalledWith(expect.stringContaining('otel.box_log'), {
        org: 'org-enabled',
        box: boxA,
        from_ms: from,
        to_ms: now,
        source: 'exec',
        stream: 'stderr',
        execution_id: 'exec-1',
        fetch_limit: 3,
      })
    })

    it('rejects invalid time ranges, source, stream, executionId, limit, empty strings, and duplicate array params', async () => {
      const now = Date.now()
      expect((await getLogs(boxA, `from=${now}&to=${now - 1}`)).status).toBe(400)
      expect((await getLogs(boxA, `from=${now - 4 * 86_400_000}&to=${now}`)).status).toBe(400)
      expect((await getLogs(boxA, `from=${now - 1000}&to=${now}&source=tty`)).status).toBe(400)
      expect((await getLogs(boxA, `from=${now - 1000}&to=${now}&stream=stdin`)).status).toBe(400)
      expect((await getLogs(boxA, `from=${now - 1000}&to=${now}&executionId=${'x'.repeat(129)}`)).status).toBe(400)
      expect((await getLogs(boxA, `from=${now - 1000}&to=${now}&limit=501`)).status).toBe(400)
      expect((await getLogs(boxA, `from=${now - 1000}&to=${now}&limit=0`)).status).toBe(400)
      expect((await getLogs(boxA, 'from=')).status).toBe(400)
      expect((await getLogs(boxA, 'to=')).status).toBe(400)
      expect((await getLogs(boxA, 'limit=')).status).toBe(400)
      expect((await getLogs(boxA, `from=${now - 1000}&from=${now - 500}&to=${now}`)).status).toBe(400)
      expect((await getLogs(boxA, 'source=main&source=exec')).status).toBe(400)
      expect((await getLogs(boxA, 'stream=stdout&stream=stderr')).status).toBe(400)
      expect((await getLogs(boxA, 'executionId=a&executionId=b')).status).toBe(400)
      expect((await getLogs(boxA, 'limit=10&limit=20')).status).toBe(400)
      expect(clickhouse.query).not.toHaveBeenCalled()
    })

    it('matches all SQL bind parameters and columns with the ClickHouse box_log DDL', () => {
      const sql = readFileSync(join(__dirname, '../../assets/box-runtime-logs.sql'), 'utf8')
      const ddl = readFileSync(join(__dirname, '../../../../infra/clickhouse/box-log.sql'), 'utf8')
      for (const param of [
        '{org:String}',
        '{box:String}',
        '{from_ms:Int64}',
        '{to_ms:Int64}',
        '{source:String}',
        '{stream:String}',
        '{execution_id:String}',
        '{fetch_limit:UInt16}',
      ]) {
        expect(sql).toContain(param)
      }
      for (const col of ['organization_id', 'box_id', 'timestamp', 'source', 'stream', 'execution_id', 'body']) {
        expect(sql).toContain(col)
        expect(ddl).toContain(col)
      }
      expect(ddl).toContain("DateTime64(9, 'UTC')")
      expect(sql).toContain('timestamp < fromUnixTimestamp64Milli({to_ms:Int64} + 1)')
      expect(sql).toContain('timestamp > now64(9) - INTERVAL 3 DAY')
    })

    it('enforces real OrganizationResourceActionGuard membership and blocks runner credentials', async () => {
      const realGuardOrgService = {
        findOne: jest.fn(async (id: string) => (id === 'org-enabled' ? { id: 'org-enabled', suspended: false } : null)),
        assertOrganizationIsNotSuspended: jest.fn(),
        findRuntimeLogsEnabledIds: orgService.findRuntimeLogsEnabledIds,
      }
      const realGuardOrgUserService = {
        findOneCached: jest.fn(async (orgId: string, userId: string) =>
          orgId === 'org-enabled' && userId === 'member-1'
            ? { organizationId: orgId, userId, role: OrganizationMemberRole.MEMBER, assignedRoles: [] }
            : null,
        ),
      }
      const guardModule = await Test.createTestingModule({
        controllers: [BoxLogController],
        providers: [
          Reflector,
          OrganizationResourceActionGuard,
          {
            provide: 'default_IORedisModuleConnectionToken',
            useValue: { get: jest.fn(async () => null), set: jest.fn(async () => 'OK'), eval: jest.fn(async () => 1) },
          },
          { provide: BoxRepository, useValue: boxRepo },
          { provide: BoxService, useValue: boxService },
          { provide: OrganizationService, useValue: realGuardOrgService },
          { provide: OrganizationUserService, useValue: realGuardOrgUserService },
          { provide: ClickHouseService, useValue: clickhouse },
        ],
      })
        .overrideGuard(CombinedAuthGuard)
        .useValue({
          canActivate(ctx: ExecutionContext) {
            const req = ctx.switchToHttp().getRequest()
            const kind = req.headers['x-test-actor']
            const orgId = req.headers['x-boxlite-organization-id']
            if (kind === 'member') {
              req.user = { userId: 'member-1', role: SystemRole.USER, organizationId: orgId }
            } else if (kind === 'outsider') {
              req.user = { userId: 'outsider-1', role: SystemRole.USER, organizationId: orgId }
            } else if (kind === 'runner') {
              req.user = { runnerId: 'runner-1', role: 'runner' }
            } else {
              throw new UnauthorizedException()
            }
            return true
          },
        })
        .overrideGuard(RunnerAuthGuard)
        .useValue({ canActivate: () => true })
        .overrideGuard(AuthenticatedRateLimitGuard)
        .useValue({ canActivate: () => true })
        .compile()

      const guardApp = guardModule.createNestApplication()
      guardApp.setGlobalPrefix('api')
      await guardApp.listen(0)
      const guardUrl = `http://127.0.0.1:${(guardApp.getHttpServer().address() as AddressInfo).port}/api`
      try {
        const call = (actor: string, orgHeader?: string) =>
          fetch(`${guardUrl}/box/${boxA}/logs`, {
            headers: {
              'x-test-actor': actor,
              ...(orgHeader ? { 'x-boxlite-organization-id': orgHeader } : {}),
            },
          })

        expect((await call('member', 'org-enabled')).status).toBe(200)
        expect((await call('outsider', 'org-enabled')).status).toBe(403)
        expect((await call('runner', 'org-enabled')).status).toBe(403)
        expect(clickhouse.query).toHaveBeenCalledTimes(1)
      } finally {
        await guardApp.close()
      }
    })

    it('fails closed when unauthenticated, ClickHouse disabled, org not allowlisted, or box belongs to another org', async () => {
      expect((await getLogs(boxA, '', '')).status).toBe(401)

      clickhouseConfigured = false
      expect((await getLogs(boxA)).status).toBe(503)
      clickhouseConfigured = true

      expect((await getLogs(boxB, '', 'org-disabled')).status).toBe(403)

      boxService.findOneByIdOrName.mockResolvedValueOnce({ id: boxA, organizationId: 'foreign-org' })
      expect((await getLogs(boxA)).status).toBe(403)

      expect(clickhouse.query).not.toHaveBeenCalled()
    })
  })
})
