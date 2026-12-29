/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { context } from '@opentelemetry/api'
import { AsyncLocalStorageContextManager } from '@opentelemetry/context-async-hooks'
import { Listener, VerifiedWebhook } from '@boxlite-ai/ci-listener'
import { CiListenerService } from './ci-listener.service'
import { SPAN_SUPPRESSION_KEY } from '../common/utils/span-suppression.util'

function buildService(spanCiListenerEnabled?: boolean) {
  const host = { report: jest.fn(), close: jest.fn() }
  const values: Record<string, unknown> = {
    'ci.workerCPUs': 1,
    'ci.workerMemoryGB': 1,
    'ci.workerImage': 'runner',
    'otel.spanCiListenerEnabled': spanCiListenerEnabled,
  }
  const service = new CiListenerService(
    { app: 'app', initialize: jest.fn(), state: { scans: jest.fn(), activate: jest.fn(async () => true) } } as any,
    host as any,
    { get: (key: string) => values[key] } as any,
    { configured: () => [] } as any,
    { initialize: jest.fn() } as any,
  )
  return { service, host }
}

describe('CI listener span suppression', () => {
  beforeAll(() => context.setGlobalContextManager(new AsyncLocalStorageContextManager().enable()))

  it.each([undefined, false])('runs the background loop inside span suppression: %s', async (spanCiListenerEnabled) => {
    const markers: unknown[] = []
    const run = jest.spyOn(Listener.prototype, 'run').mockImplementation(async () => {
      markers.push(context.active().getValue(SPAN_SUPPRESSION_KEY))
    })
    const { service } = buildService(spanCiListenerEnabled)
    try {
      await service.onModuleInit()
      await service.start()
      await service.onModuleDestroy()
      expect(markers).toEqual([true])
    } finally {
      run.mockRestore()
    }
  })

  it('keeps the background loop traced when the switch is enabled', async () => {
    const markers: unknown[] = []
    const run = jest.spyOn(Listener.prototype, 'run').mockImplementation(async () => {
      markers.push(context.active().getValue(SPAN_SUPPRESSION_KEY))
    })
    const { service } = buildService(true)
    try {
      await service.onModuleInit()
      await service.start()
      await service.onModuleDestroy()
      expect(markers).toEqual([undefined])
    } finally {
      run.mockRestore()
    }
  })

  it('never wraps the webhook receive path', async () => {
    const markers: unknown[] = []
    const run = jest.spyOn(Listener.prototype, 'run').mockResolvedValue(undefined)
    const receive = jest.spyOn(Listener.prototype, 'receive').mockImplementation(async () => {
      markers.push(context.active().getValue(SPAN_SUPPRESSION_KEY))
      return 'stored'
    })
    const { service } = buildService(false)
    try {
      await service.onModuleInit()
      await service.start()
      await expect(service.receive({} as VerifiedWebhook)).resolves.toBe('stored')
      expect(markers).toEqual([undefined])
    } finally {
      run.mockRestore()
      receive.mockRestore()
    }
  })
})

it.each([true, false])('waits for the serving host to activate deployment eligibility: %s', async (eligible) => {
  const run = jest.spyOn(Listener.prototype, 'run').mockResolvedValue(undefined)
  let release!: (eligible: boolean) => void
  const activation = new Promise<boolean>((resolve) => {
    release = resolve
  })
  const activate = jest.fn(() => activation)
  const host = { report: jest.fn(), close: jest.fn() }
  const service = new CiListenerService(
    { app: 'app', initialize: jest.fn(), state: { scans: jest.fn(), activate } } as any,
    host as any,
    { get: (key: string) => ({ 'ci.workerCPUs': 1, 'ci.workerMemoryGB': 1, 'ci.workerImage': 'runner' })[key] } as any,
    { configured: () => [{ settings: jest.fn() }] } as any,
    { initialize: jest.fn() } as any,
  )
  try {
    await service.onModuleInit()
    expect(run).not.toHaveBeenCalled()
    expect(activate).not.toHaveBeenCalled()
    const start = service.start()
    expect(activate).toHaveBeenCalledTimes(1)
    expect(run).not.toHaveBeenCalled()
    release(eligible)
    await start
    await service.start()
    expect(run).toHaveBeenCalledTimes(eligible ? 1 : 0)
  } finally {
    release(false)
    await service.onModuleDestroy()
    run.mockRestore()
  }
})

it('rejects ingress after the hosted scheduler unexpectedly stops', async () => {
  const failure = new Error('scheduler stopped')
  const run = jest.spyOn(Listener.prototype, 'run').mockRejectedValue(failure)
  const receive = jest.spyOn(Listener.prototype, 'receive').mockResolvedValue('stored')
  const host = { report: jest.fn(), close: jest.fn() }
  const service = new CiListenerService(
    { app: 'app', initialize: jest.fn(), state: { scans: jest.fn(), activate: jest.fn(async () => true) } } as any,
    host as any,
    { get: (key: string) => ({ 'ci.workerCPUs': 1, 'ci.workerMemoryGB': 1, 'ci.workerImage': 'runner' })[key] } as any,
    { configured: () => [{ settings: jest.fn() }] } as any,
    { initialize: jest.fn() } as any,
  )
  try {
    await service.onModuleInit()
    await service.start()
    await expect(service.receive({} as VerifiedWebhook)).rejects.toThrow('Hosted CI Listener has stopped')
    expect(receive).not.toHaveBeenCalled()
    await expect(service.onModuleDestroy()).rejects.toBe(failure)
    expect(host.close).toHaveBeenCalledTimes(1)
  } finally {
    run.mockRestore()
    receive.mockRestore()
  }
})
