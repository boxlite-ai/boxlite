/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { randomUUID } from 'node:crypto'
import { S3Client } from '@aws-sdk/client-s3'
import { Logger } from '@nestjs/common'
import Redis from 'ioredis'
import { DataSource, Repository } from 'typeorm'
import { IndexDatabase, testPostgres } from '../../../test/index-database'
import { Context } from '../../common/context/context'
import { subscribeBusinessEvents } from '../../common/utils/business-event.util'
import { CustomNamingStrategy } from '../../common/utils/naming-strategy.util'
import { RedisLockProvider } from '../common/redis-lock.provider'
import { Volume } from '../entities/volume.entity'
import { VolumeState } from '../enums/volume-state.enum'
import { VolumeService } from '../services/volume.service'
import { VolumeManager } from './volume.manager'

const describeIfServices = process.env.DB_HOST && process.env.REDIS_HOST ? describe : describe.skip
const organization = { id: randomUUID() } as never
const member = Context.user({ userId: 'github|ana', authMethod: 'api_key' })

describeIfServices('Volume events, from the request to the finished work', () => {
  const database = new IndexDatabase()
  const redis = new Redis({
    host: process.env.REDIS_HOST,
    port: Number(process.env.REDIS_PORT || 6379),
    username: process.env.REDIS_USERNAME || undefined,
    password: process.env.REDIS_PASSWORD || undefined,
    keyPrefix: `volume-events-${randomUUID()}:`,
    lazyConnect: true,
  })
  /** The error name the object store answers a command with. Any other command succeeds. */
  const refusals = new Map<string, string>()
  let db: DataSource
  let volumes: Repository<Volume>
  let service: VolumeService
  let manager: VolumeManager
  let events: Readonly<Record<string, string>>[]
  let unsubscribe: () => void

  beforeAll(async () => {
    await database.create()
    db = await new DataSource({
      ...testPostgres(),
      database: database.name,
      namingStrategy: new CustomNamingStrategy(),
      entities: [Volume],
      synchronize: true,
    }).initialize()
    volumes = db.getRepository(Volume)
    await redis.connect()
    const settings: Record<string, unknown> = {
      's3.endpoint': 'https://storage.example.test',
      's3.region': 'us-east-1',
      's3.accessKey': 'test',
      's3.secretKey': 'test',
      environment: 'test',
    }
    const config = { get: (key: string) => settings[key], getOrThrow: (key: string) => settings[key] } as never
    const noBoxUsesIt = {
      where: () => noBoxUsesIt,
      andWhere: () => noBoxUsesIt,
      select: () => noBoxUsesIt,
      getOne: async () => null,
    }
    service = new VolumeService(
      volumes,
      { createQueryBuilder: () => noBoxUsesIt } as never,
      { assertOrganizationIsNotSuspended: () => undefined } as never,
      config,
      new RedisLockProvider(redis),
      { select: () => ({ instance: 'ml-scratch' }), resolve: async () => undefined } as never,
    )
    manager = new VolumeManager(volumes, config, redis, new RedisLockProvider(redis), {} as never)
  })

  afterAll(async () => {
    redis.disconnect()
    await db?.destroy()
    await database.drop()
  })

  beforeEach(() => {
    refusals.clear()
    jest.spyOn(S3Client.prototype, 'send').mockImplementation(async (command: object) => {
      const name = refusals.get(command.constructor.name)
      if (name) throw Object.assign(new Error('secret storage detail'), { name })
      return {}
    })
    events = []
    unsubscribe = subscribeBusinessEvents((event) => events.push(event))
    for (const level of ['log', 'error', 'debug'] as const) {
      jest.spyOn(Logger.prototype, level).mockImplementation(() => undefined)
    }
  })

  afterEach(() => {
    unsubscribe()
    jest.restoreAllMocks()
  })

  const create = (storageBackend: 'standard' | 'performance' = 'standard', name: string = randomUUID()) =>
    service.create(organization, { name, storageBackend } as never, member)
  const stateOf = async (volume: Volume) => (await volumes.findOneByOrFail({ id: volume.id })).state
  /** The events since the last call, which must all name this volume and organization. */
  const recorded = (volume: Volume) => {
    const batch = events.splice(0)
    for (const event of batch) {
      expect(event).toMatchObject({ 'correlation.id': volume.id, 'organization.id': volume.organizationId })
      expect(JSON.stringify(event)).not.toMatch(/secret|not empty/)
    }
    return batch.map((event) =>
      [event['event.name'], event['event.outcome'], event['exception.type'], event['user.id']]
        .filter(Boolean)
        .join(' '),
    )
  }

  it('reports a bucket volume as created and deleted only once the work is done', async () => {
    const volume = await create()
    expect(recorded(volume)).toEqual(['volume.create requested github|ana'])

    await manager.processPendingVolumes()
    expect(await stateOf(volume)).toBe(VolumeState.READY)
    expect(recorded(volume)).toEqual(['volume.create success'])

    await service.delete(volume.id, member)
    expect(recorded(volume)).toEqual(['volume.delete requested github|ana'])

    await manager.processPendingVolumes()
    expect(await stateOf(volume)).toBe(VolumeState.DELETED)
    expect(recorded(volume)).toEqual(['volume.delete success'])
  })

  it('reports a bucket the object store refuses to create', async () => {
    refusals.set('CreateBucketCommand', 'AccessDenied')
    const volume = await create()
    await manager.processPendingVolumes()

    expect(await stateOf(volume)).toBe(VolumeState.ERROR)
    expect(recorded(volume)).toEqual(['volume.create requested github|ana', 'volume.create exception internal'])
  })

  it.each([
    ['still holds files', 'BucketNotEmpty', 'conflict'],
    ['cannot be reached with these credentials', 'AccessDenied', 'internal'],
  ])('reports a deletion that fails because the bucket %s', async (_case, refusal, category) => {
    const volume = await create()
    await manager.processPendingVolumes()
    expect(await stateOf(volume)).toBe(VolumeState.READY)
    recorded(volume)
    refusals.set('DeleteBucketCommand', refusal)

    await service.delete(volume.id, member)
    await manager.processPendingVolumes()

    expect(await stateOf(volume)).toBe(VolumeState.ERROR)
    expect(recorded(volume)).toEqual(['volume.delete requested github|ana', `volume.delete exception ${category}`])
  })

  it('reports a failure once when saving it needs a second try', async () => {
    refusals.set('CreateBucketCommand', 'AccessDenied')
    const volume = await create()
    const save = volumes.save.bind(volumes)
    jest.spyOn(volumes, 'save').mockImplementation(async (row: never) => {
      if ((row as Volume).state === VolumeState.ERROR) throw new Error('secret database detail')
      return save(row)
    })
    await manager.processPendingVolumes()

    expect(await stateOf(volume)).toBe(VolumeState.ERROR)
    expect(recorded(volume)).toEqual(['volume.create requested github|ana', 'volume.create exception internal'])
  })

  it('reports a Filestore volume as created with the request, and deleted once the row is', async () => {
    const volume = await create('performance')
    expect(recorded(volume)).toEqual(['volume.create requested github|ana', 'volume.create success github|ana'])

    await manager.processPendingVolumes()
    expect(recorded(volume)).toEqual([])

    await service.delete(volume.id, member)
    expect(recorded(volume)).toEqual(['volume.delete requested github|ana'])

    await manager.processPendingVolumes()
    expect(await stateOf(volume)).toBe(VolumeState.DELETED)
    expect(recorded(volume)).toEqual(['volume.delete success'])
  })

  it('reports a refused request at once', async () => {
    const { name } = await create('performance')
    events = []
    await expect(create('performance', name)).rejects.toThrow('already exists')

    expect(events.map((event) => [event['event.outcome'], event['exception.type']])).toEqual([
      ['requested', undefined],
      ['exception', 'invalid_request'],
    ])
  })
})
