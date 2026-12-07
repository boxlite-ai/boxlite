import { randomUUID } from 'node:crypto'
import { DataSource } from 'typeorm'
import { AuditTypeormStorageAdapter } from './adapters/audit-typeorm.adapter'
import { AuditLog } from './entities/audit-log.entity'

const databaseSuite = process.env.DB_HOST ? describe : describe.skip

const ORG = 'org-a'
const OTHER_ORG = 'org-b'

databaseSuite('organization audit log filters on PostgreSQL', () => {
  let db: DataSource
  let adapter: AuditTypeormStorageAdapter
  let schema: string

  async function insert(
    rows: { organizationId?: string; action: string; targetType: string; targetId: string; minutesAgo: number }[],
  ) {
    for (const row of rows) {
      await db.query(
        `INSERT INTO audit_log (id, "actorId", "actorEmail", "organizationId", action, "targetType", "targetId", "statusCode", "createdAt")
         VALUES ($1, 'actor', 'actor@example.com', $2, $3, $4, $5, 200, now() - make_interval(mins => $6))`,
        [randomUUID(), row.organizationId ?? ORG, row.action, row.targetType, row.targetId, row.minutesAgo],
      )
    }
  }

  beforeEach(async () => {
    schema = `audit_test_${randomUUID().replaceAll('-', '')}`
    db = await new DataSource({
      type: 'postgres',
      host: process.env.DB_HOST,
      port: Number(process.env.DB_PORT || 5432),
      username: process.env.DB_USERNAME,
      password: process.env.DB_PASSWORD,
      database: process.env.DB_DATABASE,
      schema,
      entities: [AuditLog],
      entitySkipConstructor: true,
      extra: { options: `-c search_path=${schema},public` },
    }).initialize()
    await db.query(`CREATE SCHEMA "${schema}"`)
    await db.synchronize()
    adapter = new AuditTypeormStorageAdapter(db.getRepository(AuditLog))

    await insert([
      { action: 'create', targetType: 'box', targetId: 'box-1', minutesAgo: 1 },
      { action: 'execute', targetType: 'box', targetId: 'box-1', minutesAgo: 2 },
      { action: 'execute', targetType: 'box', targetId: 'box-1', minutesAgo: 3 },
      { action: 'stop', targetType: 'box', targetId: 'box-2', minutesAgo: 4 },
      { action: 'create', targetType: 'api_key', targetId: 'deploy', minutesAgo: 5 },
      { action: 'update_access', targetType: 'organization_user', targetId: 'user-1', minutesAgo: 6 },
      { action: 'update', targetType: 'organization', targetId: ORG, minutesAgo: 7 },
      { action: 'create', targetType: 'runner', targetId: 'runner-1', minutesAgo: 8 },
      { organizationId: OTHER_ORG, action: 'create', targetType: 'box', targetId: 'box-1', minutesAgo: 9 },
    ])
  })

  afterEach(async () => {
    if (db?.isInitialized) {
      await db.query(`DROP SCHEMA "${schema}" CASCADE`)
      await db.destroy()
    }
  })

  const events = (items: AuditLog[]) => items.map((log) => `${log.targetType}:${log.action}:${log.targetId}`)

  it('returns every organization event when no new filter is given', async () => {
    const result = await adapter.getOrganizationLogs(ORG, 1, 100, {})
    expect(result.total).toBe(8)
  })

  it('keeps only user-visible events and counts only them', async () => {
    const result = await adapter.getOrganizationLogs(ORG, 1, 100, { userVisible: true })
    expect(events(result.items)).toEqual([
      'box:create:box-1',
      'box:stop:box-2',
      'api_key:create:deploy',
      'organization_user:update_access:user-1',
    ])
    expect(result.total).toBe(4)
    expect(result.totalPages).toBe(1)
  })

  it('pages over user-visible events without gaps from hidden ones', async () => {
    const first = await adapter.getOrganizationLogs(ORG, 1, 2, { userVisible: true })
    const second = await adapter.getOrganizationLogs(ORG, 2, 2, { userVisible: true })
    expect(events(first.items)).toEqual(['box:create:box-1', 'box:stop:box-2'])
    expect(events(second.items)).toEqual(['api_key:create:deploy', 'organization_user:update_access:user-1'])
    expect(first.totalPages).toBe(2)
  })

  it('narrows to one target inside the organization', async () => {
    const result = await adapter.getOrganizationLogs(ORG, 1, 100, { targetType: 'box', targetId: 'box-1' })
    expect(events(result.items)).toEqual(['box:create:box-1', 'box:execute:box-1', 'box:execute:box-1'])
  })

  it('combines the target and user-visible filters', async () => {
    const result = await adapter.getOrganizationLogs(ORG, 1, 100, {
      userVisible: true,
      targetType: 'box',
      targetId: 'box-1',
    })
    expect(events(result.items)).toEqual(['box:create:box-1'])
  })

  it('narrows user-visible events to one action across target types', async () => {
    const result = await adapter.getOrganizationLogs(ORG, 1, 100, { userVisible: true, action: 'create' })
    expect(events(result.items)).toEqual(['box:create:box-1', 'api_key:create:deploy'])
    expect(result.total).toBe(2)
  })

  it('returns nothing for an action outside the user-visible list', async () => {
    const result = await adapter.getOrganizationLogs(ORG, 1, 100, { userVisible: true, action: 'execute' })
    expect(result.items).toEqual([])
    expect(result.total).toBe(0)
  })

  it('returns nothing for a target type outside the user-visible list', async () => {
    const result = await adapter.getOrganizationLogs(ORG, 1, 100, { userVisible: true, targetType: 'runner' })
    expect(result.items).toEqual([])
    expect(result.total).toBe(0)
  })
})
