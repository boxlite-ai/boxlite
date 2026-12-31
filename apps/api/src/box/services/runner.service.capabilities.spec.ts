/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { validateSync } from 'class-validator'
import { RunnerService } from './runner.service'
import { RunnerHealthcheckDto } from '../dto/runner-health.dto'
import { RunnerState } from '../enums/runner-state.enum'
import { TtlLruCache } from '../../common/utils/ttl-lru-cache.util'
import { Singleflight } from '../../common/utils/singleflight.util'
import type { Runner } from '../entities/runner.entity'

describe('RunnerService.findAvailableRunners capability filtering', () => {
  const capable = { id: 'memory-runner', availabilityScore: 50, capabilities: ['filestore', 'memory_checkpoint'] }
  const undeclared = { id: 'undeclared-runner', availabilityScore: 90, capabilities: null }
  const unrelated = { id: 'filestore-runner', availabilityScore: 80, capabilities: ['filestore'] }

  function serviceWithRunners(runners: Pick<Runner, 'id' | 'availabilityScore' | 'capabilities'>[]): RunnerService {
    const service = Object.create(RunnerService.prototype) as RunnerService
    // Object.create skips the constructor, so the candidate cache and its
    // singleflight are supplied by hand for the top-score fast path.
    return Object.assign(service, {
      runnerRepository: { find: jest.fn().mockResolvedValue(runners) },
      topScoreRunnersCache: new TtlLruCache<string, Runner[]>(1_000, 2_000),
      runnerLookupCache: new TtlLruCache<string, Runner>(10_000, 5_000),
      runnerApiVersionCache: new TtlLruCache<string, string>(10_000, 3_600_000),
      lookupSingleflight: new Singleflight(),
      runnerSelectionGeneration: 0,
      runnerLookupGeneration: 0,
      logger: { warn: jest.fn() },
    })
  }

  it('excludes runners with no declaration or without the required capability', async () => {
    const service = serviceWithRunners([undeclared, capable, unrelated])
    await expect(
      service.findAvailableRunners({ availabilityScoreThreshold: 1, requiredCapability: 'memory_checkpoint' }),
    ).resolves.toEqual([capable])
  })

  it('filters out higher-scoring incompatible runners before taking the top ten', async () => {
    const incompatible = Array.from({ length: 10 }, (_, index) => ({ ...unrelated, id: `filestore-${index}` }))
    const service = serviceWithRunners([...incompatible, capable])
    await expect(
      service.findAvailableRunners({ availabilityScoreThreshold: 1, requiredCapability: 'memory_checkpoint' }),
    ).resolves.toEqual([capable])
  })

  it('combines v2 outbound and mount requirements before scoring and caching', async () => {
    const matches = { ...capable, apiVersion: '2', capabilities: ['extended-outbound', 'filestore'] }
    const old = { ...matches, apiVersion: '0', id: 'old', availabilityScore: 99 }
    const incompatible = Array.from({ length: 10 }, (_, index) => ({
      ...unrelated,
      apiVersion: '2',
      id: 'old-' + index,
    }))
    const service = serviceWithRunners([...incompatible, old, matches])
    const ordinary = { availabilityScoreThreshold: 1, requiredCapability: 'filestore' }
    expect(await service.findAvailableRunners(ordinary)).toHaveLength(10)
    await expect(service.findAvailableRunners({ ...ordinary, requiresExtendedOutbound: true })).resolves.toEqual([
      matches,
    ])
  })

  it('keeps only runners declaring network-rate-limit before the score limit, and explains a refusal', async () => {
    const shaped = { ...capable, id: 'shaped', capabilities: ['network-rate-limit', 'filestore'] }
    const plain = { ...capable, id: 'plain', capabilities: ['filestore'] }
    const service = serviceWithRunners([plain, shaped])
    await expect(
      service.findAvailableRunners({ availabilityScoreThreshold: 1, requiresNetworkRateLimit: true }),
    ).resolves.toEqual([shaped])

    const onlyPlain = serviceWithRunners([plain])
    await expect(
      onlyPlain.findAvailableRunners({ availabilityScoreThreshold: 1, requiresNetworkRateLimit: true }),
    ).resolves.toEqual([])
    await expect(
      onlyPlain.getRandomAvailableRunner({ availabilityScoreThreshold: 1, requiresNetworkRateLimit: true }),
    ).rejects.toMatchObject({ status: 400 })
    await expect(
      serviceWithRunners([]).getRandomAvailableRunner({
        availabilityScoreThreshold: 1,
        requiresNetworkRateLimit: true,
      }),
    ).rejects.toMatchObject({ status: 503 })
  })

  it('filters native IPv6 before the score limit and distinguishes cached IPv4 candidates', async () => {
    const v4 = Array.from({ length: 11 }, (_, i) => ({
      ...capable,
      id: String(i),
      apiVersion: '2',
      availabilityScore: 99,
      capabilities: ['extended-outbound'],
    }))
    const dual = { ...capable, id: 'dual', apiVersion: '2', capabilities: ['extended-outbound', 'extended_dual_stack'] }
    const service = serviceWithRunners([...v4, dual])
    const params = { availabilityScoreThreshold: 1, requiresExtendedOutbound: true }
    expect(await service.findAvailableRunners(params)).toHaveLength(10)
    await expect(service.findAvailableRunners({ ...params, requiresNativeIPv6: true })).resolves.toEqual([dual])
    await expect(
      serviceWithRunners(v4).getRandomAvailableRunner({ ...params, requiresNativeIPv6: true }),
    ).rejects.toThrow('IPv6')
  })

  it('keeps runners regardless of capability when none is required', async () => {
    const service = serviceWithRunners([capable, unrelated, undeclared])
    await expect(service.findAvailableRunners({ availabilityScoreThreshold: 1 })).resolves.toEqual([
      undeclared,
      unrelated,
      capable,
    ])
  })

  it('filters requiredCpuFingerprint via SQL where and keeps topScoreRunnersCache warm', async () => {
    const service = serviceWithRunners([capable])
    const find = (service as any).runnerRepository.find as jest.Mock
    ;(service as any).configService = { getOrThrow: jest.fn().mockReturnValue(1) }

    await service.findAvailableRunners({
      availabilityScoreThreshold: 1,
      requiredCapability: 'memory_checkpoint',
      requiredCpuFingerprint: 'fp-a',
    })
    await service.findAvailableRunners({
      availabilityScoreThreshold: 1,
      requiredCapability: 'memory_checkpoint',
      requiredCpuFingerprint: 'fp-a',
    })
    await service.findAvailableRunners({
      availabilityScoreThreshold: 1,
      requiredCapability: 'memory_checkpoint',
      requiredCpuFingerprint: 'fp-b',
    })

    expect(find).toHaveBeenCalledTimes(2)
    expect(find).toHaveBeenNthCalledWith(1, {
      where: expect.objectContaining({ cpuFingerprint: 'fp-a' }),
    })
    expect(find).toHaveBeenNthCalledWith(2, {
      where: expect.objectContaining({ cpuFingerprint: 'fp-b' }),
    })
  })
})

