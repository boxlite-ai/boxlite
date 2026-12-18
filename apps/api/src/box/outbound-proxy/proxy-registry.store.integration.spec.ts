import { randomBytes, randomUUID } from 'node:crypto'
import { AddressInfo } from 'node:net'
import { Writable } from 'node:stream'
import { getRedisConnectionToken } from '@nestjs-modules/ioredis'
import { ExecutionContext, INestApplication } from '@nestjs/common'
import { Reflector } from '@nestjs/core'
import { Test } from '@nestjs/testing'
import { logs } from '@opentelemetry/api-logs'
import { InMemoryLogRecordExporter, LoggerProvider, SimpleLogRecordProcessor } from '@opentelemetry/sdk-logs'
import { Logger as PinoLogger, LoggerErrorInterceptor, LoggerModule } from 'nestjs-pino'
import { DataSource } from 'typeorm'
import { AuditAction } from '../../audit/enums/audit-action.enum'
import { AuditInterceptor } from '../../audit/interceptors/audit.interceptor'
import { AuditService } from '../../audit/services/audit.service'
import { CombinedAuthGuard } from '../../auth/combined-auth.guard'
import { BoxliteOutboundProxyController } from '../../boxlite-rest/boxlite-outbound-proxy.controller'
import { AuthenticatedRateLimitGuard } from '../../common/guards/authenticated-rate-limit.guard'
import { getPinoRequestOptions } from '../../common/utils/pino.util'
import { useApiBodyParsers } from '../../mcp/mcp-body'
import { IndexBoxOrganizationForProxy1795000000000 } from '../../migrations/pre-deploy/1795000000000-index-box-organization-for-proxy-migration'
import { AddOutboundProxyRegistry1795000001000 } from '../../migrations/pre-deploy/1795000001000-add-outbound-proxy-registry-migration'
import { checkProxyAuthority, ProxyActor } from '../../organization/proxy-authority'
import { ApiKey } from '../../api-key/api-key.entity'
import { ApiKeyService } from '../../api-key/api-key.service'
import { Context } from '../../common/context/context'
import { RequestReplayInterceptor } from '../../boxlite-rest/request-replay.interceptor'
import { OrganizationMemberRole } from '../../organization/enums/organization-member-role.enum'
import { OrganizationResourcePermission } from '../../organization/enums/organization-resource-permission.enum'
import { OrganizationService } from '../../organization/services/organization.service'
import { OrganizationUserService } from '../../organization/services/organization-user.service'
import { SystemRole } from '../../user/enums/system-role.enum'
import { ProxyCredentialCipher } from './proxy-credential-cipher'
import { proxyCreate, proxyPatch } from './proxy-registration.input'
import { ProxyRegistryStore } from './proxy-registry.store'

// Jest bypasses the module loader hook that installs PinoInstrumentation in the API process.
jest.mock('pino', () => {
  const { PinoInstrumentation } = jest.requireActual('@opentelemetry/instrumentation-pino')
  const [pino] = new PinoInstrumentation().getModuleDefinitions()
  return pino.patch(jest.requireActual('pino'), jest.requireActual('pino/package.json').version)
})

const describeWithDb = process.env.DB_HOST ? describe : describe.skip
const schema = `proxy_registry_${process.pid}_${randomUUID().replaceAll('-', '')}`
const org = randomUUID()
const otherOrg = randomUUID()
const owner = {
  organizationId: org,
  boxId: 'box-one',
  runnerId: 'runner-one',
  runtimeEpoch: 'epoch-one',
  attemptId: 'attempt-one',
}
const credential = { username: 'test-user', password: 'test-password-not-a-log-field' }
const registration = { name: 'build-egress', url: 'HTTPS://PROXY.EXAMPLE.COM:443/', credential }
const keyA = randomBytes(32).toString('base64')
const keyB = randomBytes(32).toString('base64')

