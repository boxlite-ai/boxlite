// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { randomUUID } from 'node:crypto'
import { DataSource, type DataSourceOptions, type EntityManager } from 'typeorm'
import { BoxLastActivity } from '../box/entities/box-last-activity.entity'
import { Box } from '../box/entities/box.entity'
import { BoxDesiredState } from '../box/enums/box-desired-state.enum'
import { BoxState } from '../box/enums/box-state.enum'
import { BoxRepository } from '../box/repositories/box.repository'
import type { BoxService } from '../box/services/box.service'
import { CustomNamingStrategy } from '../common/utils/naming-strategy.util'
import { AgentTerminalsService } from './agent-terminals.service'

const describeIfDatabase = process.env.DB_HOST ? describe : describe.skip
const schema = `agent_terminals_${process.pid}_${randomUUID().replaceAll('-', '')}`
const ONLY_MEMBER = 'only while you are the only member'

describeIfDatabase('terminal agents (real PostgreSQL)', () => {
  let options: DataSourceOptions
  let db: DataSource
  let boxes: BoxRepository
  let org: string
  const stop = jest.fn()
  let service: AgentTerminalsService

  beforeAll(async () => {
    options = {
      type: 'postgres',
      host: process.env.DB_HOST,
      port: Number(process.env.DB_PORT || 5432),
      username: process.env.DB_USERNAME,
      password: process.env.DB_PASSWORD,
      database: process.env.DB_DATABASE,
      schema,
      entities: [Box, BoxLastActivity],
      namingStrategy: new CustomNamingStrategy(),
      entitySkipConstructor: true,
      extra: { options: `-c search_path=${schema},public` },
    }
    db = await new DataSource(options).initialize()
    await db.query(`CREATE SCHEMA "${schema}"`)
    await db.synchronize()
    await db.query('CREATE TABLE organization_user ("organizationId" uuid, "userId" varchar)')
    await db.query(`CREATE TABLE box_migration ("boxId" varchar, state text, "originRunnerId" uuid)`)
    await db.query(`CREATE TABLE agent_terminal (
      box_id varchar PRIMARY KEY, org_id uuid, user_id varchar, program text, created_at timestamptz DEFAULT now())`)
    const cache = { invalidate: jest.fn(), invalidateAndWait: jest.fn(), invalidateOrgId: jest.fn() }
    boxes = new BoxRepository(db, { emit: jest.fn() } as any, cache as any)
    service = new AgentTerminalsService(db, { stop } as unknown as BoxService)
  }, 30_000)
  afterAll(async () => {
    if (!db?.isInitialized) return
    await db.query(`DROP SCHEMA IF EXISTS "${schema}" CASCADE`)
    await db.destroy()
  }, 30_000)
  beforeEach(async () => {
    org = randomUUID()
    stop.mockReset().mockResolvedValue(undefined)
    await addMember('ana')
  })

  const ana = () => ({ organizationId: org, userId: 'ana' })
  const addMember = (user: string, manager: EntityManager = db.manager) =>
    manager.query('INSERT INTO organization_user VALUES ($1, $2)', [org, user])
  const addBox = async (name: string, state = BoxState.STOPPED, desiredState = BoxDesiredState.STOPPED) => {
    const box = new Box('us', name)
    Object.assign(box, { organizationId: org, osUser: 'boxlite', state, desiredState, pending: false })
    await db.getRepository(Box).insert(box)
    return box.id
  }
  const start = (id: string, onLocked?: () => Promise<void>) =>
    boxes.updateWhere(id, {
      updateData: { desiredState: BoxDesiredState.STARTED },
      whereCondition: { desiredState: BoxDesiredState.STOPPED },
      onLocked,
    })
  /** What accepting an invitation does, in its one transaction. */
  const join = (user: string, first?: () => Promise<void>) =>
    db.transaction(async (entityManager) => {
      await service.handleMemberJoining({ entityManager, organizationId: org })
      await first?.()
      await addMember(user, entityManager)
    })
  const wanted = async (id: string) => (await db.getRepository(Box).findOneByOrFail({ id })).desiredState
  const meeting = () => {
    let go = () => undefined as void
    const wait = new Promise<void>((resume) => (go = resume))
    let arrive = () => undefined as void
    const reached = new Promise<void>((resolve) => (arrive = resolve))
    return { reached, go: () => go(), pause: async () => (arrive(), await wait) }
  }

  it('starts a personal Box only while its owner is the only member', async () => {
    const [personal, ordinary] = [await addBox('personal'), await addBox('ordinary')]
    await service.mark(ana(), personal, 'claude')
    await start(personal)
    expect(await wanted(personal)).toBe('started')
    await db.getRepository(Box).update(personal, { desiredState: BoxDesiredState.STOPPED, pending: false })

    await addMember('ben')
    await expect(start(personal)).rejects.toMatchObject({ status: 409, message: expect.stringContaining(ONLY_MEMBER) })
    await expect(boxes.conditionalStartForProxy(personal, org)).rejects.toThrow(ONLY_MEMBER)
    expect(await wanted(personal)).toBe('stopped')

    await start(ordinary)
    expect(await wanted(ordinary)).toBe('started')
  })

  it('wakes a personal Box for its only member', async () => {
    const id = await addBox('personal')
    await service.mark(ana(), id, 'claude')
    await expect(boxes.conditionalStartForProxy(id, org)).resolves.toMatchObject({ id, desiredState: 'started' })
  })

  it('does not mark a Box in an organization that somebody else is in', async () => {
    const id = await addBox('personal')
    await addMember('ben')
    await expect(service.requireOnlyMember(ana())).rejects.toThrow(ONLY_MEMBER)
    await expect(service.mark(ana(), id, 'claude')).rejects.toThrow(ONLY_MEMBER)
    expect(await db.query('SELECT 1 FROM agent_terminal WHERE org_id = $1', [org])).toEqual([])
  })

  it('lets somebody in only when every personal Box has stopped', async () => {
    const running = await addBox('running', BoxState.STARTED, BoxDesiredState.STARTED)
    const failed = await addBox('failed', BoxState.ERROR)
    const stopped = await addBox('stopped')
    const ordinary = await addBox('ordinary', BoxState.STARTED, BoxDesiredState.STARTED)
    for (const id of [running, failed, stopped]) await service.mark(ana(), id, 'claude')
    stop.mockRejectedValueOnce(new Error('is being changed'))

    await expect(join('ben')).rejects.toMatchObject({
      status: 409,
      message: expect.stringContaining('failed, running'),
    })
    expect(stop.mock.calls.map(([id]) => id)).toEqual([failed, running])
    expect(await db.query('SELECT 1 FROM organization_user WHERE "organizationId" = $1', [org])).toHaveLength(1)

    await db
      .getRepository(Box)
      .update([running, failed], { state: BoxState.STOPPED, desiredState: BoxDesiredState.STOPPED })
    await join('ben')
    expect(stop).toHaveBeenCalledTimes(2)
    await expect(start(running)).rejects.toThrow(ONLY_MEMBER)
    expect(await wanted(ordinary)).toBe('started')
  })

  it('stops them with the only connection there is, once the joining has given it back', async () => {
    const id = await addBox('personal', BoxState.STARTED, BoxDesiredState.STARTED)
    await service.mark(ana(), id, 'claude')
    const single = await new DataSource({
      ...options,
      extra: { ...options.extra, max: 1, connectionTimeoutMillis: 500 },
    } as DataSourceOptions).initialize()
    try {
      const stopping = jest.fn(() => single.query('SELECT 1 AS stopped'))
      const joining = new AgentTerminalsService(single, { stop: stopping } as unknown as BoxService)
      const accept = single.transaction((entityManager) =>
        joining.handleMemberJoining({ entityManager, organizationId: org }),
      )
      await expect(accept).rejects.toMatchObject({ status: 409 })
      await expect(stopping.mock.results[0].value).resolves.toEqual([{ stopped: 1 }])
    } finally {
      await single.destroy()
    }
  })

  it('does not start a personal Box while somebody is joining', async () => {
    const id = await addBox('personal')
    await service.mark(ana(), id, 'claude')
    const { reached, go, pause } = meeting()
    const joining = join('ben', pause)
    await reached
    const starting = start(id).catch((error: Error) => error)
    await new Promise((next) => setTimeout(next, 100))
    go()
    await joining
    expect(await starting).toMatchObject({ message: expect.stringContaining(ONLY_MEMBER) })
    expect(await wanted(id)).toBe('stopped')
  })

  it('does not let somebody in while a personal Box is starting', async () => {
    const id = await addBox('personal')
    await service.mark(ana(), id, 'claude')
    const { reached, go, pause } = meeting()
    const starting = start(id, pause)
    await reached
    const joining = join('ben').catch((error: Error) => error)
    await new Promise((next) => setTimeout(next, 100))
    expect(stop).not.toHaveBeenCalled()
    go()
    await starting
    expect(await joining).toMatchObject({ status: 409 })
    expect(stop.mock.calls.map(([box]) => box)).toEqual([id])
  })
})
