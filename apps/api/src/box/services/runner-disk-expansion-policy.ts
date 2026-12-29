/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

export const MINUTE_MS = 60_000
export const CONFIRMATION_ROUNDS = 5
const RESIZE_MINUTES = 7

export type DiskReading = Readonly<{
  roundMinute: number
  observedAtMs: number
  diskKey: string
  capacityGiB: number
  usedGiB: number
}>

type Settings = { triggerPercentage: number; stepPercentage: number; headroomFloorGiB: number }
type Input = {
  current: DiskReading
  previous: readonly DiskReading[]
  nowMs: number
  capGiB: number
}

export type ExpansionDecision =
  | { action: 'hold'; reason: 'invalid' | 'stale' | 'healthy' | 'observing' | 'recovering' | 'at_cap' }
  | {
      action: 'expand'
      reason: 'critical' | 'deadline' | 'sustained'
      threshold: number
      step: number
      toGiB: number
      readings: readonly DiskReading[]
    }

// ext4 metadata consumes ~2.1% of a typical data device. Confirmation,
// exhaustion and recovery must all compare filesystem to device the same way.
export const CONFIRM_TOLERANCE_RATIO = 0.975
export function deviceReachedGiB(reportedFsGiB: number, targetDeviceGiB: number): boolean {
  return reportedFsGiB >= targetDeviceGiB * CONFIRM_TOLERANCE_RATIO
}

export function validUsage(capacity: number, used: number): boolean {
  return Number.isFinite(capacity) && capacity > 0 && Number.isFinite(used) && used >= 0 && used <= capacity
}

export function freshReading(point: DiskReading, nowMs: number): boolean {
  const age = nowMs - point.observedAtMs
  return !!point.diskKey && validUsage(point.capacityGiB, point.usedGiB) && age >= 0 && age <= MINUTE_MS
}

/** The sixth candidate disambiguates a repeat at the left edge. Never move a report to a later round. */
function continuousReadings(current: DiskReading, previous: readonly DiskReading[]): DiskReading[] {
  const readings: DiskReading[] = []
  let last: DiskReading | undefined
  for (const point of [...previous, current]) {
    if (point.roundMinute < current.roundMinute - CONFIRMATION_ROUNDS) continue
    if (
      point.diskKey !== current.diskKey ||
      point.capacityGiB !== current.capacityGiB ||
      !Number.isFinite(point.observedAtMs) ||
      !validUsage(point.capacityGiB, point.usedGiB)
    ) {
      readings.length = 0
      last = undefined
      continue
    }
    if (last) {
      const gap = point.observedAtMs - last.observedAtMs
      if (point.roundMinute === last.roundMinute && point === current) return []
      if (point.roundMinute !== last.roundMinute + 1 || gap <= 0 || gap > 90_000) readings.length = 0
      if (gap === 0) continue
    }
    last = point
    readings.push(point)
  }
  return readings.slice(-CONFIRMATION_ROUNDS)
}

function rate(a: DiskReading, b: DiskReading): number {
  const elapsed = b.observedAtMs - a.observedAtMs
  return elapsed < 30_000 ? 0 : ((b.usedGiB - a.usedGiB) * MINUTE_MS) / elapsed
}

/** Only the deadline depends on write speed. A burst cannot increase the purchase size. */
export class RunnerDiskExpansionPolicy {
  constructor(private readonly settings: Readonly<Settings>) {}

  decide({ current, previous, nowMs, capGiB }: Input): ExpansionDecision {
    const { capacityGiB: capacity, usedGiB: used } = current
    if (!Number.isFinite(capGiB) || capGiB <= 0 || !validUsage(capacity, used) || !current.diskKey) {
      return { action: 'hold', reason: 'invalid' }
    }
    if (!freshReading(current, nowMs)) return { action: 'hold', reason: 'stale' }
    if (deviceReachedGiB(capacity, capGiB)) return { action: 'hold', reason: 'at_cap' }
    const readings = continuousReadings(current, previous)
    if (!readings.length) return { action: 'hold', reason: 'stale' }

    const { triggerPercentage, stepPercentage, headroomFloorGiB } = this.settings
    const free = capacity - used
    // Subtracting two GiB readings loses precision. The deadline can amplify
    // that error by 9 min / 30 s = 18. This margin is half a byte at 64 TiB.
    const rounding = 32 * Number.EPSILON * capacity
    const ordinary = Math.max((capacity * triggerPercentage) / 100, headroomFloorGiB)
    const critical = Math.min(ordinary / 2, 20)
    const step = Math.max(headroomFloorGiB, (capacity * stepPercentage) / 100)
    const toGiB = Math.ceil(Math.min(capGiB, capacity + step))
    if (free <= critical + rounding)
      return { action: 'expand', reason: 'critical', threshold: critical, step, toGiB, readings }

    const prior = readings[readings.length - 2]
    if (readings.length >= 3) {
      const slower = Math.min(rate(readings[readings.length - 3], prior), rate(prior, current))
      const deadline = slower * (RESIZE_MINUTES + 1 + (nowMs - current.observedAtMs) / MINUTE_MS)
      if (slower > 0 && free <= deadline + rounding)
        return { action: 'expand', reason: 'deadline', threshold: deadline, step, toGiB, readings }
    }
    const usedLimit = capacity - ordinary + rounding
    if (used <= usedLimit) return { action: 'hold', reason: 'healthy' }
    if (
      readings.length < CONFIRMATION_ROUNDS ||
      current.observedAtMs - readings[0].observedAtMs < 210_000 ||
      readings.some((point) => point.usedGiB <= usedLimit)
    ) {
      return { action: 'hold', reason: 'observing' }
    }
    if (prior.usedGiB - used + rounding >= capacity * 0.01) return { action: 'hold', reason: 'recovering' }
    return { action: 'expand', reason: 'sustained', threshold: ordinary, step, toGiB, readings }
  }
}