describeWithDb('outbound proxy registry (PostgreSQL)', () => {
  let db: DataSource
  let store: ProxyRegistryStore
  let cipher: ProxyCredentialCipher

  beforeAll(async () => {
    db = await new DataSource({
      type: 'postgres',
      host: process.env.DB_HOST,
      port: Number(process.env.DB_PORT ?? 5432),
      username: process.env.DB_USERNAME,
      password: process.env.DB_PASSWORD,
      database: process.env.DB_DATABASE,
      entities: [ApiKey],
      extra: { options: `-c search_path=${schema}` },
    }).initialize()
    await db.query(`CREATE SCHEMA "${schema}"`)
    await db.query('CREATE TABLE organization (id uuid PRIMARY KEY)')
    await db.query('CREATE TABLE checkpoint ("organizationId" uuid, environment jsonb)')
    await db.query('CREATE TABLE box (id varchar PRIMARY KEY, "organizationId" uuid NOT NULL, "runnerId" varchar)')
    await db.query('INSERT INTO organization VALUES ($1), ($2)', [org, otherOrg])
    await db.query('INSERT INTO box VALUES ($1, $2, $3)', [owner.boxId, org, owner.runnerId])
    await db.query(`
      ALTER TABLE organization ADD COLUMN app_hosting_permissions text[] DEFAULT '{}';
      CREATE TABLE "user" (id text PRIMARY KEY);
      CREATE TABLE organization_user ("organizationId" uuid, "userId" text, role text);
      CREATE TABLE organization_role_assignment ("organizationId" uuid, "userId" text, "roleId" uuid);
      CREATE TABLE organization_role (id uuid, "organizationId" uuid, "isGlobal" boolean DEFAULT false, permissions text[]);
      CREATE TABLE api_key (
        "organizationId" uuid, "userId" text, name text, "keyHash" text UNIQUE,
        "keyPrefix" text, "keySuffix" text, permissions text[], "createdAt" timestamptz,
        "lastUsedAt" timestamptz, "expiresAt" timestamptz, PRIMARY KEY ("organizationId","userId",name)
      );
    `)
    for (const tenant of [org, otherOrg]) {
      for (const [access, permission] of Object.entries({
        reader: 'read:proxies',
        operator: 'write:boxes',
        writer: 'write:proxies',
        deleter: 'delete:proxies',
        member: 'read:images',
      })) {
        const id = `${tenant}/${access}`
        const role = randomUUID()
        await db.query('INSERT INTO "user" VALUES ($1)', [id])
        await db.query('INSERT INTO organization_user VALUES ($1,$2,$3)', [tenant, id, OrganizationMemberRole.MEMBER])
        await db.query('INSERT INTO organization_role_assignment VALUES ($1,$2,$3)', [tenant, id, role])
        await db.query('INSERT INTO organization_role (id,"organizationId",permissions) VALUES ($1,$2,$3)', [
          role,
          tenant,
          [permission],
        ])
      }
    }
    const migration = db.createQueryRunner()
    try {
      await new IndexBoxOrganizationForProxy1795000000000().up(migration)
      await new AddOutboundProxyRegistry1795000001000().up(migration)
    } finally {
      await migration.release()
    }
  })

  afterAll(async () => {
    if (!db?.isInitialized) return
    await db.query(`DROP SCHEMA IF EXISTS "${schema}" CASCADE`)
    await db.destroy()
  })

  beforeEach(async () => {
    await db.query('TRUNCATE checkpoint, outbound_proxy_registration, outbound_proxy_key CASCADE')
    await db.query('INSERT INTO outbound_proxy_key_selector DEFAULT VALUES')
    cipher = new ProxyCredentialCipher(JSON.stringify({ a: keyA, b: keyB }))
    store = new ProxyRegistryStore(db, cipher)
    await new ProxyRegistryStore(db, new ProxyCredentialCipher(JSON.stringify({ a: keyA }))).onModuleInit()
  })

  it('locks issuance against role edits and rechecks the parent and child on the primary', async () => {
    const userId = randomUUID()
    const roleId = randomUUID()
    const parent = { keyHash: 'f'.repeat(64) }
    const permission = OrganizationResourcePermission.WRITE_PROXIES
    const ctx = Context.user({ userId, authMethod: 'api_key' })
    const keys = new ApiKeyService(
      db.getRepository(ApiKey),
      {} as never,
      {} as never,
      {
        getOrThrow: () => 'blk',
        get: () => false,
      } as never,
    )
    const issue = (name: string) =>
      keys.createApiKey(org, userId, name, [permission], ctx, undefined, undefined, parent)
    await db.query('INSERT INTO "user" VALUES ($1)', [userId])
    await db.query('INSERT INTO organization_user VALUES ($1,$2,$3)', [org, userId, 'member'])
    await db.query('INSERT INTO organization_role_assignment VALUES ($1,$2,$3)', [org, userId, roleId])
    await db.query('INSERT INTO organization_role (id,"organizationId",permissions) VALUES ($1,$2,$3)', [
      roleId,
      org,
      [permission],
    ])
    await db.query(
      'INSERT INTO api_key ("organizationId","userId",name,"keyHash",permissions) VALUES ($1,$2,$3,$4,$5)',
      [org, userId, 'parent', parent.keyHash, [permission]],
    )
    const { apiKey } = await issue('child')
    const access = () =>
      db.transaction((tx) => checkProxyAuthority(tx, { userId, organizationId: org, apiKey }, [permission], 'use'))
    await access()
    const editor = db.createQueryRunner()
    try {
      await editor.startTransaction()
      await editor.query('UPDATE organization_role SET permissions=$1 WHERE id=$2', [[], roleId])
      const blocked = issue('during-edit').then(
        () => 'issued',
        (error) => error.status,
      )
      const deadline = Date.now() + 3000
      let waiting = false
      while (Date.now() < deadline && !waiting) {
        const [row] = await editor.query(`SELECT EXISTS (
          SELECT 1 FROM pg_locks WHERE NOT granted AND pg_backend_pid() = ANY(pg_blocking_pids(pid))
        ) AS waiting`)
        waiting = row.waiting
        if (!waiting) await new Promise((resolve) => setTimeout(resolve, 10))
      }
      await editor.commitTransaction()
      expect(await blocked).toBe(403)
      expect(waiting).toBe(true)
    } finally {
      if (editor.isTransactionActive) await editor.rollbackTransaction()
      await editor.release()
    }
    await expect(access()).rejects.toMatchObject({ status: 403 })
    await db.query('UPDATE organization_role SET permissions=$1 WHERE id=$2', [[permission], roleId])
    await access()
    const secondRole = randomUUID()
    await db.query('INSERT INTO organization_role (id,"organizationId",permissions) VALUES ($1,$2,$3)', [
      secondRole,
      org,
      [permission],
    ])
    await db.query('INSERT INTO organization_role_assignment VALUES ($1,$2,$3)', [org, userId, secondRole])
    await db.query('DELETE FROM organization_role_assignment WHERE "roleId"=$1', [roleId])
    await db.query('DELETE FROM organization_role WHERE id=$1', [roleId])
    await access()
    await db.query('UPDATE api_key SET permissions=$1 WHERE "keyHash"=$2', [[], apiKey.keyHash])
    await expect(access()).rejects.toMatchObject({ status: 403 })
    await db.query('UPDATE api_key SET permissions=$1 WHERE "keyHash"=$2', [[permission], apiKey.keyHash])
    await access()
    await db.query('UPDATE api_key SET "expiresAt"=now() WHERE "keyHash"=$1', [parent.keyHash])
    await expect(issue('expired')).rejects.toMatchObject({ status: 403 })
    await db.query('DELETE FROM organization_user WHERE "userId"=$1', [userId])
    await expect(access()).rejects.toMatchObject({ status: 403 })
    expect(await db.query('SELECT name FROM api_key WHERE "userId"=$1 ORDER BY name', [userId])).toEqual([
      { name: 'child' },
      { name: 'parent' },
    ])
  })

  it('allows a first scoped key from an owner session without giving the session registry access', async () => {
    const userId = randomUUID()
    const permission = OrganizationResourcePermission.READ_PROXIES
    await db.query('INSERT INTO "user" VALUES ($1)', [userId])
    await db.query('INSERT INTO organization_user VALUES ($1,$2,$3)', [org, userId, 'owner'])
    const actor = { userId, organizationId: org }
    await expect(db.transaction((tx) => checkProxyAuthority(tx, actor, [permission], 'use'))).rejects.toMatchObject({
      status: 403,
    })
    const keys = new ApiKeyService(
      db.getRepository(ApiKey),
      {} as never,
      {} as never,
      {
        getOrThrow: () => 'blk',
        get: () => false,
      } as never,
    )
    const { apiKey } = await keys.createApiKey(
      org,
      userId,
      'first',
      [permission],
      Context.user({ userId, authMethod: 'jwt' }),
    )
    await db.transaction((tx) => checkProxyAuthority(tx, { ...actor, apiKey }, [permission], 'use'))
    await expect(
      db.transaction((tx) =>
        checkProxyAuthority(tx, { ...actor, apiKey }, [OrganizationResourcePermission.DELETE_PROXIES], 'use'),
      ),
    ).rejects.toMatchObject({ status: 403 })
  })

  it('checks retained and pending work on the primary without activating or deleting keys', async () => {
    await create()
    await store.reserveReference(owner, registration.name)
    const keyless = new ProxyRegistryStore(db, new ProxyCredentialCipher(undefined))
    await keyless.checkDeployment()
    await store.checkDeployment()
    expect(await store.rotation()).toEqual({ writer: 'a', candidate: 'b' })
    const incomplete = new ProxyRegistryStore(db, new ProxyCredentialCipher(JSON.stringify({ b: keyB })))
    await expect(incomplete.checkDeployment()).rejects.toMatchObject({ status: 503 })
    await db.query('UPDATE outbound_proxy_key_selector SET key_id = NULL')
    await expect(keyless.checkDeployment()).rejects.toMatchObject({ status: 503 })
    await expect(store.checkDeployment()).rejects.toMatchObject({ status: 503 })
  })

  it('admits incompatible rollback only on an unused keyless primary with a selector', async () => {
    const keyless = new ProxyRegistryStore(db, new ProxyCredentialCipher(undefined))
    await expect(keyless.assertUnusedForRollback()).rejects.toMatchObject({ status: 503 })
    await db.query('UPDATE outbound_proxy_key_selector SET key_id = NULL')
    await expect(keyless.assertUnusedForRollback()).rejects.toMatchObject({ status: 503 })
    await db.query('DELETE FROM outbound_proxy_key')
    await expect(store.assertUnusedForRollback()).rejects.toMatchObject({ status: 503 })
    await expect(keyless.assertUnusedForRollback()).resolves.toBeUndefined()
    await db.query('DELETE FROM outbound_proxy_key_selector')
    await expect(keyless.assertUnusedForRollback()).rejects.toMatchObject({ status: 503 })
    expect(await db.query('SELECT * FROM outbound_proxy_key_selector')).toEqual([])
  })

  it('uses one active writer when two replicas initialize a fresh registry', async () => {
    await db.query('TRUNCATE outbound_proxy_registration, outbound_proxy_key CASCADE')
    await db.query('INSERT INTO outbound_proxy_key_selector DEFAULT VALUES')
    const replica = () => new ProxyRegistryStore(db, new ProxyCredentialCipher(JSON.stringify({ a: keyA })))
    await Promise.all([replica().onModuleInit(), replica().onModuleInit()])
    expect(await db.query('SELECT key_id FROM outbound_proxy_key_selector')).toEqual([{ key_id: 'a' }])
    await expect(replica().create(org, proxyCreate(registration))).resolves.toMatchObject({
      credential_configured: true,
    })
  })

  it.each(['passwordless registration', 'checkpoint'])(
    'refuses to seed a missing writer over a retained %s',
    async (kind) => {
      await store.create(org, proxyCreate({ name: registration.name, url: registration.url }))
      if (kind === 'checkpoint') {
        const [entry] = await db.query('SELECT id FROM outbound_proxy_registration WHERE organization_id = $1', [org])
        await db.query('INSERT INTO checkpoint VALUES ($1, $2)', [
          org,
          { outboundProxy: { registrationId: entry.id, revision: 1 } },
        ])
        await db.query('TRUNCATE outbound_proxy_registration CASCADE')
      }
      await db.query('UPDATE outbound_proxy_key_selector SET key_id = NULL')
      await db.query('DELETE FROM outbound_proxy_key')
      const keyless = new ProxyRegistryStore(db, new ProxyCredentialCipher(undefined))
      await expect(keyless.assertUnusedForRollback()).rejects.toMatchObject({ status: 503 })
      const replica = new ProxyRegistryStore(db, new ProxyCredentialCipher(JSON.stringify({ b: keyB })))
      await expect(replica.onModuleInit()).rejects.toMatchObject({ status: 503 })
      expect(await db.query('SELECT key_id FROM outbound_proxy_key_selector')).toEqual([{ key_id: null }])
      expect(await db.query('SELECT id FROM outbound_proxy_key')).toEqual([])
    },
  )

  it('rejects an ambiguous fresh ring without selecting a key', async () => {
    await db.query('TRUNCATE outbound_proxy_registration, outbound_proxy_key CASCADE')
    await db.query('INSERT INTO outbound_proxy_key_selector DEFAULT VALUES')
    await expect(store.onModuleInit()).rejects.toMatchObject({ status: 503 })
    expect(await db.query('SELECT key_id FROM outbound_proxy_key_selector')).toEqual([{ key_id: null }])
  })

  it('does not accept registry requests without keys', async () => {
    const inactive = new ProxyRegistryStore(db, new ProxyCredentialCipher(undefined))
    await inactive.onModuleInit()
    await expect(inactive.list(org)).rejects.toMatchObject({ status: 503 })
  })

  it.each(['a', '\\u0061'])('rejects duplicate decoded key IDs (%s)', (name) => {
    const ring = `{"a":"${keyA}","${name}":"${keyB}"}`
    expect(() => new ProxyCredentialCipher(ring)).toThrow('Invalid outbound proxy key ring configuration')
  })

  it.each(['', '{}', '[]', 'null', 'bad-json'])('rejects invalid explicit keyring %j', (raw) => {
    expect(() => new ProxyCredentialCipher(raw)).toThrow('Invalid outbound proxy key ring configuration')
  })

  async function create() {
    return store.create(org, proxyCreate(registration))
  }

  it('returns only redacted metadata and scopes all operations to the organization', async () => {
    const created = await create()
    expect(created).toEqual({
      registration_id: expect.any(String),
      name: registration.name,
      url: 'https://proxy.example.com',
      revision: 1,
      credential_configured: true,
    })
    expect(await store.list(org)).toEqual([created])
    expect(await store.get(org, registration.name)).toEqual(created)
    expect(await store.list(otherOrg)).toEqual([])
    await expect(store.get(otherOrg, registration.name)).rejects.toMatchObject({ status: 404 })
    await expect(store.update(otherOrg, registration.name, { credential: null })).rejects.toMatchObject({ status: 404 })
    await expect(store.remove(otherOrg, registration.name)).rejects.toMatchObject({ status: 404 })
    await expect(
      store.reserveReference({ ...owner, organizationId: otherOrg }, registration.name),
    ).rejects.toMatchObject({ status: 404 })
    await expect(create()).rejects.toMatchObject({ status: 409, message: 'Proxy name already exists' })
    await store.create(otherOrg, proxyCreate({ ...registration, credential: null }))
    await store.remove(org, registration.name)
    expect(await store.list(org)).toEqual([])
    expect(await store.list(otherOrg)).toHaveLength(1)
  })

  it('enforces HTTP scopes and redacts credentials from responses, logs, audits and OTLP records', async () => {
    const createLog = jest.fn().mockResolvedValue({ id: randomUUID() })
    const updateLog = jest.fn().mockResolvedValue(undefined)
    const responses: string[] = []
    const ndjson: string[] = []
    const logStream = new Writable({
      write: (chunk, _encoding, done) => {
        ndjson.push(chunk.toString())
        done()
      },
    })
    const exporter = new InMemoryLogRecordExporter()
    const loggerProvider = new LoggerProvider({ processors: [new SimpleLogRecordProcessor(exporter)] })
    logs.setGlobalLoggerProvider(loggerProvider)
    const context = await Test.createTestingModule({
      imports: [LoggerModule.forRoot({ pinoHttp: [getPinoRequestOptions(true, 'info'), logStream] })],
      controllers: [BoxliteOutboundProxyController],
      providers: [
        { provide: ProxyRegistryStore, useValue: store },
        { provide: OrganizationService, useValue: { findOne: async (id: string) => ({ id }) } },
        {
          provide: OrganizationUserService,
          useValue: {
            findOneCached: async () => ({ role: OrganizationMemberRole.OWNER, assignedRoles: [] }),
            assertProxyAccess: (actor: ProxyActor, permissions: OrganizationResourcePermission[]) =>
              db.transaction((tx) => checkProxyAuthority(tx, actor, permissions, 'use')),
          },
        },
        { provide: getRedisConnectionToken(), useValue: { get: async () => null, set: async () => 'OK' } },
      ],
    })
      .overrideGuard(CombinedAuthGuard)
      .useValue({
        canActivate: (execution: ExecutionContext) => {
          const req = execution.switchToHttp().getRequest()
          const tenant = req.headers['x-test-organization'] ?? org
          req.user = {
            userId: `${tenant}/${req.headers['x-test-access'] ?? 'member'}`,
            organizationId: tenant,
            role: SystemRole.USER,
          }
          return true
        },
      })
      .overrideGuard(AuthenticatedRateLimitGuard)
      .useValue({ canActivate: () => true })
      .compile()
    const app: INestApplication = context.createNestApplication({ bodyParser: false, bufferLogs: true })
    app.useLogger(app.get(PinoLogger))
    app.setGlobalPrefix('api')
    useApiBodyParsers(app)
    const session = jest.fn(async () => ({
      response: { status: 200, headers: { 'x-prior': 'old' }, body: '{"url":"private"}' },
    }))
    app.useGlobalInterceptors(
      new RequestReplayInterceptor({ session } as never),
      new LoggerErrorInterceptor(),
      new AuditInterceptor(app.get(Reflector), { createLog, updateLog } as unknown as AuditService),
    )

    try {
      await app.listen(0, '127.0.0.1')
      const { port } = app.getHttpServer().address() as AddressInfo
      const request = async (path: string, init?: RequestInit) => {
        const response = await fetch(`http://127.0.0.1:${port}/api/v1${path}`, init)
        responses.push(await response.clone().text())
        return response
      }
      const write = (access: string, body = JSON.stringify(registration)): RequestInit => ({
        method: 'POST',
        headers: { 'content-type': 'application/json', 'x-test-access': access },
        body,
      })
      expect((await request('/proxies', write('member'))).status).toBe(403)
      const created = await request(`/${org}/proxies`, write('writer'))
      expect(created.status).toBe(201)
      expect(await created.json()).toEqual({
        registration_id: expect.any(String),
        name: registration.name,
        url: 'https://proxy.example.com',
        revision: 1,
        credential_configured: true,
      })
      for (const access of ['member', 'operator', 'writer', 'deleter']) {
        const headers = { 'x-test-access': access }
        expect((await request('/proxies', { headers })).status).toBe(403)
        expect((await request(`/proxies/${registration.name}`, { headers })).status).toBe(403)
      }
      const reader = { headers: { 'x-test-access': 'reader' } }
      expect(await (await request('/proxies', reader)).json()).toMatchObject({ proxies: [{ name: registration.name }] })
      expect(await (await request(`/${org}/proxies/${registration.name}`, reader)).json()).toMatchObject({
        name: registration.name,
        url: 'https://proxy.example.com',
      })
      expect((await request('/proxies', write('reader'))).status).toBe(403)
      expect((await request(`/proxies/${registration.name}`, { ...reader, method: 'DELETE' })).status).toBe(403)
      expect(
        (
          await request('/proxies/build-egress', {
            method: 'PATCH',
            headers: { 'content-type': 'application/json', 'x-test-access': 'writer' },
            body: JSON.stringify({ credential: null }),
          })
        ).status,
      ).toBe(200)
      expect((await request(`/${otherOrg}/proxies`)).status).toBe(403)
      expect(
        (await request('/proxies/build-egress', { headers: { ...reader.headers, 'x-test-organization': otherOrg } }))
          .status,
      ).toBe(404)
      const invalid = await request(
        '/proxies',
        write(
          'writer',
          JSON.stringify({
            ...registration,
            url: `https://${credential.password}@proxy.example.com`,
          }),
        ),
      )
      expect(invalid.status).toBe(400)
      expect(await invalid.text()).not.toContain(credential.password)
      const seal = jest.spyOn(cipher, 'seal').mockImplementationOnce(() => {
        throw new Error(`Crypto failure with ${credential.username} ${credential.password}`)
      })
      try {
        const failed = await request('/proxies', write('writer'))
        expect(failed.status).toBe(503)
        expect(await failed.json()).toMatchObject({ message: 'Proxy registry unavailable' })
        expect(seal).toHaveBeenCalledTimes(1)
      } finally {
        seal.mockRestore()
      }
      for (const prefix of ['', `/${org}`]) {
        const malformed = await request(`${prefix}/proxies`, write('writer', `{"password":"${credential.password}"`))
        expect(malformed.status).toBe(400)
        expect(await malformed.text()).not.toContain(credential.password)
        expect((await request(`${prefix}/proxies`, write('writer', 'x'.repeat(103000)))).status).toBe(413)
        const wrongType = await request(`${prefix}/proxies/build-egress`, {
          method: 'PATCH',
          headers: { 'content-type': 'text/plain' },
          body: credential.password,
        })
        expect(wrongType.status).toBe(415)
        expect(await wrongType.text()).not.toContain(credential.password)
        const wrongEncoding = await request(`${prefix}/proxies`, {
          method: 'POST',
          headers: {
            'content-type': 'application/json',
            'content-encoding': 'unsupported',
            'x-test-access': 'writer',
          },
          body: JSON.stringify(registration),
        })
        expect(wrongEncoding.status).toBe(415)
      }
      expect(
        (await request('/proxies/build-egress', { method: 'DELETE', headers: { 'x-test-access': 'writer' } })).status,
      ).toBe(403)
      expect(
        (await request('/proxies/build-egress', { method: 'DELETE', headers: { 'x-test-access': 'deleter' } })).status,
      ).toBe(204)
      expect(createLog.mock.calls.map(([log]) => log.action)).toEqual([
        AuditAction.CREATE,
        AuditAction.UPDATE,
        AuditAction.CREATE,
        AuditAction.CREATE,
        AuditAction.DELETE,
      ])
      expect(updateLog.mock.calls.map(([, log]) => [log.statusCode, log.targetId])).toEqual([
        [201, registration.name],
        [200, registration.name],
        [400, undefined],
        [503, undefined],
        [204, registration.name],
      ])
      for (const prefix of ['', `/${org}`]) {
        const path = `${prefix}/proxies/missing`
        const headers = { 'content-type': 'application/json', 'x-test-access': 'writer' }
        const empty = { method: 'PATCH', headers, body: '{}' }
        expect((await request(path, empty)).status).toBe(204)
        const keyed = { ...headers, 'idempotency-key': randomUUID() }
        const replayed = await request(path, { ...empty, headers: keyed })
        expect(replayed.status).toBe(204)
        expect(await replayed.text()).toBe('')
        expect(replayed.headers.has('x-prior')).toBe(false)
        session.mockClear()
        expect((await request(path, { ...empty, headers: { ...keyed, 'x-test-access': 'member' } })).status).toBe(403)
        for (const body of ['{"credential":null,"creden\\u0074ial":null}', JSON.stringify({ credential })])
          expect((await request(path, { ...empty, headers: keyed, body })).status).toBe(400)
        expect(session).not.toHaveBeenCalled()
        for (const fields of [{}, { credential: null }]) {
          const name = `public-${randomUUID()}`
          const body = JSON.stringify({ name, url: registration.url, ...fields })
          const created = await request(`${prefix}/proxies`, write('writer', body))
          expect(created.status).toBe(201)
          expect(await created.json()).toMatchObject({ name, credential_configured: false })
        }
      }
      await loggerProvider.forceFlush()
      const exported = exporter.getFinishedLogRecords().map(({ body, attributes }) => ({ body, attributes }))
      expect(ndjson.join('')).toContain('/api/v1/proxies')
      expect(exported).toEqual(expect.arrayContaining([expect.objectContaining({ body: 'request errored' })]))

      for (const output of [responses, ndjson, exported, [createLog.mock.calls, updateLog.mock.calls]]) {
        const text = JSON.stringify(output)
        expect(text).not.toContain(credential.password)
        expect(text).not.toContain(credential.username)
        expect(text).not.toContain('ciphertext')
      }
    } finally {
      await app.close()
      await loggerProvider.shutdown()
      logs.disable()
    }
  })

  it('keeps credential omission, explicit clear and new endpoints distinct', async () => {
    await create()
    const second = await store.update(org, registration.name, proxyPatch({ url: 'https://proxy.example.com' }))
    expect(second).toMatchObject({ revision: 2, credential_configured: true })
    await expect(
      store.update(org, registration.name, proxyPatch({ url: 'socks5://proxy.example.com' })),
    ).rejects.toMatchObject({ status: 409 })
    await expect(
      store.update(org, registration.name, proxyPatch({ url: 'socks5://new.example.com', credential: null })),
    ).resolves.toMatchObject({ revision: 3, credential_configured: false, url: 'socks5://new.example.com' })
    const rows = await db.query('SELECT envelope FROM outbound_proxy_revision ORDER BY revision')
    expect(rows[0].envelope.nonce).not.toEqual(rows[1].envelope.nonce)
    expect(JSON.stringify(rows)).not.toContain(credential.password)
    expect(JSON.stringify(rows)).not.toContain(credential.username)
    expect(rows[2].envelope).toBeNull()
  })

  it('refuses tampered or wrong-context envelopes without changing the current revision', async () => {
    await create()
    const wrongKey = new ProxyRegistryStore(db, new ProxyCredentialCipher(JSON.stringify({ a: keyB })))
    await expect(wrongKey.update(org, registration.name, { url: 'https://proxy.example.com' })).rejects.toMatchObject({
      status: 503,
      message: 'Proxy credential unavailable',
    })
    await db.query("UPDATE outbound_proxy_revision SET url = 'https://other.example.com' WHERE revision = 1")
    await expect(
      store.update(org, registration.name, proxyPatch({ url: 'https://other.example.com' })),
    ).rejects.toMatchObject({ status: 503, message: 'Proxy credential unavailable' })
    expect((await store.get(org, registration.name)).revision).toBe(1)
    await db.query(
      "UPDATE outbound_proxy_revision SET url = 'https://proxy.example.com', envelope = jsonb_set(envelope, '{tag}', to_jsonb($1::text))",
      [Buffer.alloc(16).toString('base64')],
    )
    await expect(
      store.update(org, registration.name, proxyPatch({ url: 'https://proxy.example.com' })),
    ).rejects.toMatchObject({ status: 503 })
    await expect(
      store.update(org, registration.name, { ...(await store.get(org, registration.name)), credential }),
    ).resolves.toMatchObject({ revision: 2 })
  })

  it('keeps the applied reference when an update is accepted and protects both reference kinds', async () => {
    await create()
    const pin = await store.reserveReference(owner, registration.name)
    expect(await store.reserveReference(owner, registration.name)).toEqual(pin)
    await expect(
      store.reserveReference({ ...owner, runtimeEpoch: 'changed-epoch' }, registration.name),
    ).rejects.toMatchObject({ status: 409 })
    expect(await store.update(org, registration.name, { credential: null })).toMatchObject({ revision: 2 })
    expect(await db.query('SELECT revision FROM outbound_proxy_reference')).toEqual([{ revision: 1 }])
    expect(await db.query('SELECT rollout_pending FROM outbound_proxy_registration')).toEqual([
      { rollout_pending: true },
    ])
    for (const kind of ['pending', 'committed']) {
      await db.query('UPDATE outbound_proxy_reference SET kind = $1', [kind])
      await expect(store.remove(org, registration.name)).rejects.toMatchObject({ status: 409 })
      await expect(store.retireRevision(org, registration.name, 1)).rejects.toMatchObject({ status: 409 })
      await expect(db.query('DELETE FROM box WHERE id = $1', [owner.boxId])).rejects.toMatchObject({ code: '23503' })
    }
    await db.query('DELETE FROM outbound_proxy_reference')
    await store.retireRevision(org, registration.name, 1)
    await expect(store.retireRevision(org, registration.name, 2)).rejects.toMatchObject({ status: 409 })
    expect(await db.query('SELECT revision FROM outbound_proxy_revision')).toEqual([{ revision: 2 }])
  })

  it('keeps the archived revision after the source releases its last reference', async () => {
    await create()
    await db.query(`INSERT INTO checkpoint SELECT organization_id, jsonb_build_object(
      'outboundProxy', jsonb_build_object('registrationId', id, 'revision', current_revision))
      FROM outbound_proxy_registration`)
    await store.update(org, registration.name, { credential: null })
    await store.update(org, registration.name, { credential: null })
    await store.retireRevision(org, registration.name, 2)
    await expect(store.retireRevision(org, registration.name, 1)).rejects.toMatchObject({ status: 409 })
    await expect(store.remove(org, registration.name)).rejects.toMatchObject({ status: 409 })
    await db.query('DELETE FROM checkpoint')
    await store.retireRevision(org, registration.name, 1)
    await store.remove(org, registration.name)
  })

  it('allows only one of deletion and reservation to succeed on the same registration', async () => {
    await create()
    const outcomes = await Promise.allSettled([
      store.remove(org, registration.name),
      store.reserveReference(owner, registration.name),
    ])
    expect(outcomes.filter(({ status }) => status === 'fulfilled')).toHaveLength(1)
    if (outcomes[0].status === 'rejected') {
      expect(outcomes[0].reason).toMatchObject({ status: 409 })
      expect(await db.query('SELECT revision FROM outbound_proxy_reference')).toEqual([{ revision: 1 }])
    } else {
      expect(outcomes[1]).toMatchObject({ status: 'rejected', reason: { status: 404 } })
      expect(await db.query('SELECT revision FROM outbound_proxy_reference')).toEqual([])
    }
  })

  it('re-reads a reservation after an unknown commit reply', async () => {
    await create()
    const createQueryRunner = db.createQueryRunner.bind(db)
    const failure = jest.spyOn(db, 'createQueryRunner').mockImplementationOnce((mode) => {
      const runner = createQueryRunner(mode)
      const commit = runner.commitTransaction.bind(runner)
      runner.commitTransaction = async () => {
        await commit()
        throw new Error('Injected missing commit reply')
      }
      return runner
    })
    try {
      await expect(store.reserveReference(owner, registration.name)).resolves.toMatchObject({ ...owner, revision: 1 })
      expect(await db.query('SELECT revision FROM outbound_proxy_reference')).toEqual([{ revision: 1 }])
    } finally {
      failure.mockRestore()
    }
  })

  it('only seals one concurrent replacement and rejects a reused name even at the same revision', async () => {
    const { registration_id, revision } = await create()
    const version = { registration_id, revision }
    const seal = jest.spyOn(cipher, 'seal')
    await expect(store.update(org, registration.name, { credential })).rejects.toMatchObject({ status: 400 })
    const outcomes = await Promise.allSettled([
      store.update(org, registration.name, { ...version, credential }),
      store.update(org, registration.name, { ...version, credential: { ...credential, password: 'replacement' } }),
    ])
    expect(outcomes).toContainEqual(
      expect.objectContaining({ status: 'fulfilled', value: expect.objectContaining({ revision: 2 }) }),
    )
    expect(outcomes).toContainEqual(
      expect.objectContaining({ status: 'rejected', reason: expect.objectContaining({ status: 409 }) }),
    )
    expect(seal).toHaveBeenCalledTimes(1)
    await store.remove(org, registration.name)
    await store.create(org, proxyCreate({ name: registration.name, url: registration.url }))
    await expect(store.update(org, registration.name, { ...version, credential })).rejects.toMatchObject({
      status: 409,
    })
    expect(seal).toHaveBeenCalledTimes(1)
  })

  it('reads retained keys, reseals an exact pinned revision and rejects retiring a needed key', async () => {
    await create()
    await store.reserveReference(owner, registration.name)
    await store.activateKey('b', 'a')
    await expect(store.retireKey('a')).rejects.toMatchObject({ status: 409 })
    const missingKey = new ProxyRegistryStore(db, new ProxyCredentialCipher(JSON.stringify({ b: keyB })))
    await expect(missingKey.onModuleInit()).rejects.toMatchObject({ status: 503 })
    await store.resealRevision(org, registration.name, 1)
    expect(await db.query('SELECT key_id, revision FROM outbound_proxy_revision')).toEqual([
      { key_id: 'b', revision: 1 },
    ])
    expect(await db.query('SELECT revision FROM outbound_proxy_reference')).toEqual([{ revision: 1 }])
    await store.retireKey('a')
    await expect(store.activateKey('a', 'b')).rejects.toMatchObject({ status: 409 })
    await expect(missingKey.onModuleInit()).resolves.toBeUndefined()
  })

  it('rejects multiple unseen writer candidates on a running registry without changing the selector', async () => {
    const ring = JSON.stringify({ a: keyA, b: keyB, c: randomBytes(32).toString('base64') })
    const ambiguous = new ProxyRegistryStore(db, new ProxyCredentialCipher(ring))
    await expect(ambiguous.onModuleInit()).rejects.toMatchObject({ status: 503 })
    expect(await db.query('SELECT key_id FROM outbound_proxy_key_selector')).toEqual([{ key_id: 'a' }])
  })

  it('does not select a historical key when a stale replica repeats activation', async () => {
    await store.activateKey('b', 'a')
    await expect(store.activateKey('a', 'b')).rejects.toMatchObject({ status: 409 })
    expect(await db.query('SELECT key_id FROM outbound_proxy_key_selector')).toEqual([{ key_id: 'b' }])
  })

  it('checks the predecessor on activation and replays the selected candidate exactly once', async () => {
    await store.onModuleInit()
    expect(await store.rotation()).toEqual({ writer: 'a', candidate: 'b' })
    await expect(store.activateKey('b', 'other')).rejects.toMatchObject({ status: 409 })
    await Promise.all([store.activateKey('b', 'a'), store.activateKey('b', 'a')])
    expect(await store.rotation()).toEqual({ writer: 'b', candidate: null })
    expect(await db.query('SELECT id FROM outbound_proxy_key ORDER BY id')).toEqual([{ id: 'a' }, { id: 'b' }])
  })

  it('replays the pinned API rotation after a lost response without selecting an old writer', async () => {
    const prior = new ProxyRegistryStore(db, new ProxyCredentialCipher(JSON.stringify({ a: keyA })))
    await prior.create(org, proxyCreate(registration))
    await store.onModuleInit()
    expect(await store.rotation()).toEqual({ writer: 'a', candidate: 'b' })
    await store.activateRotation()
    const replay = new ProxyRegistryStore(db, cipher)
    await replay.activateRotation()
    await expect(prior.activateRotation()).rejects.toMatchObject({ status: 503 })
    await replay.create(org, proxyCreate({ ...registration, name: 'after-rotation' }))
    expect(await db.query('SELECT key_id FROM outbound_proxy_revision ORDER BY key_id')).toEqual([
      { key_id: 'a' },
      { key_id: 'b' },
    ])
    expect(await replay.rotation()).toEqual({ writer: 'b', candidate: null })
  })

  it('does not bootstrap an uninitialized selector from a rotation command', async () => {
    await db.query('TRUNCATE outbound_proxy_registration, outbound_proxy_key CASCADE')
    await db.query('INSERT INTO outbound_proxy_key_selector DEFAULT VALUES')
    const initial = new ProxyRegistryStore(db, new ProxyCredentialCipher(JSON.stringify({ a: keyA })))
    await expect(initial.activateRotation()).rejects.toMatchObject({ status: 503 })
    expect(await db.query('SELECT key_id FROM outbound_proxy_key_selector')).toEqual([{ key_id: null }])
  })

  it('rejects an old reservation when another replica rotates before encryption', async () => {
    const replica = new ProxyRegistryStore(db, cipher)
    const createQueryRunner = db.createQueryRunner.bind(db)
    const pause = jest.spyOn(db, 'createQueryRunner').mockImplementationOnce((mode) => {
      const tx = createQueryRunner(mode)
      const commit = tx.commitTransaction.bind(tx)
      tx.commitTransaction = async () => {
        await commit()
        await replica.activateKey('b', 'a')
      }
      return tx
    })
    try {
      await expect(create()).rejects.toMatchObject({ status: 409 })
    } finally {
      pause.mockRestore()
    }
    expect(await db.query('SELECT revision FROM outbound_proxy_revision')).toEqual([])
    await create()
    expect(await db.query('SELECT key_id FROM outbound_proxy_revision')).toEqual([{ key_id: 'b' }])
  })

  it('charges the final use without sealing when the name is recycled after reservation', async () => {
    const input = proxyCreate({ name: registration.name, url: registration.url })
    const { registration_id, revision } = await store.create(org, input)
    await db.query('UPDATE outbound_proxy_key SET uses = 4294967295')
    const seal = jest.spyOn(cipher, 'seal')
    const runner = db.createQueryRunner.bind(db)
    const hook = jest.spyOn(db, 'createQueryRunner').mockImplementationOnce((mode) => {
      const tx = runner(mode)
      const commit = tx.commitTransaction.bind(tx)
      tx.commitTransaction = async () => {
        await commit()
        await store.remove(org, registration.name)
        await store.create(org, { ...input, url: 'https://other.example.com' })
      }
      return tx
    })
    try {
      await expect(
        store.update(org, registration.name, { credential, registration_id, revision }),
      ).rejects.toMatchObject({ status: 409 })
      expect(await db.query('SELECT uses FROM outbound_proxy_key')).toEqual([{ uses: '4294967296' }])
      expect(await db.query('SELECT current_revision, rollout_pending FROM outbound_proxy_registration')).toEqual([
        { current_revision: 1, rollout_pending: false },
      ])
      const current = await store.get(org, registration.name)
      expect(current.registration_id).not.toBe(registration_id)
      await expect(store.update(org, registration.name, { ...current, credential })).rejects.toMatchObject({
        status: 503,
      })
      expect(seal).not.toHaveBeenCalled()
      await store.activateRotation()
      await expect(store.update(org, registration.name, { ...current, credential })).resolves.toMatchObject({
        revision: 2,
      })
      expect(seal).toHaveBeenCalledTimes(1)
    } finally {
      hook.mockRestore()
      seal.mockRestore()
    }
  })

  it('rejects duplicate key bytes within a ring and retains the historical ID after retirement', async () => {
    expect(() => new ProxyCredentialCipher(JSON.stringify({ a: keyA, b: keyA }))).toThrow(
      'Invalid outbound proxy key ring',
    )
    await store.activateRotation()
    await store.retireKey('a')
    const reduced = new ProxyRegistryStore(db, new ProxyCredentialCipher(JSON.stringify({ b: keyB })))
    await reduced.onModuleInit()
    expect(await reduced.rotation()).toEqual({ writer: 'b', candidate: null })
    // A retired ID is still known. A retired secret's bytes are not, so rotate
    // with fresh material even after removing the old ID from configuration.
    expect(await store.rotation()).toEqual({ writer: 'b', candidate: null })
    const invalidProvisioning = new ProxyRegistryStore(
      db,
      new ProxyCredentialCipher(JSON.stringify({ b: keyB, c: keyA })),
    )
    expect(await invalidProvisioning.rotation()).toEqual({ writer: 'b', candidate: 'c' })
  })

  it('charges a key use on failed registry writes and refuses encryption at the cap', async () => {
    await create()
    await expect(create()).rejects.toMatchObject({ status: 409 })
    expect(await db.query('SELECT uses::integer FROM outbound_proxy_key')).toEqual([{ uses: 2 }])
    await db.query('UPDATE outbound_proxy_key SET uses = 4294967296')
    const restarted = new ProxyRegistryStore(db, new ProxyCredentialCipher(JSON.stringify({ a: keyA, b: keyB })))
    await restarted.onModuleInit()
    expect(await restarted.rotation()).toEqual({ writer: 'a', candidate: 'b' })
    const [saved] = await db.query(
      'SELECT envelope, organization_id AS "organizationId", registration_id AS id, revision, url FROM outbound_proxy_revision',
    )
    expect(cipher.open(saved.envelope, saved)).toEqual(credential)
    await expect(store.create(org, proxyCreate({ ...registration, name: 'second' }))).rejects.toMatchObject({
      status: 503,
    })
    expect(await store.list(org)).toHaveLength(1)
    await expect(store.update(org, registration.name, { credential: null })).resolves.toMatchObject({
      credential_configured: false,
    })
    await restarted.activateKey('b', 'a')
    await expect(
      restarted.update(org, registration.name, { ...(await restarted.get(org, registration.name)), credential }),
    ).resolves.toMatchObject({
      credential_configured: true,
    })
  })
})
