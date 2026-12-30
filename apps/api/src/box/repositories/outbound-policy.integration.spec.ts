/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { randomUUID } from 'node:crypto'
import { DataSource } from 'typeorm'
import { CustomNamingStrategy } from '../../common/utils/naming-strategy.util'
import { NetworkInfoResponseDto } from '../dto/network-info.dto'
import { Box } from '../entities/box.entity'
import { BoxLastActivity } from '../entities/box-last-activity.entity'
import { BoxMigration } from '../entities/box-migration.entity'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { BoxState } from '../enums/box-state.enum'
import { BoxLookupCacheInvalidationService } from '../services/box-lookup-cache-invalidation.service'
import { BoxService } from '../services/box.service'
import { BOX_LOOKUP_CACHE_TTL_MS } from '../utils/box-lookup-cache.util'
import { createProxySchema } from '../tests/proxy-schema'
import { BoxRepository } from './box.repository'

const withPostgres = process.env.DB_HOST ? describe : describe.skip

withPostgres('outbound replacement commit acknowledgement', () => {
  const schema = 'outbound_' + randomUUID().replaceAll('-', '')
  let db: DataSource
  let created = false

  beforeAll(async () => {
    db = await new DataSource({
      type: 'postgres',
      host: process.env.DB_HOST,
      port: Number(process.env.DB_PORT || 5432),
      username: process.env.DB_USERNAME,
      password: process.env.DB_PASSWORD,
      database: process.env.DB_DATABASE,
      namingStrategy: new CustomNamingStrategy(),
      schema,
      entities: [Box, BoxLastActivity, BoxMigration],
      entitySkipConstructor: true,
      cache: true,
      extra: { options: `-c search_path=${schema},public` },
    }).initialize()
    await db.query(`CREATE SCHEMA "${schema}"`)
    created = true
    await db.synchronize()
    await createProxySchema(db)
  })

  afterAll(async () => {
    if (!db?.isInitialized) return
    try {
      if (created) await db.query(`DROP SCHEMA "${schema}" CASCADE`)
    } finally {
      await db.destroy()
    }
  })

  it('ignores a job with the same resource ID outside the Box namespace', async () => {
    const box = new Box('us', 'outbound-' + randomUUID())
    box.organizationId = randomUUID()
    box.osUser = 'boxlite'
    box.runnerId = randomUUID()
    box.state = BoxState.STARTED
    box.desiredState = BoxDesiredState.STARTED
    await db.getRepository(Box).insert(box)
    await db.query(
      `INSERT INTO job (version, type, status, "runnerId", "resourceType", "resourceId")
       VALUES (1, 'OUTBOUND_PROXY', 'PENDING', $1, 'ARTIFACT', $2)`,
      [box.runnerId, box.id],
    )
    const cache = new BoxLookupCacheInvalidationService(db, { del: jest.fn().mockResolvedValue(0) } as any)
    const repository = new BoxRepository(db, { emit: jest.fn() } as any, cache)
    const apply = jest.fn()
    await repository.replaceOutbound(box.id, box.organizationId, { mode: 'enabled', allow_net: [] }, apply)
    expect(apply).toHaveBeenCalledTimes(1)
  })

  it.each([true, false])(
    'expires cached details by id and name after a hidden commit result (committed=%s)',
    async (commit) => {
      const box = new Box('us', 'outbound-' + randomUUID())
      box.organizationId = randomUUID()
      box.osUser = 'boxlite'
      box.runnerId = randomUUID()
      box.state = BoxState.STARTED
      box.desiredState = BoxDesiredState.STARTED
      box.outboundEnabled = true
      box.outboundAllowNet = ['a.example']
      box.outboundDenyNet = ['blocked.example']
      await db.getRepository(Box).insert(box)

      // Exercise the real lookup TTL with a stalled cache delete and a separate database reader.
      const redis = { del: jest.fn(() => new Promise(() => {})), pipeline: jest.fn() }
      const cache = new BoxLookupCacheInvalidationService(db, redis as any)
      const invalidate = jest.spyOn(cache, 'invalidateAndWait')
      const repository = new BoxRepository(db, { emit: jest.fn() } as any, cache)
      const service = Object.assign(Object.create(BoxService.prototype), { boxRepository: repository }) as BoxService
      const details = async () => {
        const byId = await service.findOneByIdOrName(box.id, box.organizationId)
        const byName = await service.findOneByIdOrName(box.name, box.organizationId)
        return [byId, byName].map((row) => NetworkInfoResponseDto.fromBox(row).outbound)
      }
      const old = { mode: 'enabled', allow_net: ['a.example'], deny_net: ['blocked.example'] }
      expect(await details()).toEqual([old, old])
      const reader = db.createQueryRunner()
      await reader.connect()
      const apply = jest.fn().mockResolvedValue(undefined)
      const writer = db.createQueryRunner()
      const finish = writer.commitTransaction.bind(writer)
      jest.spyOn(writer, 'commitTransaction').mockImplementationOnce(async () => {
        if (commit) await finish()
        throw new Error('lost result')
      })
      const tx = jest.spyOn(db, 'createQueryRunner').mockReturnValueOnce(writer)
      try {
        const policy = { mode: 'enabled' as const, allow_net: ['b.example'], deny_net: [] }
        await expect(repository.replaceOutbound(box.id, box.organizationId, policy, apply)).rejects.toThrow('uncertain')
        expect(apply).toHaveBeenCalledTimes(1)
        expect(invalidate).toHaveBeenCalledWith({ id: box.id, organizationId: box.organizationId, name: box.name })
        expect(redis.del).toHaveBeenCalled()
        expect(redis.pipeline).not.toHaveBeenCalled()
        const saved = await reader.manager.findOneByOrFail(Box, { id: box.id })
        expect(saved.outboundAllowNet).toEqual([commit ? 'b.example' : 'a.example'])
        expect(saved.outboundDenyNet).toEqual(commit ? null : old.deny_net)
        expect(await details()).toEqual([old, old])
        const now = Date.now()
        const clock = jest.spyOn(Date, 'now').mockReturnValue(now + BOX_LOOKUP_CACHE_TTL_MS + 1)
        try {
          const current = commit ? { mode: 'enabled', allow_net: ['b.example'] } : old
          expect(await details()).toEqual([current, current])
        } finally {
          clock.mockRestore()
        }
      } finally {
        tx.mockRestore()
        await reader.release()
      }
    },
    15_000,
  )
})
