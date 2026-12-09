/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { BasicTracerProvider, InMemorySpanExporter, SimpleSpanProcessor } from '@opentelemetry/sdk-trace-base'
import { AsyncLocalStorageContextManager } from '@opentelemetry/context-async-hooks'
import { context, trace } from '@opentelemetry/api'
import { NO_AVAILABLE_RUNNERS, RunnerService } from './runner.service'
import { BadRequestError } from '../../exceptions/bad-request.exception'
import type { Runner } from '../entities/runner.entity'

describe('RunnerService.getRandomAvailableRunner round-robin selection', () => {
  const spanExporter = new InMemorySpanExporter()
  const tracerProvider = new BasicTracerProvider({ spanProcessors: [new SimpleSpanProcessor(spanExporter)] })

  beforeAll(() => {
    trace.setGlobalTracerProvider(tracerProvider)
    // NodeSDK registers this in production; without it the span set by the
    // WithSpan decorator is lost across the awaited candidate query.
    context.setGlobalContextManager(new AsyncLocalStorageContextManager().enable())
  })

  type Scored = Pick<Runner, 'id' | 'availabilityScore'>

  function runner(id: string, availabilityScore: number): Scored {
    return { id, availabilityScore }
  }

  /** Selection reads the repository through the branch's singleflight + snapshot cache stubs. */
  function serviceWithFinder(find: jest.Mock): RunnerService {
    const service = Object.create(RunnerService.prototype) as RunnerService
    return Object.assign(service, {
      runnerRepository: { find },
      // The stage candidate snapshot is bypassed so every call re-reads the finder.
      topScoreRunnersCache: { get: () => undefined, set: () => undefined },
      lookupSingleflight: { run: (_key: string, loader: () => Promise<unknown>) => loader() },
    })
  }

  async function picks(service: RunnerService, times: number): Promise<string[]> {
    const ids: string[] = []
    for (let i = 0; i < times; i++) {
      ids.push((await service.getRandomAvailableRunner({ availabilityScoreThreshold: 1 })).id)
    }
    return ids
  }

  it('visits every candidate exactly once across N consecutive selections', async () => {
    const candidates = [runner('e', 10), runner('a', 90), runner('c', 50), runner('b', 70), runner('d', 30)]
    const find = jest.fn().mockResolvedValue([...candidates])
    const service = serviceWithFinder(find)

    const picked = await picks(service, candidates.length)
    expect(new Set(picked).size).toBe(candidates.length)
    expect(new Set(picked)).toEqual(new Set(['a', 'b', 'c', 'd', 'e']))
  })

  it('maps a step to the same runner regardless of score reshuffles between calls', async () => {
    const candidates = [runner('a', 90), runner('b', 80), runner('c', 70), runner('d', 60)]
    // Each call reports a different score order, as live health updates would.
    let call = 0
    const orders = [[candidates[0], candidates[1], candidates[2], candidates[3]]]
    orders.push([candidates[3], candidates[2], candidates[1], candidates[0]])
    orders.push([candidates[1], candidates[3], candidates[0], candidates[2]])
    orders.push([candidates[2], candidates[0], candidates[3], candidates[1]])
    const find = jest.fn().mockImplementation(async () => orders[call++ % orders.length])
    const service = serviceWithFinder(find)

    const picked = await picks(service, candidates.length)
    expect(new Set(picked).size).toBe(candidates.length)
    expect(new Set(picked)).toEqual(new Set(['a', 'b', 'c', 'd']))
  })

  it('keeps stepping evenly when the eligible set shrinks mid-stream', async () => {
    const five = [runner('a', 90), runner('b', 80), runner('c', 70), runner('d', 60), runner('e', 50)]
    const three = [runner('a', 90), runner('b', 80), runner('c', 70)]
    const find = jest
      .fn()
      .mockResolvedValueOnce([...five])
      .mockResolvedValueOnce([...five])
      .mockResolvedValueOnce([...five])
      .mockResolvedValueOnce([...three])
      .mockResolvedValueOnce([...three])
      .mockResolvedValueOnce([...three])
    const service = serviceWithFinder(find)

    await picks(service, 3) // drain on the five-runner ring first
    const afterShrink = await picks(service, 3)
    expect(new Set(afterShrink).size).toBe(3)
    expect(new Set(afterShrink)).toEqual(new Set(['a', 'b', 'c']))
  })

  it('rejects with NO_AVAILABLE_RUNNERS when nothing is eligible', async () => {
    const service = serviceWithFinder(jest.fn().mockResolvedValue([]))

    await expect(service.getRandomAvailableRunner({ availabilityScoreThreshold: 1 })).rejects.toThrow(
      new BadRequestError(NO_AVAILABLE_RUNNERS).message,
    )
  })

  it('tags the runner_select span with the assigned runner id', async () => {
    spanExporter.reset()
    const candidates = [runner('b', 80), runner('a', 90)]
    const service = serviceWithFinder(jest.fn().mockResolvedValue([...candidates]))

    const picked = await service.getRandomAvailableRunner({ availabilityScoreThreshold: 1 })

    const spans = spanExporter.getFinishedSpans().filter((span) => span.name === 'box.runner_select')
    expect(spans).toHaveLength(1)
    expect(spans[0].attributes['box.runner_id']).toBe(picked.id)
  })
})
