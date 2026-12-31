/* Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0 */

import { BoxService } from './box.service'
import { SecretServerClient } from './secret-server-client'
import { RunnerState } from '../enums/runner-state.enum'
import { Context } from '../../common/context/context'
import { createBoxToCreateBox } from '../../boxlite-rest/mappers/box-to-box.mapper'
import { OrganizationController } from '../../organization/controllers/organization.controller'
import { Organization } from '../../organization/entities/organization.entity'

const baseline = { maxCpuPerBox: 4, maxMemoryPerBox: 8, maxDiskPerBox: 10 }
const subscribed = { maxCpuPerBox: 16, maxMemoryPerBox: 32, maxDiskPerBox: 100 }
const organization = { id: 'org-1', ...baseline } as Organization

describe('subscription Box resource limits', () => {
  const resolve = jest.fn()
  const insert = jest.fn(async (box) => box)
  let service: BoxService

  beforeEach(() => {
    jest.clearAllMocks()
    resolve.mockResolvedValue(subscribed)
    service = Object.create(BoxService.prototype) as BoxService
    Object.assign(service, {
      secretServerClient: new SecretServerClient({ get: () => false } as any),
      getValidatedOrDefaultRegion: jest.fn().mockResolvedValue({ id: 'region-1' }),
      getValidatedOrDefaultClass: jest.fn().mockReturnValue('small'),
      organizationService: {
        assertOrganizationIsNotSuspended: jest.fn(),
        readBoxCreationPolicy: jest
          .fn()
          .mockResolvedValue({ nestedVirtualizationEnabled: false, nativeVmmEnabled: false }),
      },
      organizationBoxLimits: { resolve },
      logger: { log: jest.fn(), warn: jest.fn(), error: jest.fn(), debug: jest.fn() },
      runnerService: {
        getRandomAvailableRunner: jest.fn().mockResolvedValue({ id: 'runner-1', state: RunnerState.READY }),
      },
      boxRepository: { insert },
      eventEmitter: { emitAsync: jest.fn().mockResolvedValue(undefined) },
      toBoxDto: jest.fn((box) => box),
      imageAdmissionService: { assert: jest.fn(), spendColdPullBudget: jest.fn() },
      imageResolverService: { resolve: jest.fn().mockResolvedValue({ ref: 'example/app:latest', isOrgOwned: true }) },
    })
  })

  const request = (cpus = 16, memory_mib = 32768, disk_size_gb = 100) =>
    createBoxToCreateBox({ image: 'example/app:latest', cpus, memory_mib, disk_size_gb })

  it.each([
    [0.125, 4096, 20],
    [1.001, 4096, 20],
    [2, 4096, 20],
    [4, 8192, 50],
    [16, 32768, 100],
  ])('persists subscriber resources %s/%s/%s from REST', async (cpu, memory, disk) => {
    await service.create(request(cpu, memory, disk), organization, Context.user())
    expect(insert).toHaveBeenCalledWith(expect.objectContaining({ cpu, mem: memory / 1024, disk }), undefined)
    expect(organization).toMatchObject(baseline)
  })

  it.each([
    [17, 32768, 100, /cpu 17.*limit of 16/],
    [16, 32769, 100, /memory .*limit of 32GB/],
    [16, 33792, 100, /memory 33GB.*limit of 32GB/],
    [16, 32768, 101, /disk 101GB.*limit of 100GB/],
  ])('rejects subscriber overflow %s/%s/%s before persistence', async (cpu, memory, disk, error) => {
    await expect(service.create(request(cpu, memory, disk), organization, Context.user())).rejects.toMatchObject({
      status: 400,
      response: { code: 'invalid_argument', message: expect.stringMatching(error) },
    })
    expect(insert).not.toHaveBeenCalled()
  })

  it('rechecks the entitlement after cancellation instead of retaining the previous grant', async () => {
    await service.create(request(), organization, Context.user())
    resolve.mockResolvedValue(baseline)
    insert.mockClear()
    await expect(service.create(request(2, 4096, 20), organization, Context.user())).rejects.toThrow(/disk 20GB/)
    expect(insert).not.toHaveBeenCalled()
  })

  it('lists stored quotas without resolving grants and resolves only the requested detail', async () => {
    const custom = { ...organization, id: 'org-custom', maxDiskPerBox: 200 }
    const controller = Object.create(OrganizationController.prototype) as OrganizationController
    Object.assign(controller, {
      organizationBoxLimits: { resolve },
      organizationService: {
        findOne: jest.fn().mockResolvedValue(organization),
        findByUserWithDefaultFlag: jest.fn().mockResolvedValue([
          { organization, isDefaultForAuthenticatedUser: true },
          { organization: custom, isDefaultForAuthenticatedUser: false },
        ]),
      },
    })
    expect(await controller.findAll({ userId: 'user-1' } as never)).toEqual([
      expect.objectContaining({ id: 'org-1', ...baseline, isDefaultForAuthenticatedUser: true, personal: true }),
      expect.objectContaining({
        id: 'org-custom',
        ...baseline,
        maxDiskPerBox: 200,
        isDefaultForAuthenticatedUser: false,
        personal: false,
      }),
    ])
    expect(resolve).not.toHaveBeenCalled()
    expect(await controller.findOne('org-1')).toMatchObject(subscribed)
    expect(resolve).toHaveBeenCalledTimes(1)
    expect(resolve).toHaveBeenCalledWith(organization)
    expect(organization).toMatchObject(baseline)
  })
})

