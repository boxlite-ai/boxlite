/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { RunnerService } from './runner.service'

describe('RunnerService lookup caching', () => {
  function makeService() {
    const runner = { id: 'runner-1', apiVersion: '2', state: 'ready' }
    const runnerRepository = {
      findOne: jest.fn().mockResolvedValue(runner),
      findOneOrFail: jest.fn().mockResolvedValue(runner),
      update: jest.fn().mockResolvedValue({ affected: 1 }),
    }
    const queryCache = { remove: jest.fn().mockResolvedValue(undefined) }
    const service = new RunnerService(
      runnerRepository as any,
      {} as any,
      {} as any,
      {} as any,
      { getOrThrow: jest.fn().mockReturnValue(1) } as any,
      {} as any,
      {} as any,
      { queryResultCache: queryCache } as any,
      {} as any,
    )
    return { service, runner, runnerRepository, queryCache }
  }

  it('coalesces cold reads, reuses the local snapshot and returns independent entities', async () => {
    const { service, runner, runnerRepository } = makeService()
    let release!: (value: typeof runner) => void
    runnerRepository.findOne.mockReturnValue(new Promise((resolve) => (release = resolve)))

    const first = service.findOne('runner-1')
    const second = service.findOne('runner-1')
    await Promise.resolve()
    expect(runnerRepository.findOne).toHaveBeenCalledTimes(1)
    release(runner)
    const [left, right] = await Promise.all([first, second])
    const third = await service.findOne('runner-1')

    expect(runnerRepository.findOne).toHaveBeenCalledTimes(1)
    expect(left).toEqual(runner)
    expect(left).not.toBe(right)
    expect(third).not.toBe(left)
  })

  it('revalidates after the three-second local TTL', async () => {
    const { service, runnerRepository } = makeService()
    const now = jest.spyOn(Date, 'now').mockReturnValue(1_000)
    try {
      await service.findOne('runner-1')
      now.mockReturnValue(5_000)
      await service.findOne('runner-1')
      expect(runnerRepository.findOne).toHaveBeenCalledTimes(2)
    } finally {
      now.mockRestore()
    }
  })

  it('invalidates local and shared apiVersion caches when the version changes', async () => {
    const { service, runnerRepository, queryCache } = makeService()
    await service.getRunnerApiVersion('runner-1')

    await (service as any).updateRunner('runner-1', { apiVersion: '3' })
    await service.getRunnerApiVersion('runner-1')

    expect(queryCache.remove).toHaveBeenCalledWith(['runner:lookup:by-id:runner-1', 'runner:apiVersion:runner-1'])
    expect(runnerRepository.findOneOrFail).toHaveBeenCalledTimes(2)
  })
})
