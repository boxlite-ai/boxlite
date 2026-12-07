/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { RunnerService } from './runner.service'
import { BoxClass } from '../enums/box-class.enum'

describe('RunnerService lookup singleflight', () => {
  function makeService() {
    const runner = {
      id: 'runner-1',
      apiVersion: '2',
      class: BoxClass.SMALL,
      unschedulable: false,
      capabilities: ['filestore'],
      dataDiskRef: { provider: 'gcp', project: 'project-1', zone: 'zone-1', diskName: 'disk-1' },
    }
    let release!: (value: typeof runner) => void
    const runnerRepository = {
      findOne: jest.fn(() => new Promise<typeof runner>((resolve) => (release = resolve))),
      findOneOrFail: jest.fn().mockResolvedValue(runner),
      find: jest.fn(),
      save: jest.fn((value) => Promise.resolve(value)),
      update: jest.fn().mockResolvedValue({ affected: 1 }),
    }
    const service = new RunnerService(
      runnerRepository as any,
      {} as any,
      {} as any,
      {} as any,
      { getOrThrow: jest.fn().mockReturnValue(1) } as any,
      {} as any,
      {} as any,
      {} as any,
      {} as any,
    )
    return { service, runnerRepository, release: (value: typeof runner) => release(value), runner }
  }

  it('loads once and returns independent entities to concurrent callers', async () => {
    const { service, runnerRepository, release, runner } = makeService()

    const first = service.findOne('runner-1')
    const second = service.findOne('runner-1')
    await Promise.resolve()
    expect(runnerRepository.findOne).toHaveBeenCalledTimes(1)
    release(runner)
    const [left, right] = await Promise.all([first, second])

    expect(runnerRepository.findOne).toHaveBeenCalledTimes(1)
    expect(left).toEqual(runner)
    expect(right).toEqual(runner)
    expect(left).not.toBe(right)
    left!.unschedulable = true
    left!.capabilities![0] = 'changed'
    left!.dataDiskRef!.diskName = 'changed'
    expect(right).toEqual(runner)
  })

  it('serves subsequent full lookups from the short local cache', async () => {
    const { service, runnerRepository, release, runner } = makeService()
    const finding = service.findOne('runner-1')
    await Promise.resolve()
    release(runner)
    const first = await finding

    const second = await service.findOne('runner-1')

    expect(runnerRepository.findOne).toHaveBeenCalledTimes(1)
    expect(second).toEqual(first)
    expect(second).not.toBe(first)
  })

  it('coalesces identical available-runner queries and caches non-empty results', async () => {
    const { service, runnerRepository, runner } = makeService()
    let release!: (value: (typeof runner)[]) => void
    runnerRepository.find.mockReturnValue(new Promise<(typeof runner)[]>((resolve) => (release = resolve)))

    const params = { regions: ['region-1'], boxClass: runner.class }
    const first = service.getRandomAvailableRunner(params)
    const second = service.getRandomAvailableRunner(params)
    await Promise.resolve()
    release([runner])
    const [left, right] = await Promise.all([first, second])

    expect(runnerRepository.find).toHaveBeenCalledTimes(1)
    expect(left).toEqual(runner)
    expect(right).toEqual(runner)
    expect(left).not.toBe(right)

    const cached = await service.getRandomAvailableRunner(params)
    expect(runnerRepository.find).toHaveBeenCalledTimes(1)
    expect(cached).toEqual(runner)
    expect(cached).not.toBe(left)
  })

  it('expires available-runner results after one second', async () => {
    jest.useFakeTimers()
    try {
      const { service, runnerRepository, runner } = makeService()
      runnerRepository.find.mockResolvedValue([runner])
      const params = { regions: ['region-1'], boxClass: runner.class }

      await service.getRandomAvailableRunner(params)
      jest.advanceTimersByTime(999)
      await service.getRandomAvailableRunner(params)
      expect(runnerRepository.find).toHaveBeenCalledTimes(1)

      jest.advanceTimersByTime(1)
      await service.getRandomAvailableRunner(params)
      expect(runnerRepository.find).toHaveBeenCalledTimes(2)
    } finally {
      jest.useRealTimers()
    }
  })

  it('does not cache an empty available-runner result', async () => {
    const { service, runnerRepository } = makeService()
    runnerRepository.find.mockResolvedValue([])
    const params = { regions: ['region-1'], boxClass: BoxClass.SMALL }

    await service.findAvailableRunners(params)
    await service.findAvailableRunners(params)

    expect(runnerRepository.find).toHaveBeenCalledTimes(2)
  })

  it('invalidates cached available-runner results after a scheduling write', async () => {
    const { service, runnerRepository, runner } = makeService()
    runnerRepository.findOne.mockResolvedValue(runner)
    runnerRepository.find.mockResolvedValue([runner])
    const params = { regions: ['region-1'], boxClass: runner.class }

    await service.getRandomAvailableRunner(params)
    await service.updateSchedulingStatus(runner.id, true)
    await service.getRandomAvailableRunner(params)

    expect(runnerRepository.find).toHaveBeenCalledTimes(2)
  })

  it('keeps cached available-runner results across score-only health writes', async () => {
    const { service, runnerRepository, runner } = makeService()
    runnerRepository.find.mockResolvedValue([runner])
    const params = { regions: ['region-1'], boxClass: runner.class }

    await service.getRandomAvailableRunner(params)
    await (service as any).updateRunner(runner.id, { availabilityScore: 0 })
    await service.getRandomAvailableRunner(params)

    expect(runnerRepository.find).toHaveBeenCalledTimes(1)
  })

  it('reuses apiVersion from the full Runner lookup', async () => {
    const { service, runnerRepository, release, runner } = makeService()
    const finding = service.findOne('runner-1')
    await Promise.resolve()
    release(runner)
    await finding

    await expect(service.getRunnerApiVersion('runner-1')).resolves.toBe('2')

    expect(runnerRepository.findOneOrFail).not.toHaveBeenCalled()
  })
})