describe('subscription network rate limits', () => {
  const resolve = jest.fn()
  const insert = jest.fn(async (box) => box)
  let service: BoxService
  let runnerService: { getRandomAvailableRunner: jest.Mock }
  const policy = {
    ...subscribed,
    maxNetTxKbpsPerBox: 100_000,
    maxNetRxKbpsPerBox: 200_000,
    maxNetBurstBytesPerBox: 5_242_880,
  }
  const inherited = { txKbps: 100_000, rxKbps: 200_000, txBurstBytes: 5_242_880, rxBurstBytes: 5_242_880 }

  beforeEach(() => {
    jest.clearAllMocks()
    resolve.mockResolvedValue(policy)
    runnerService = {
      getRandomAvailableRunner: jest.fn().mockResolvedValue({ id: 'runner-1', state: RunnerState.READY }),
    }
    service = Object.create(BoxService.prototype) as BoxService
    Object.assign(service, {
      secretServerClient: new SecretServerClient({ get: () => false } as any),
      getValidatedOrDefaultRegion: jest.fn().mockResolvedValue({ id: 'region-1' }),
      getValidatedOrDefaultClass: jest.fn().mockReturnValue('small'),
      organizationService: {
        assertOrganizationIsNotSuspended: jest.fn(),
        readBoxCreationPolicy: jest
          .fn()
          .mockResolvedValue({ nestedVirtualizationEnabled: false, nativeVmmEnabled: false }),
      },
      organizationBoxLimits: { resolve },
      logger: { log: jest.fn(), warn: jest.fn(), error: jest.fn(), debug: jest.fn() },
      runnerService,
      boxRepository: { insert },
      eventEmitter: { emitAsync: jest.fn().mockResolvedValue(undefined) },
      toBoxDto: jest.fn((box) => box),
      imageAdmissionService: { assert: jest.fn(), spendColdPullBudget: jest.fn() },
      imageResolverService: { resolve: jest.fn().mockResolvedValue({ ref: 'example/app:latest', isOrgOwned: true }) },
    })
  })

  const request = (tx_kbps?: number) =>
    createBoxToCreateBox({
      image: 'example/app:latest',
      ...(tx_kbps !== undefined && { advanced: { network_rate_limit: { tx_kbps } } }),
    })

  it('applies the organization ceilings to a Box that asked for nothing, and requires a capable Runner', async () => {
    await service.create(request(), organization, Context.user())
    expect(insert.mock.calls[0][0].networkRateLimit).toEqual({ requested: {}, effective: inherited })
    expect(runnerService.getRandomAvailableRunner).toHaveBeenCalledWith(
      expect.objectContaining({ requiresNetworkRateLimit: true }),
    )
  })

  it('tightens one direction and remembers what the caller asked for', async () => {
    await service.create(request(20_000), organization, Context.user())
    expect(insert.mock.calls[0][0].networkRateLimit).toEqual({
      requested: { txKbps: 20_000 },
      effective: { ...inherited, txKbps: 20_000 },
    })
  })

  it('refuses a request above the ceiling before any insert or dispatch', async () => {
    await expect(service.create(request(100_001), organization, Context.user())).rejects.toMatchObject({
      status: 400,
      response: { code: 'invalid_argument', message: expect.stringContaining('tx_kbps 100001') },
    })
    expect(insert).not.toHaveBeenCalled()
    expect(runnerService.getRandomAvailableRunner).not.toHaveBeenCalled()
  })

  it('refuses every network-enabled request, even an unshaped one, while the policy is unverified', async () => {
    resolve.mockResolvedValue({ ...policy, networkUnverified: true })
    for (const dto of [request(), request(0), request(20_000)]) {
      await expect(service.create(dto, organization, Context.user())).rejects.toMatchObject({
        status: 503,
        response: { code: 'upstream_unavailable' },
      })
    }
    expect(insert).not.toHaveBeenCalled()
    expect(runnerService.getRandomAvailableRunner).not.toHaveBeenCalled()
  })
})
