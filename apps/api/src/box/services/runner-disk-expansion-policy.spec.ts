/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { runnerDiskConfig } from '../../config/configuration'
import { DiskReading, RunnerDiskExpansionPolicy } from './runner-disk-expansion-policy'

const policy = new RunnerDiskExpansionPolicy(runnerDiskConfig({}).expansion)
const minute = 60_000

function point(usedGiB: number, roundMinute: number, capacityGiB = 200): DiskReading {
  return { roundMinute, observedAtMs: roundMinute * minute, diskKey: 'a', capacityGiB, usedGiB }
}

function replay(points: DiskReading[], age = 0, capGiB = 4096) {
  const current = points[points.length - 1]
  return policy.decide({ current, previous: points.slice(-6, -1), nowMs: current.observedAtMs + age, capGiB })
}

function first(usage: number[], capacity = 200) {
  const history: DiskReading[] = []
  for (const [index, used] of usage.entries()) {
    history.push(point(used, index, capacity))
    const decision = replay(history)
    if (decision.action === 'expand') return { round: index + 1, reason: decision.reason, target: decision.toGiB }
  }
  return undefined
}

describe('RunnerDiskExpansionPolicy', () => {
  it.each([
    [158, 159, 161, 159, 158],
    [161, 161, 159, 161, 161, 161],
    [161, 162, 163, 164, 161, 159],
    [160, 160, 160, 160, 160],
    [150, 150, 159, 159, 168],
    [150, 150, 169],
    [140, 152, 153],
    [150, 151, 159],
  ])('waits on %j and subsequent readings', (...usage) => {
    expect(first(usage)).toBeUndefined()
  })

  it('replays the estimated issue heartbeat with realistic delay and filesystem overhead', () => {
    const points = [99.4, 101.2257, 103].map((used, i) => point(used, i, 195.8027))
    expect(replay(points, 30_000)).toEqual({ action: 'hold', reason: 'healthy' })
  })

  it.each([
    [[180], 1, 'critical'],
    [[144, 150, 156], 3, 'deadline'],
    [[140, 146, 152], 3, 'deadline'],
    [[161, 161, 161, 161, 161], 5, 'sustained'],
    [[161, 162, 163, 164, 161, 161], 6, 'sustained'],
    [[177, 177, 177, 177, 175, 173, 171, 171], 8, 'sustained'],
    [[161, 162, 163, 164, 162.01], 5, 'sustained'],
  ] as const)('acts at the first justified round for %j', (usage, round, reason) => {
    expect(first([...usage])).toEqual({ round, reason, target: 250 })
  })

  it.each([
    [60, 100, 80],
    [195.8027, 400, 245],
    [200, 230.1, 231],
    [2048, 4096, 2560],
    [200, 4096, 250],
  ])('sizes from filesystem %d and cap %d', (capacity, cap, target) => {
    expect(replay([point(capacity, 0, capacity)], 0, cap)).toMatchObject({ toGiB: target })
  })

  it.each([
    [195.8, [176.22], 'critical'],
    [195.8, [176.219999], 'observing'],
    [200, [149, 154.1, 159.2], 'deadline'],
    [200, [149, 154.1, 159.199999], 'healthy'],
    [195.8, [170, 170, 170, 170, 168.042], 'recovering'],
    [195.8, [170, 170, 170, 170, 168.042001], 'sustained'],
  ] as const)('compares fractional thresholds at %d GiB for %j', (capacity, usage, reason) => {
    expect(replay(usage.map((u, i) => point(u, i, capacity))).reason).toBe(reason)
  })

  it('checks the device tolerance and validates untrusted numbers', () => {
    expect(replay([point(195, 0, 195)], 0, 200).reason).toBe('at_cap')
    for (const invalid of [NaN, Infinity, -1, 0]) {
      expect(replay([point(190, 0)], 0, invalid).action).toBe('hold')
      expect(replay([point(0, 0, invalid)]).action).toBe('hold')
    }
    for (const used of [-1, 201, Infinity, NaN]) expect(replay([point(used, 1)]).action).toBe('hold')
  })

  it('charges report age against the deadline and rejects future or expired data', () => {
    const history = [137, 143, 149].map((u, i) => point(u, i))
    expect(replay(history, 29999).action).toBe('hold')
    expect(replay(history, 30000).reason).toBe('deadline')
    expect(replay([point(180, 0)], 60000).reason).toBe('critical')
    for (const age of [-1, 60001, NaN]) expect(replay([point(180, 0)], age).reason).toBe('stale')
  })

  it('measures the actual span, independently of five round numbers', () => {
    const history = [161, 161, 161, 161, 161].map((u, i) => point(u, i))
    for (const ms of [209999, 210000]) {
      history[4] = { ...history[4], observedAtMs: ms }
      expect(replay(history).action).toBe(ms === 210000 ? 'expand' : 'hold')
    }
  })

  it.each([
    [29999, false],
    [30000, true],
    [90000, true],
    [90001, false],
  ])('bounds rate intervals at %d ms', (gap, allowed) => {
    const history = [
      point(120, 0),
      { ...point(140, 1), observedAtMs: gap },
      { ...point(160, 2), observedAtMs: gap + minute },
    ]
    expect(replay(history).action).toBe(allowed ? 'expand' : 'hold')
  })

  it('cannot count the same report twice, even for critical space', () => {
    const current = point(190, 1)
    expect(replay([point(190, 0), { ...current, observedAtMs: 0 }], minute).reason).toBe('stale')
    const history = [
      point(144, 0),
      { ...point(144, 1), observedAtMs: 0 },
      { ...point(153, 2), observedAtMs: 90000 },
      { ...point(159, 3), observedAtMs: 150000 },
    ]
    expect(replay(history).action).toBe('hold')
    history[1] = { ...point(144, 1), observedAtMs: 30000 }
    expect(replay(history).reason).toBe('deadline')
  })

  it('resets rates at every discontinuity and never masks a fresh critical point', () => {
    for (const change of [
      { roundMinute: 0 },
      { observedAtMs: -1 },
      { diskKey: 'b' },
      { capacityGiB: 190 },
      { usedGiB: NaN },
    ]) {
      const previous = [point(144, 0), { ...point(150, 1), ...change }]
      expect(replay([...previous, point(156, 2)]).action).toBe('hold')
      expect(replay([...previous, point(180, 2)]).reason).toBe('critical')
    }
  })

  it('exhausts five-point combinations around the ordinary line at three disk sizes', () => {
    for (const capacity of [100, 200, 2048]) {
      const line = capacity * 0.8
      const critical = capacity - Math.min(capacity / 10, 20)
      const values = [line - 1, line, line + 1, line + 2, critical]
      for (let code = 0; code < values.length ** 5; code++) {
        const usage = Array.from({ length: 5 }, (_, i) => values[Math.floor(code / values.length ** i) % values.length])
        const decision = first(usage, capacity)
        const urgent = usage.indexOf(critical)
        if (urgent >= 0) expect(decision?.round).toBe(urgent + 1)
        else if (usage.some((u) => u <= line)) expect(decision).toBeUndefined()
        else expect(decision?.round).toBe(usage[3] - usage[4] >= capacity / 100 ? undefined : 5)
      }
    }
  })

  it('measures early purchases on 630 falling traces and lateness on 42 sustained writes', () => {
    let falls = 0,
      short = 0,
      slight = 0,
      slowHits = 0
    const late = [0, 0, 0]
    for (const start of [90, 120, 140, 150, 155, 159]) {
      for (const rate of [1, 2, 3, 4, 5, 6, 8]) {
        for (const peak of [161, 163, 165, 167, 169]) {
          for (const duration of [1, 2, 3]) {
            const usage = [start]
            for (let u = start + rate; u < peak; u += rate) usage.push(u)
            usage.push(...Array(duration).fill(peak), start)
            const hit = first(usage)
            if (!hit) continue
            expect(hit.target).toBe(250)
            falls++
            if (usage.filter((u) => u > 160).length > 3) continue
            short++
            if (peak > 163) continue
            slight++
            if (rate <= 4) slowHits++
          }
        }
        const usage = Array.from({ length: 1 + Math.floor((200 - start) / rate) }, (_, i) => start + i * rate)
        const hit = first(usage)
        const free = hit ? 200 - usage[hit.round - 1] : 0
        for (const [i, delay] of [5.2, 7, 10].entries()) if (free <= rate * delay) late[i]++
      }
    }
    expect({ falls, short, slight, slowHits, late }).toEqual({
      falls: 329,
      short: 159,
      slight: 65,
      slowHits: 0,
      late: [4, 9, 30],
    })
  })

  it.each([
    [144, [250]],
    [198, [250, 306]],
    [204, [250, 306]],
  ])('replays four hours after growth levels off at %d', (plateau, expected) => {
    const purchases: number[] = []
    const history: DiskReading[] = []
    let capacity = 200,
      pendingUntil = -1
    for (let t = 0; t <= 242; t++) {
      if (t === pendingUntil) capacity = purchases[purchases.length - 1] * 0.979
      const used = t >= 9 ? Math.min(plateau, 144 + t * 6) : 144 + t * 6
      expect(used).toBeLessThan(capacity)
      history.push(point(used, t, capacity))
      if (t < pendingUntil || purchases.length === 2) continue
      const decision = replay(history)
      if (decision.action === 'expand') {
        expect(t).toBe(purchases.length === 0 ? 2 : 13)
        purchases.push(decision.toGiB)
        pendingUntil = t + 7
      }
    }
    expect(purchases).toEqual(expected)
  })
})
