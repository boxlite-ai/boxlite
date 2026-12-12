/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import type { EntityManager } from 'typeorm'
import { Box } from '../entities/box.entity'
import { MAX_OUTBOUND_ATTEMPTS, outboundAttempts, OutboundControlRecord } from '../entities/outbound-control-record'
import { BoxDesiredState } from '../enums/box-desired-state.enum'
import { BoxState } from '../enums/box-state.enum'
import { OutboundControl, OutboundSnapshot } from '../runner-adapter/outbound-control'
import { OutboundPolicyCoordinator } from '../services/outbound-policy.coordinator'
import { OutboundPolicyStore, outboundRecord } from './outbound-policy.store'

const policy = { mode: 'enabled' as const, allow_net: [] }
const initial = { revision: 'initial', policy }
const disabled = { mode: 'disabled' as const, allow_net: [] }
const earlierAttempt = {
  expected: 'initial',
  candidate: { revision: 'older', policy },
  runnerId: 'runner',
}
const reserved: OutboundControlRecord = { version: 1, revision: 'initial', pending: earlierAttempt }

function memoryStore(record: OutboundControlRecord, rejectDisabled = false) {
  let saved = structuredClone(record)
  let persisted = initial as OutboundSnapshot
  const entry = () => ({
    box: {
      id: 'box',
      state: BoxState.STARTED,
      desiredState: BoxDesiredState.STARTED,
      runnerId: 'runner',
      outboundControl: structuredClone(saved),
      outboundEnabled: persisted.policy.mode === 'enabled',
      outboundAllowNet: persisted.policy.allow_net,
    } as Box,
    manager: {} as EntityManager,
  })
  async function read(id: string, org: string): Promise<Box>
  async function read<T>(id: string, org: string, run: (value: ReturnType<typeof entry>) => Promise<T>): Promise<T>
  async function read<T>(_id: string, _org: string, run?: (value: ReturnType<typeof entry>) => Promise<T>) {
    const value = entry()
    return run ? run(value) : value.box
  }
  const locked: OutboundPolicyStore['locked'] = async (_id, _org, run) => {
    const { box, manager } = entry()
    let next = saved
    let nextPolicy = persisted
    const result = await run({
      box,
      manager,
      beforeDispatch: async () => ({ signal: new AbortController().signal, check: () => undefined }),
      write: async (record, confirmed) => {
        if (rejectDisabled && confirmed?.policy.mode === 'disabled') throw new Error('refused publication')
        outboundRecord({ outboundControl: record } as Box)
        next = record
        box.outboundControl = record
        if (confirmed) nextPolicy = confirmed
      },
    })
    saved = next
    persisted = nextPolicy
    return result
  }
  return { store: { read, locked } as OutboundPolicyStore, saved: () => saved, persisted: () => persisted }
}

it.each(['earlier policy confirmed', 'refused candidate live', 'readback unavailable', 'no live observation'] as const)(
  'retains the required intent after a CAS refusal with %s',
  async (readback) => {
    const { store, saved } = memoryStore(reserved)
    let dispatched: OutboundSnapshot | undefined
    const adapter: OutboundControl = {
      status: async () => {
        if (dispatched && readback === 'readback unavailable') throw new Error('status unavailable')
        if (dispatched && readback === 'no live observation') {
          return { persisted: initial, observed: null, application_state: 'uncertain' }
        }
        if (dispatched && readback === 'refused candidate live') {
          return {
            persisted: initial,
            observed: { ...dispatched, application_state: 'pending' },
            application_state: 'pending',
            pending_revision: dispatched.revision,
          }
        }
        return {
          persisted: initial,
          observed: { ...initial, application_state: 'confirmed' },
          application_state: 'confirmed',
        }
      },
      replace: async (_expected, candidate) => {
        dispatched = candidate
        return 'precondition_failed'
      },
      recover: async () => {
        throw new Error('unexpected recovery request')
      },
    }
    const coordinator = new OutboundPolicyCoordinator(store, async () => adapter)

    await expect(coordinator.replace('box', 'org', disabled)).rejects.toMatchObject({ status: 409 })
    expect(dispatched).toBeDefined()
    expect(saved()).toEqual(
      readback === 'earlier policy confirmed'
        ? reserved
        : {
            ...reserved,
            earlier: [earlierAttempt],
            pending: { expected: 'initial', candidate: dispatched, runnerId: 'runner' },
          },
    )
  },
)

it.each(['confirmed predecessor', 'unobserved predecessor', 'unidentified boot', 'mixed API readers'] as const)(
  'handles a publication failure at capacity with %s',
  async (evidence) => {
    const earlier = Array.from({ length: MAX_OUTBOUND_ATTEMPTS - 2 }, (_, index) => ({
      ...earlierAttempt,
      candidate: { revision: `earlier-${index}`, policy },
    }))
    const { store, saved, persisted } = memoryStore({ ...reserved, earlier }, true)
    let live: OutboundSnapshot = initial
    const boot = evidence === 'unidentified boot' ? undefined : 'boot'
    const writes: { expected: string; candidate: OutboundSnapshot; record: OutboundControlRecord }[] = []
    const apply = async (expected: string, candidate: OutboundSnapshot) => {
      if (expected !== live.revision) return 'precondition_failed' as const
      writes.push({ expected, candidate, record: structuredClone(saved()) })
      live = candidate
      return 'applied' as const
    }
    const adapter: OutboundControl = {
      status: async () => {
        if (
          evidence === 'unobserved predecessor' &&
          live.revision === initial.revision &&
          saved().pending?.candidate.policy.mode === 'disabled'
        ) {
          return { persisted: live, observed: null, application_state: 'uncertain', boot_id: boot, recovery: true }
        }
        return {
          persisted: live,
          observed: { ...live, application_state: 'confirmed' },
          application_state: 'confirmed',
          ...(boot ? { boot_id: boot, recovery: true } : {}),
        }
      },
      replace: apply,
      recover: async (expectedBoot, expected, candidate) => {
        expect(expectedBoot).toBe(boot)
        return apply(expected, candidate)
      },
    }

    const coordinator = new OutboundPolicyCoordinator(store, async () => adapter, evidence !== 'mixed API readers')
    await expect(coordinator.replace('box', 'org', disabled)).rejects.toThrow('refused publication')

    if (evidence !== 'confirmed predecessor') {
      expect(writes).toHaveLength(1)
      expect(saved().pending?.candidate).toEqual(live)
      expect(persisted()).toEqual(initial)
      return
    }
    expect(writes).toHaveLength(2)
    expect(outboundAttempts(writes[0].record)).toHaveLength(MAX_OUTBOUND_ATTEMPTS)
    expect(outboundAttempts(writes[1].record)).toHaveLength(MAX_OUTBOUND_ATTEMPTS + 1)
    expect(writes[1].record.version).toBe(2)
    expect(writes[1].expected).toBe(writes[0].candidate.revision)
    expect(writes[1].candidate.policy).toEqual(policy)
    expect(saved()).toEqual({ version: 1, revision: live.revision })
    expect(persisted()).toEqual(live)
  },
)
