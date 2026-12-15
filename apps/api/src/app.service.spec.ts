import { Context } from './common/context/context'
import { PlatformReason } from './common/context/platform-reason.enum'

jest.mock('./box/services/runner.service', () => ({
  RunnerService: class RunnerService {},
}))
jest.mock('./box/runner-adapter/runnerAdapter', () => ({
  RunnerAdapterFactory: class RunnerAdapterFactory {},
}))

const { AppService } = require('./app.service') as typeof import('./app.service')

function makeAppService(existingAdmin: { id: string } | null, serverVersion: unknown = 17_0001) {
  const configValues: Record<string, unknown> = {
    'admin.apiKey': 'boxlite-local-admin-key',
    'defaultRegion.id': 'us',
  }
  const configService = {
    get: jest.fn((key: string) => configValues[key]),
    getOrThrow: jest.fn((key: string) => {
      const value = configValues[key]
      if (value === undefined) {
        throw new Error(`Configuration key "${key}" is undefined`)
      }
      return value
    }),
  }
  const userService = {
    findOne: jest.fn().mockResolvedValue(existingAdmin),
    create: jest.fn().mockResolvedValue({ id: 'boxlite-admin' }),
  }
  const organizationService = {
    findDefaultForUser: jest.fn().mockResolvedValue({ id: 'org-1' }),
  }
  const apiKeyService = {
    ensureApiKeyValue: jest.fn().mockResolvedValue({ value: 'boxlite-local-admin-key' }),
  }
  const dataSource = { query: jest.fn().mockResolvedValue([{ version: serverVersion }]) }

  const service = new AppService(
    configService as never,
    userService as never,
    organizationService as never,
    apiKeyService as never,
    { waitUntilReady: jest.fn().mockResolvedValue(undefined) } as never,
    {} as never,
    { findOne: jest.fn().mockResolvedValue({ id: 'us' }) } as never,
    {} as never,
    {} as never,
    dataSource as never,
  ) as unknown as {
    initializeAdminUser: () => Promise<void>
    onApplicationBootstrap: () => Promise<void>
  }
  return { service, userService, apiKeyService, dataSource }
}

describe('AppService admin bootstrap', () => {
  it('preserves the existing admin organization API key', async () => {
    const { service, userService, apiKeyService } = makeAppService({ id: 'boxlite-admin' })

    await service.initializeAdminUser()

    expect(userService.create).not.toHaveBeenCalled()
    expect(apiKeyService.ensureApiKeyValue).toHaveBeenCalledWith(
      'org-1',
      'boxlite-admin',
      'boxlite-admin',
      [],
      'boxlite-local-admin-key',
      Context.platform(PlatformReason.BOOTSTRAP),
    )
  })

  it('creates a missing admin as a platform bootstrap registration', async () => {
    const { service, userService } = makeAppService(null)

    await service.initializeAdminUser()

    expect(userService.create).toHaveBeenCalledWith(
      expect.objectContaining({ id: 'boxlite-admin' }),
      Context.platform(PlatformReason.BOOTSTRAP),
    )
  })
})

describe('AppService PostgreSQL version gate', () => {
  it('seeds nothing and refuses to start on PostgreSQL 15', async () => {
    const { service, userService, dataSource } = makeAppService(null, 15_0014)

    await expect(service.onApplicationBootstrap()).rejects.toThrow(
      'PostgreSQL 16 or later is required, but server_version_num is 150014',
    )
    expect(dataSource.query).toHaveBeenCalledTimes(1)
    expect(userService.findOne).not.toHaveBeenCalled()
  })

  it('proceeds to seeding on PostgreSQL 16', async () => {
    const { service, userService } = makeAppService(null, 16_0000)

    await service.onApplicationBootstrap()

    expect(userService.findOne).toHaveBeenCalledWith('boxlite-admin')
  })
})
