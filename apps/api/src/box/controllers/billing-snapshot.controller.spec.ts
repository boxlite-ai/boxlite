/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */
import { INestApplication } from '@nestjs/common'
import { Test } from '@nestjs/testing'
import { CombinedAuthGuard } from '../../auth/combined-auth.guard'
import { ProxyGuard } from '../guards/proxy.guard'
import { BillingSnapshots } from '../services/billing-snapshots'
import { BillingSnapshotController } from './billing-snapshot.controller'

describe('Proxy billing snapshot HTTP contract', () => {
  let app: INestApplication
  let url: string
  const path = '/api/internal/box-billing/negative-organizations'
  const snapshots = { admission: jest.fn() }
  beforeAll(async () => {
    const module = await Test.createTestingModule({
      controllers: [BillingSnapshotController],
      providers: [ProxyGuard, { provide: BillingSnapshots, useValue: snapshots }],
    })
      .overrideGuard(CombinedAuthGuard)
      .useValue({
        canActivate: (context) => {
          const req = context.switchToHttp().getRequest()
          req.user = { role: req.headers['x-test-role'] }
          return true
        },
      })
      .compile()
    app = module.createNestApplication({ logger: false })
    app.setGlobalPrefix('api')
    await app.listen(0, '127.0.0.1')
    url = (await app.getUrl()) + path
  })
  afterAll(async () => {
    await app?.close()
  })

  it('rejects ordinary and unauthenticated callers before reading the shared snapshot', async () => {
    expect((await fetch(url)).status).toBe(401)
    expect((await fetch(url, { headers: { 'x-test-role': 'user' } })).status).toBe(401)
    expect(snapshots.admission).not.toHaveBeenCalled()
  })

  it('distinguishes unavailable, published empty, unchanged and recovered full snapshots', async () => {
    const read = (etag?: string) =>
      fetch(url, { headers: { 'x-test-role': 'proxy', ...(etag ? { 'If-None-Match': etag } : {}) } })
    snapshots.admission.mockResolvedValueOnce(null)
    expect((await read()).status).toBe(503)
    const first = { version: 'v1', publishedAt: new Date().toISOString(), negativeOrganizationIds: [] }
    snapshots.admission.mockResolvedValueOnce(first)
    const baseline = await read()
    expect(baseline.status).toBe(200)
    expect(await baseline.json()).toEqual(first)
    expect(baseline.headers.get('etag')).toBe('"v1"')
    snapshots.admission.mockResolvedValueOnce('unchanged')
    const unchanged = await read('"v1"')
    expect(unchanged.status).toBe(304)
    expect(await unchanged.text()).toBe('')
    expect(unchanged.headers.get('etag')).toBe('"v1"')
    expect(snapshots.admission).toHaveBeenLastCalledWith('v1')
    snapshots.admission.mockRejectedValueOnce(new Error('disconnected'))
    expect((await read('"v1"')).status).toBe(503)
    const second = { ...first, version: 'v2', negativeOrganizationIds: ['A'] }
    snapshots.admission.mockResolvedValueOnce(second)
    const updated = await read('"v1"')
    expect(updated.status).toBe(200)
    expect(await updated.json()).toEqual(second)
    expect(updated.headers.get('etag')).toBe('"v2"')
  })
})