describe('Runner CPU metadata declarations', () => {
  it.each([
    [undefined, undefined, null, null],
    ['', '   ', null, null],
    ['  Intel(R) Xeon(R)  ', '  x86_64:intel:6-143-8  ', 'Intel(R) Xeon(R)', 'x86_64:intel:6-143-8'],
  ] as [string | undefined, string | undefined, string | null, string | null][])(
    'normalizes cpuModel=%p cpuFingerprint=%p to %p / %p',
    async (cpuModel, cpuFingerprint, expectedModel, expectedFingerprint) => {
      const service = Object.create(RunnerService.prototype) as RunnerService
      const write = jest.fn().mockResolvedValue(true)
      Object.assign(service, {
        logger: { debug: jest.fn() },
        findOne: jest.fn().mockResolvedValue({ id: 'runner', state: RunnerState.READY }),
        updateRunnerUnlessDecommissioned: write,
        eventEmitter: { emit: jest.fn() },
      })
      await service.updateRunnerHealth('runner', undefined, undefined, undefined, undefined, undefined, 'dev', false, {
        cpuModel,
        cpuFingerprint,
      })
      expect(write).toHaveBeenCalledWith(
        'runner',
        expect.objectContaining({
          cpuModel: expectedModel,
          cpuFingerprint: expectedFingerprint,
        }),
        expect.anything(),
      )
    },
  )

  it('does not overwrite cpu metadata after an info-read failure', async () => {
    const service = Object.create(RunnerService.prototype) as RunnerService
    const write = jest.fn().mockResolvedValue(true)
    Object.assign(service, {
      logger: { debug: jest.fn() },
      findOne: jest.fn().mockResolvedValue({ id: 'runner', state: RunnerState.READY }),
      updateRunnerUnlessDecommissioned: write,
      eventEmitter: { emit: jest.fn() },
    })
    await service.updateRunnerHealth(
      'runner',
      undefined,
      undefined,
      undefined,
      undefined,
      undefined,
      undefined,
      undefined,
      { infoFailed: true, cpuModel: 'AMD EPYC', cpuFingerprint: 'x86_64:amd:25-1-1' },
    )
    expect(write.mock.calls[0][1]).not.toHaveProperty('cpuModel')
    expect(write.mock.calls[0][1]).not.toHaveProperty('cpuFingerprint')
  })

  it.each([
    ['cpuModel', 123],
    ['cpuModel', 'x'.repeat(256)],
    ['cpuFingerprint', 123],
    ['cpuFingerprint', 'x'.repeat(256)],
  ])('rejects invalid %s value %p on the heartbeat boundary', (field, value) => {
    const dto = Object.assign(new RunnerHealthcheckDto(), {
      appVersion: 'dev',
      [field]: value,
    })
    expect(validateSync(dto).map((error) => error.property)).toEqual(expect.arrayContaining([field]))
  })

  it('accepts valid cpuModel and cpuFingerprint up to 255 characters', () => {
    const dto = Object.assign(new RunnerHealthcheckDto(), {
      appVersion: 'dev',
      cpuModel: 'm'.repeat(255),
      cpuFingerprint: 'f'.repeat(255),
    })
    expect(validateSync(dto)).toEqual([])
  })
})

