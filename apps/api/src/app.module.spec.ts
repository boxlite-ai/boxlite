// http-proxy-middleware is ESM-only and sits in AppModule's import graph via
// the boxlite-rest proxy controller; nothing here exercises it.
jest.mock('http-proxy-middleware', () => ({
  createProxyMiddleware: () => () => undefined,
  fixRequestBody: () => undefined,
}))

/*
 * Copyright 2025 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { DynamicModule } from '@nestjs/common'
import { MODULE_METADATA } from '@nestjs/common/constants'
import { ConfigService } from '@nestjs/config'
import { Test } from '@nestjs/testing'
import { TypeOrmModule } from '@nestjs/typeorm'
import { TYPEORM_MODULE_OPTIONS } from '@nestjs/typeorm/dist/typeorm.constants'
import { DataSource } from 'typeorm'
import { getRedisOptionsToken } from '@nestjs-modules/ioredis'
import { AppModule } from './app.module'
import { createAdvisoryLockedDataSource } from './database/advisory-locked-migrations'
import { UsageModule } from './usage/usage.module'
import { StatusSyncModule } from './status-sync/status-sync.module'
import { DatabasePoolWarmup } from './common/utils/database-pool-warmup'
import { TypedConfigService } from './config/typed-config.service'

jest.mock('./database/advisory-locked-migrations', () => ({
  createAdvisoryLockedDataSource: jest.fn(
    jest.requireActual('./database/advisory-locked-migrations').createAdvisoryLockedDataSource,
  ),
}))

// The usage ledger is driven entirely by events and cron jobs — nothing imports
// it and no request path touches it — so dropping this registration disables
// billing silently. It was in fact lost once in a convergence merge (#715).
describe('AppModule registrations', () => {
  it('bounds TypeORM cache commands and tolerates cache failures', () => {
    const imports = Reflect.getMetadata(MODULE_METADATA.IMPORTS, AppModule) as any[]
    const core = imports.find((entry) => entry.module === TypeOrmModule).imports[0]
    const factory = core.providers.find((entry: any) => entry.provide === TYPEORM_MODULE_OPTIONS)
    const config = new ConfigService({
      production: false,
      database: { host: 'localhost', port: 5432, username: 'test', password: '', database: 'test' },
      redis: { host: 'localhost', port: 6379 },
    })
    const { cache } = factory.useFactory(new TypedConfigService(config))

    expect(cache).toMatchObject({
      type: 'ioredis',
      ignoreErrors: true,
      options: { keyPrefix: 'typeorm:', commandTimeout: 1_000 },
    })
    expect(cache.options.connectTimeout).toBeUndefined()
  })

  it('registers the usage ledger', () => {
    const imports = Reflect.getMetadata(MODULE_METADATA.IMPORTS, AppModule) as Array<unknown>

    expect(imports).toContain(UsageModule)
  })

  // Same failure mode as the usage ledger: the status sync is cron-only, so
  // dropping this registration silently freezes the public status page.
  it('registers the status sync', () => {
    const imports = Reflect.getMetadata(MODULE_METADATA.IMPORTS, AppModule) as Array<unknown>

    expect(imports).toContain(StatusSyncModule)
  })

  // Same failure mode again: the pool warmup is lifecycle-only, so dropping
  // this registration silently leaves the pool at its floor.
  it('registers the pool warmup', () => {
    const providers = Reflect.getMetadata(MODULE_METADATA.PROVIDERS, AppModule) as Array<unknown>

    expect(providers).toContain(DatabasePoolWarmup)
  })

  // Auto-pipelining merges same-tick commands into one socket flush: the
  // create path's invalidation DELs, write-through EVALs and notification
  // PUBLISHes then share a flush instead of paying one write each. It must be
  // on for the business client and off for the throttler instance so the
  // change stays scoped to the data-layer path.
  it('enables auto-pipelining on the business redis client only', async () => {
    const imports = Reflect.getMetadata(MODULE_METADATA.IMPORTS, AppModule) as Array<any>
    const optionsFactory = (name?: string) => {
      const token = getRedisOptionsToken(name)
      // RedisModule.forRootAsync nests the core module (which holds the
      // options provider) one import level down.
      for (const mod of imports) {
        for (const candidate of [mod, ...(mod?.imports ?? [])]) {
          for (const provider of candidate?.providers ?? []) {
            if (provider?.provide === token) return provider
          }
        }
      }
      throw new Error(`redis options provider not registered: ${token}`)
    }
    const stubConfig = { getRedisConfig: (overrides?: Record<string, unknown>) => ({ ...overrides }) }

    const businessOptions = await optionsFactory().useFactory(stubConfig)
    const throttlerOptions = await optionsFactory('throttler').useFactory(stubConfig)

    expect(businessOptions.options.enableAutoPipelining).toBe(true)
    // PUBLISH must stay out of the batching: an aborted batch drops it, and
    // the readiness waiters settle on that publish.
    expect(businessOptions.options.autoPipeliningIgnoredCommands).toEqual(['publish'])
    expect(throttlerOptions.options?.enableAutoPipelining).toBeUndefined()
  })
})

describe('TypeORM module wiring', () => {
  async function boot(settings: Record<string, boolean>) {
    const imports = Reflect.getMetadata(MODULE_METADATA.IMPORTS, AppModule) as DynamicModule[]
    const registration = imports.find((entry) => entry.module === TypeOrmModule)
    if (!registration) throw new Error('AppModule must register TypeOrmModule')
    const config = {
      get: (name: string) => settings[name],
      getOrThrow: (name: string) => settings[name] ?? `fake-${name}`,
      getRedisConfig: () => ({}),
    }
    class TestConfigModule {}
    return Test.createTestingModule({
      imports: [
        {
          module: TestConfigModule,
          global: true,
          providers: [{ provide: TypedConfigService, useValue: config }],
          exports: [TypedConfigService],
        },
        registration,
      ],
    }).compile()
  }

  afterEach(() => {
    jest.restoreAllMocks()
    jest.mocked(createAdvisoryLockedDataSource).mockClear()
  })

  it.each([true, false])('Nest passes migrationsRun=%s through the locked factory', async (runMigrations) => {
    // Prevent the default Nest factory from connecting if the registration breaks.
    jest.spyOn(DataSource.prototype, 'initialize').mockReturnThis()
    jest.mocked(createAdvisoryLockedDataSource).mockResolvedValueOnce(new DataSource({ type: 'postgres' }))
    const module = await boot({ runMigrations, production: true })
    try {
      expect(createAdvisoryLockedDataSource).toHaveBeenCalledWith(
        expect.objectContaining({ migrationsRun: runMigrations }),
      )
    } finally {
      await module.close()
    }
  })

  it('keeps SKIP_CONNECTIONS on an uninitialized DataSource', async () => {
    const initialize = jest.spyOn(DataSource.prototype, 'initialize').mockReturnThis()
    const module = await boot({ runMigrations: true, skipConnections: true })
    try {
      expect(module.get(DataSource).isInitialized).toBe(false)
      expect(initialize).not.toHaveBeenCalled()
    } finally {
      await module.close()
    }
  })
})
