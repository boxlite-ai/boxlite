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

import { MODULE_METADATA } from '@nestjs/common/constants'
import { AppModule } from './app.module'
import { typeOrmModuleOptions } from './app.module'
import { UsageModule } from './usage/usage.module'
import { StatusSyncModule } from './status-sync/status-sync.module'
import { DatabasePoolWarmup } from './common/utils/database-pool-warmup'
import { TypedConfigService } from './config/typed-config.service'

// The usage ledger is driven entirely by events and cron jobs — nothing imports
// it and no request path touches it — so dropping this registration disables
// billing silently. It was in fact lost once in a convergence merge (#715).
describe('AppModule registrations', () => {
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
})

// The advisory lock only protects production if this exact object reaches
// TypeORM — its own migrations runner stays off and every execution goes
// through the session-locked factory. Losing the wiring once reopens the
// concurrent-migration deadlock that destroyed a production index.
describe('TypeORM module wiring', () => {
  function fakeConfigService(overrides: Record<string, unknown>) {
    return new Proxy(
      {},
      {
        get: (_target, key: string) => {
          if (key === 'get') {
            return (name: string) =>
              name in overrides ? overrides[name] : name === 'skipConnections' ? false : undefined
          }
          if (key === 'getOrThrow') return (name: string) => (name in overrides ? overrides[name] : `fake-${name}`)
          if (key === 'getRedisConfig') return () => ({})
          return undefined
        },
      },
    ) as unknown as TypedConfigService
  }

  it('gates migration execution through the advisory-locked factory', async () => {
    const advisory = require('./database/advisory-locked-migrations')
    const spy = jest.spyOn(advisory, 'createAdvisoryLockedDataSource').mockResolvedValue(undefined as never)
    try {
      const options = typeOrmModuleOptions(fakeConfigService({ runMigrations: true, production: false }))

      expect(options.migrationsRun).toBe(true)
      expect(typeof options.dataSourceFactory).toBe('function')
      await options.dataSourceFactory?.({} as never)
      expect(spy).toHaveBeenCalledWith(expect.objectContaining({ migrationsRun: true }))

      const disabled = typeOrmModuleOptions(fakeConfigService({ runMigrations: false, production: true }))
      expect(disabled.migrationsRun).toBe(false)
      await disabled.dataSourceFactory?.({} as never)
      expect(spy).toHaveBeenLastCalledWith(expect.objectContaining({ migrationsRun: false }))
    } finally {
      spy.mockRestore()
    }
  })

  it('keeps SKIP_CONNECTIONS on an uninitialized DataSource', async () => {
    const options = typeOrmModuleOptions(
      fakeConfigService({
        runMigrations: true,
        production: false,
        skipConnections: true,
        'database.host': 'localhost',
        'database.port': 5432,
        'database.username': 'u',
        'database.password': 'p',
        'database.database': 'd',
      }),
    )

    const dataSource = (await options.dataSourceFactory?.({
      ...(options as object),
      manualInitialization: true,
    } as never)) as import('typeorm').DataSource | undefined

    expect(dataSource?.isInitialized).toBe(false)
  })
})
