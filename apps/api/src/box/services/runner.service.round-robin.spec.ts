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

  /** Supply each candidate snapshot after the one-second lookup cache. */
  function serviceWithFinder(find: jest.Mock): RunnerService {
    const service = Object.create(RunnerService.prototype) as RunnerService
    return Object.assign(service, { findAvailableRunners: find })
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

  it('rotates through all four ordinary and both privileged candidates when requests alternate', async () => {
    const all = [runner('r0', 90), runner('r1', 80), runner('r2', 70), runner('r3', 60)]
    const find = jest.fn(async ({ requiresPrivileged }) => (requiresPrivileged ? [all[0], all[2]] : [...all]))
    const service = serviceWithFinder(find)
    const ordinary: string[] = []
    const privileged: string[] = []

    for (let i = 0; i < 4; i++) {
      ordinary.push((await service.getRandomAvailableRunner({})).id)
      privileged.push((await service.getRandomAvailableRunner({ requiresPrivileged: true })).id)
    }

    expect(ordinary.sort()).toEqual(['r0', 'r1', 'r2', 'r3'])
    expect(privileged.slice(0, 2).sort()).toEqual(['r0', 'r2'])
    expect(privileged.slice(2)).toEqual(privileged.slice(0, 2))
  })

  it.each([false, true])(
    'starts privileged one step ahead on the same four runners (privileged first: %s)',
    async (privilegedFirst) => {
      const all = [runner('r0', 90), runner('r1', 80), runner('r2', 70), runner('r3', 60)]
      const service = serviceWithFinder(jest.fn(async () => [...all]))
      const ordinary: string[] = []
      const privileged: string[] = []

      for (let i = 0; i < 4; i++) {
        for (const requiresPrivileged of [privilegedFirst, !privilegedFirst]) {
          const picked = await service.getRandomAvailableRunner({ requiresPrivileged })
          const ids = requiresPrivileged ? privileged : ordinary
          ids.push(picked.id)
        }
      }

      expect(new Set(ordinary).size).toBe(4)
      expect(privileged).toEqual([...ordinary.slice(1), ordinary[0]])
    },
  )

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