describe('Runner capability declarations', () => {
  it.each([[undefined], [['filestore']], [[]]] as [string[] | undefined][])(
    'persists declaration %p verbatim, absent as null',
    async (capabilities) => {
      const service = Object.create(RunnerService.prototype) as RunnerService
      const write = jest.fn().mockResolvedValue(true)
      Object.assign(service, {
        logger: { debug: jest.fn() },
        findOne: jest.fn().mockResolvedValue({ id: 'runner', state: RunnerState.READY }),
        updateRunnerUnlessDecommissioned: write,
        eventEmitter: { emit: jest.fn() },
      })
      await service.updateRunnerHealth('runner', undefined, undefined, undefined, undefined, undefined, 'dev', false, {
        capabilities,
      })
      expect((service as any).logger.debug).toHaveBeenCalledWith(
        expect.objectContaining({
          event: 'runner.health.persisted',
          runnerId: 'runner',
          appVersion: 'dev',
          capabilities: capabilities ?? [],
          infoFailed: false,
        }),
        'Runner health persisted',
      )
      expect(write).toHaveBeenCalledWith(
        'runner',
        expect.objectContaining({
          capabilities: capabilities ?? null,
        }),
        expect.anything(),
      )
    },
  )

  it('does not replace capabilities after an info-read failure', async () => {
    const service = Object.create(RunnerService.prototype) as RunnerService
    const write = jest.fn().mockResolvedValue(true)
    Object.assign(service, {
      logger: { debug: jest.fn() },
      findOne: jest.fn().mockResolvedValue({ id: 'runner', state: RunnerState.READY }),
      updateRunnerUnlessDecommissioned: write,
      eventEmitter: { emit: jest.fn() },
    })
    await service.updateRunnerHealth(
      'runner',
      undefined,
      undefined,
      undefined,
      undefined,
      undefined,
      undefined,
      undefined,
      { infoFailed: true, capabilities: ['filestore'] },
    )
    expect(write.mock.calls[0][1]).not.toHaveProperty('capabilities')
  })

  it.each([null, 'filestore', 1, ['filestore', 1]])(
    'rejects invalid capabilities %p on the heartbeat boundary',
    (value) => {
      const dto = Object.assign(new RunnerHealthcheckDto(), {
        appVersion: 'dev',
        capabilities: value,
      })
      expect(validateSync(dto).map((error) => error.property)).toEqual(expect.arrayContaining(['capabilities']))
    },
  )
})
