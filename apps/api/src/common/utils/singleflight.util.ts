/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { trace, TraceFlags, type Span, type SpanContext } from '@opentelemetry/api'
import { startTimedOperation, type TimedOperation } from '../decorators/otel.decorator'

type WaitName = `${string}.${string}_sf_wait`

// A caller racing one shared read can finish its own timer early. The
// underlying promise and the other callers' timers remain independent.
export type FlightWaitOwner = { finishFlightWait?: TimedOperation['finish'] }

// Key by promise identity: invalidation can replace a loader while its callers
// still wait. Retain only trace IDs, never the lookup key or request context.
const leaders = new WeakMap<Promise<unknown>, SpanContext>()

export function trackFlight<T>(pending: Promise<T>): Promise<T> {
  const leader = trace.getActiveSpan()?.spanContext()
  if (leader && leader.traceFlags & TraceFlags.SAMPLED) leaders.set(pending, leader)
  return pending
}

// A caller racing a deadline finishes the wait at the race, not at the
// potentially much later completion of the shared operation.
export function startFlightWait(name: WaitName, pending: Promise<unknown>) {
  const wait = startTimedOperation(name)
  const leader = leaders.get(pending)
  if (leader) trace.getSpan(wait.ctx)?.addLink({ context: leader })
  return wait
}

export function waitForFlight<T>(name: WaitName, pending: Promise<T>, caller?: FlightWaitOwner): Promise<T> {
  const wait = startFlightWait(name, pending)
  if (caller) caller.finishFlightWait = wait.finish
  void pending.then(
    () => wait.finish('success'),
    () => wait.finish('error'),
  )
  return pending
}

export class Singleflight {
  private readonly inFlight = new Map<string, Promise<unknown>>()

  constructor(private readonly waitName?: WaitName) {}

  // A background update can start work that a later request waits for.
  run<T>(
    key: string,
    loader: () => Promise<T>,
    waitName: WaitName | 'background' | undefined = this.waitName,
    lookupSpan?: Span,
    caller?: FlightWaitOwner,
  ): Promise<T> {
    const existing = this.inFlight.get(key) as Promise<T> | undefined
    lookupSpan?.setAttribute('singleflight.shared', !!existing)
    if (existing) return waitName && waitName !== 'background' ? waitForFlight(waitName, existing, caller) : existing

    const pending = Promise.resolve()
      .then(loader)
      .finally(() => {
        if (this.inFlight.get(key) === pending) this.inFlight.delete(key)
      })
    this.inFlight.set(key, pending)
    return waitName ? trackFlight(pending) : pending
  }
}
