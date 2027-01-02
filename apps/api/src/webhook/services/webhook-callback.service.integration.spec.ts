/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

import { Logger } from '@nestjs/common'
import { ConfigService } from '@nestjs/config'
import { Redis } from 'ioredis'
import { randomUUID } from 'node:crypto'
import { createServer } from 'node:http'
import { AddressInfo } from 'node:net'
import { MessageStatus } from 'svix'
import { DataSource } from 'typeorm'
import { RedisLockProvider } from '../../box/common/redis-lock.provider'
import { TypedConfigService } from '../../config/typed-config.service'
import { EncryptionService } from '../../encryption/encryption.service'
import { AddOrganizationWebhook1797900000000 } from '../../migrations/pre-deploy/1797900000000-add-organization-webhook-migration'
import type { Organization } from '../../organization/entities/organization.entity'
import type { OrganizationService } from '../../organization/services/organization.service'
import { OrganizationWebhook } from '../entities/organization-webhook.entity'
import { WebhookCallbackService } from './webhook-callback.service'
import { WebhookService } from './webhook.service'

const integration = process.env.DB_HOST && process.env.REDIS_HOST ? describe : describe.skip

integration('Organization callback with PostgreSQL, Redis and the Svix SDK', () => {
  const database = 'webhook_' + randomUUID().replaceAll('-', '')
  const options = {
    type: 'postgres' as const,
    host: process.env.DB_HOST,
    port: Number(process.env.DB_PORT || 5432),
    username: process.env.DB_USERNAME,
    password: process.env.DB_PASSWORD,
    database: process.env.DB_DATABASE,
  }
  const admin = new DataSource(options)
  const db = new DataSource({ ...options, database, entities: [OrganizationWebhook] })
  const rows = db.getRepository(OrganizationWebhook)
  const first = 'https://93.184.216.34/a?token=private'
  const second = 'https://93.184.216.34/b'
  const migration = new AddOrganizationWebhook1797900000000()
  let org: Organization
  let redis: Redis
  let service: WebhookCallbackService
  let locks: RedisLockProvider
  let endpoints: { id: string; url: string; uid?: string; filterTypes?: string[] }[]
  let sensitive: string[]
  let failure: number
  let sendFailure: number
  let attempt: MessageStatus | undefined
  let messages: unknown[]
  const calls: { route: string; body: unknown; query: URLSearchParams; key?: string }[] = []
  const server = createServer(async (req, res) => {
    let raw = ''
    for await (const chunk of req) raw += chunk
    const body = raw ? JSON.parse(raw) : undefined
    const url = new URL(req.url ?? '/', 'http://localhost')
    const route = req.method + ' ' + url.pathname.replace('/api/v1/app/' + org.id + '/', '/')
    calls.push({ route, body, query: url.searchParams, key: req.headers['idempotency-key'] as string })
    function reply(value: unknown, status = 200) {
      res.writeHead(status, { 'content-type': 'application/json' })
      res.end(JSON.stringify(value))
    }
    switch (route) {
      case 'POST /api/v1/app':
        return reply({ id: 'app_1', ...body })
      case 'GET /endpoint':
        return reply({ data: endpoints, done: true })
      case 'GET /endpoint/ep_1/headers':
        return reply({ headers: {}, sensitive })
      case 'POST /endpoint':
        if (!endpoints.length) endpoints.push({ ...body, id: 'ep_1' })
        return failure ? reply({}, failure) : reply(endpoints[0], 201)
      case 'PATCH /endpoint/ep_1':
        if (failure) return reply({}, failure)
        return reply(Object.assign(endpoints[0], body))
      case 'DELETE /endpoint/ep_1':
        if (failure) return reply({}, failure)
        endpoints = []
        return reply(null, 204)
      case 'GET /endpoint/ep_1/secret':
        return reply({ key: 'whsec_test' })
      case 'POST /endpoint/ep_1/send-example':
        if (sendFailure) return reply({ detail: 'private upstream detail' }, sendFailure)
        return reply({ id: 'msg_test', eventType: body.eventType }, 202)
      case 'GET /endpoint/ep_1/msg':
        if (failure) return reply({ detail: 'private upstream detail' }, failure)
        return reply({ done: true, data: messages })
      case 'GET /attempt/msg/msg_test':
        if (failure) return reply({ detail: 'private upstream detail' }, failure)
        return reply({
          done: true,
          data:
            attempt == null
              ? []
              : [
                  {
                    endpointId: 'ep_1',
                    msgId: 'msg_test',
                    url: endpoints[0].url,
                    status: attempt,
                    response: 'private response',
                    responseDurationMs: 15,
                    responseStatusCode: attempt === MessageStatus.Success ? 204 : 502,
                  },
                ],
        })
      default:
        return reply({ detail: 'unexpected ' + route }, 404)
    }
  })

  beforeAll(async () => {
    await admin.initialize()
    await admin.query('CREATE DATABASE "' + database + '"')
    await db.initialize()
    const runner = db.createQueryRunner()
    try {
      await runner.query('CREATE TABLE organization (id uuid PRIMARY KEY)')
      await migration.up(runner)
    } finally {
      await runner.release()
    }
    redis = new Redis({
      host: process.env.REDIS_HOST,
      port: Number(process.env.REDIS_PORT || 6379),
      password: process.env.REDIS_PASSWORD || undefined,
    })
    locks = new RedisLockProvider(redis)
    await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve))
    const config = new TypedConfigService(
      new ConfigService({
        webhook: { authToken: 'test', serverUrl: 'http://127.0.0.1:' + (server.address() as AddressInfo).port },
        encryption: { key: 'test', salt: 'salt' },
      }),
    )
    const orgs = { findOne: async (id: string) => (id === org.id ? org : null) } as OrganizationService
    const webhooks = new WebhookService(config, orgs)
    webhooks.onModuleInit()
    service = new WebhookCallbackService(rows, webhooks, orgs, new EncryptionService(config), locks, redis)
  }, 30000)

  beforeEach(async () => {
    endpoints = []
    sensitive = []
    failure = 0
    sendFailure = 0
    attempt = undefined
    messages = []
    calls.length = 0
    org = { id: randomUUID(), name: 'Test' } as Organization
    await db.query('DELETE FROM organization')
    await db.query('INSERT INTO organization VALUES ($1)', [org.id])
  })

  afterEach(() => jest.restoreAllMocks())

  afterAll(async () => {
    if (server.listening) await new Promise<void>((resolve) => server.close(() => resolve()))
    redis?.disconnect()
    if (db.isInitialized) {
      const runner = db.createQueryRunner()
      try {
        await migration.down(runner)
      } finally {
        await runner.release()
        await db.destroy()
      }
    }
    if (admin.isInitialized) {
      await admin.query('DROP DATABASE IF EXISTS "' + database + '"')
      await admin.destroy()
    }
  })

  const row = () => rows.findOneByOrFail({ organizationId: org.id })
  const retry = async () => {
    await rows.update({ organizationId: org.id }, { nextRetryAt: new Date(0) })
    await service.retryPending()
  }

  it('keeps one encrypted row, one endpoint and its signing key when the address changes', async () => {
    expect(await service.get(org)).toEqual({ status: 'unconfigured', url: null })
    expect(await service.save(org, first)).toMatchObject({ status: 'active', url: first })
    expect(await service.get(org)).toMatchObject({ url: first, revision: 1 })
    expect(await service.save(org, second)).toMatchObject({ status: 'active', url: second })
    expect(endpoints).toEqual([expect.objectContaining({ uid: 'boxlite-default', url: second })])
    expect(calls.filter((c) => c.route === 'POST /endpoint')).toHaveLength(1)
    expect(calls.find((c) => c.route === 'PATCH /endpoint/ep_1')?.body).toEqual({ url: second })
    expect(await rows.count()).toBe(1)
    expect(JSON.stringify(await row())).not.toContain('https://')
    expect(await service.secret(org)).toEqual({ key: 'whsec_test' })
    failure = 400
    await expect(service.remove(org)).rejects.toMatchObject({ status: 503 })
    expect(await rows.count()).toBe(1)
    failure = 0
    await service.remove(org)
    expect(endpoints).toHaveLength(0)
    expect(await rows.count()).toBe(0)
  })

  it('recovers a lost create acknowledgement, then retries a failed edit without duplicating the endpoint', async () => {
    failure = 503
    expect(await service.save(org, first)).toMatchObject({ status: 'pending' })
    const creates = calls.filter((c) => c.route === 'POST /endpoint')
    expect(creates[0].key).toBeTruthy()
    expect(new Set(creates.map((c) => c.key)).size).toBe(1)
    failure = 0
    await retry()
    expect((await row()).syncStatus).toBe('active')
    expect(calls.filter((c) => c.route === 'POST /endpoint')).toHaveLength(creates.length)
    failure = 503
    expect(await service.save(org, second)).toMatchObject({ status: 'pending', url: second, appliedUrl: first })
    await expect(service.test(org)).rejects.toMatchObject({ status: 409 })
    failure = 0
    await retry()
    expect(await service.get(org)).toMatchObject({ status: 'active', url: second })
    expect(endpoints.map((e) => e.url)).toEqual([second])
    failure = 422
    expect(await service.save(org, first)).toMatchObject({ status: 'failed', appliedUrl: second })
    expect((await row()).nextRetryAt).toBeNull()
  })

  it('limits the saved endpoint history to ten summaries without exposing message bodies', async () => {
    await service.save(org, first)
    messages = Array.from({ length: 11 }, (_, index) => ({
      id: 'msg_' + index,
      eventType: 'box.state.updated',
      timestamp: new Date(1700000000000 - index * 1000),
      status: index ? MessageStatus.Fail : MessageStatus.Success,
      payload: index ? null : { id: 'ABCdef123456', oldState: 'started', newState: 'stopping', extra: 'private' },
    }))
    calls.length = 0
    const result = await service.messages(org.id)
    expect(calls.map((c) => c.route)).toEqual(['GET /endpoint/ep_1/msg'])
    expect(Object.fromEntries(calls[0].query)).toMatchObject({
      limit: '10',
      with_content: 'true',
      expanded_statuses: 'true',
    })
    expect(result).toHaveLength(10)
    expect(result[0]).toEqual({
      id: 'msg_0',
      eventType: 'box.state.updated',
      resourceId: 'ABCdef123456',
      timestamp: '2023-11-14T22:13:20.000Z',
      status: 'success',
      oldState: 'started',
      newState: 'stopping',
    })
    expect(result[9]).toEqual({
      id: 'msg_9',
      eventType: 'box.state.updated',
      status: 'failed',
      timestamp: '2023-11-14T22:13:11.000Z',
    })
    await expect(service.messages(randomUUID())).resolves.toEqual([])
    expect(calls).toHaveLength(1)
  })

  it('distinguishes empty endpoint history from an upstream error', async () => {
    await service.save(org, first)
    await expect(service.messages(org.id)).resolves.toEqual([])
    failure = 400
    await expect(service.messages(org.id)).rejects.toMatchObject({
      status: 503,
      message: 'Webhook service temporarily unavailable.',
    })
  })

  it('uses the signed endpoint example API, scopes results to the tested revision and never returns response content', async () => {
    await service.save(org, first)
    const test = await service.test(org)
    expect(test.status).toBe('pending')
    expect(calls.find((c) => c.route === 'POST /endpoint/ep_1/send-example')).toMatchObject({
      body: { eventType: 'svix.ping' },
      key: test.testId,
    })
    await expect(service.test(org)).rejects.toMatchObject({ status: 429 })
    const result = () => service.result(org.id, test.testId)
    expect((await result()).status).toBe('pending')
    expect(calls.at(-1)?.query.get('endpoint_id')).toBe('ep_1')
    expect(calls.at(-1)?.query.get('with_content')).toBe('false')
    attempt = MessageStatus.Sending
    expect((await result()).status).toBe('pending')
    attempt = MessageStatus.Fail
    expect(await result()).toEqual({ ...test, status: 'failed', httpStatus: 502, durationMs: 15 })
    attempt = MessageStatus.Success
    expect(await result()).toEqual({ ...test, status: 'success', httpStatus: 204, durationMs: 15 })
    await expect(service.result(randomUUID(), test.testId)).rejects.toMatchObject({ status: 404 })
    await service.save(org, second)
    await expect(result()).rejects.toMatchObject({ status: 404 })
  })

  it.each([401, 403, 422, 429, 503])('rechecks only the original message after Svix returns HTTP %i', async (code) => {
    await service.save(org, first)
    const test = await service.test(org)
    const result = () => service.result(org.id, test.testId)
    failure = code
    const warn = jest.spyOn(Logger.prototype, 'warn').mockImplementation(() => undefined)
    try {
      await expect(result()).rejects.toMatchObject({ status: 503 })
      expect(warn).toHaveBeenCalledWith(expect.stringContaining(`HTTP ${code}`))
      expect(JSON.stringify(warn.mock.calls)).not.toMatch(/private|https:|whsec_/)
    } finally {
      warn.mockRestore()
    }
    failure = 0
    attempt = MessageStatus.Success
    await expect(result()).resolves.toEqual({ ...test, status: 'success', httpStatus: 204, durationMs: 15 })
    expect(calls.some((c) => c.route.startsWith('GET /attempt/endpoint/'))).toBe(false)
    expect(calls.filter((c) => c.route.endsWith('/send-example'))).toHaveLength(1)
  })

  it('keeps a fresh test pending while Svix cannot yet see its message', async () => {
    await service.save(org, first)
    const sent = Date.now()
    let now = sent
    jest.spyOn(Date, 'now').mockImplementation(() => now)
    const test = await service.test(org)
    const result = () => service.result(org.id, test.testId)
    // Three misses before the first attempt becomes visible.
    for (const offset of [2_100, 4_000, 6_100]) {
      now = sent + offset
      failure = 404
      expect(await result()).toEqual(test)
    }
    failure = 0
    attempt = MessageStatus.Pending
    now = sent + 8_500
    expect(await result()).toEqual(test)
    attempt = MessageStatus.Success
    now = sent + 10_600
    expect(await result()).toEqual({ ...test, status: 'success', httpStatus: 204, durationMs: 15 })
    expect(calls.filter((c) => c.route.endsWith('/send-example'))).toHaveLength(1)
  })

  it('ends the wait at the grace boundary and never extends it by polling', async () => {
    await service.save(org, first)
    const sent = Date.now()
    let now = sent
    jest.spyOn(Date, 'now').mockImplementation(() => now)
    const test = await service.test(org)
    const result = () => service.result(org.id, test.testId)
    const warn = jest.spyOn(Logger.prototype, 'warn').mockImplementation(() => undefined)
    failure = 404
    for (const offset of [5_000, 10_000, 14_999]) {
      now = sent + offset
      expect(await result()).toEqual(test)
    }
    now = sent + 15_000
    await expect(result()).rejects.toMatchObject({ status: 404, message: 'Svix has no record of this webhook test.' })
    now = sent + 40_000
    await expect(result()).rejects.toMatchObject({ status: 404 })
    expect(warn.mock.calls.map((call) => call[0])).toEqual([
      expect.stringMatching(/HTTP 404 after \d+ms, sent 15000ms ago$/),
      expect.stringMatching(/HTTP 404 after \d+ms, sent 40000ms ago$/),
    ])
    // A test record that predates stored send times gets no grace.
    jest.spyOn(Date, 'now').mockRestore()
    const [key] = await redis.keys(`webhook:test:${org.id}:*:${test.testId}`)
    expect(await redis.get(key)).toBe('msg_test')
    await redis.del(`${key}:sentAt`)
    failure = 404
    await expect(result()).rejects.toMatchObject({ status: 404, message: 'Svix has no record of this webhook test.' })
  })

  it('does not turn an upstream outage during the grace into pending', async () => {
    await service.save(org, first)
    const now = Date.now() + 3_000
    jest.spyOn(Date, 'now').mockImplementation(() => now)
    const test = await service.test(org)
    failure = 503
    const warn = jest.spyOn(Logger.prototype, 'warn').mockImplementation(() => undefined)
    await expect(service.result(org.id, test.testId)).rejects.toMatchObject({ status: 503 })
    expect(warn).toHaveBeenCalledWith(expect.stringMatching(/HTTP 503\) after \d+ms$/))
    failure = 404
    await expect(service.result(org.id, test.testId)).resolves.toEqual(test)
  })

  it('answers a configuration mismatch with a local 404 during the grace', async () => {
    await service.save(org, first)
    const test = await service.test(org)
    failure = 404
    expect(await service.result(org.id, test.testId)).toEqual(test)
    await service.save(org, second)
    calls.length = 0
    await expect(service.result(org.id, test.testId)).rejects.toMatchObject({ status: 404 })
    await expect(service.result(randomUUID(), test.testId)).rejects.toMatchObject({ status: 404 })
    await expect(service.result(org.id, randomUUID())).rejects.toMatchObject({ status: 404 })
    expect(calls).toEqual([])
  })

  it('logs a failed test send without exposing upstream details', async () => {
    await service.save(org, first)
    sendFailure = 503
    const warn = jest.spyOn(Logger.prototype, 'warn').mockImplementation(() => undefined)
    await expect(service.test(org)).rejects.toMatchObject({ status: 503 })
    expect(warn).toHaveBeenCalledTimes(1)
    expect(warn.mock.calls[0][0]).toMatch(/test send failed for webhook test .* \(HTTP 503\) after \d+ms$/)
    expect(JSON.stringify(warn.mock.calls)).not.toMatch(/private|https:|whsec_/)
    expect(await redis.keys('webhook:test:' + org.id + ':*')).toEqual([])
  })

  it('imports an existing simple endpoint without issuing writes and preserves its ID', async () => {
    endpoints = [{ id: 'ep_1', url: first }]
    expect(await service.get(org)).toMatchObject({ status: 'active', url: first })
    expect(calls.every((c) => c.route.startsWith('GET '))).toBe(true)
    expect((await row()).svixEndpointId).toBe('ep_1')
    await service.save(org, second)
    expect(endpoints).toEqual([{ id: 'ep_1', url: second }])
  })

  it('detects an externally changed or deleted endpoint before reporting readiness', async () => {
    await service.save(org, first)
    endpoints[0].url = second
    expect(await service.get(org)).toMatchObject({ status: 'failed', url: first, appliedUrl: second })
    await expect(service.test(org)).rejects.toMatchObject({ status: 409 })
    expect(await service.save(org, first)).toMatchObject({ status: 'active', url: first })
    endpoints = []
    expect(await service.get(org)).toMatchObject({ status: 'failed', url: first })
    await expect(service.secret(org)).rejects.toMatchObject({ status: 409 })
  })

  it('supersedes a pending revision and drops the local configuration on organization deletion', async () => {
    await service.save(org, first)
    failure = 503
    await service.save(org, second)
    failure = 0
    expect(await service.save(org, first)).toMatchObject({ status: 'active', revision: 3 })
    await service.retryPending()
    expect(endpoints.map((e) => e.url)).toEqual([first])
    await db.query('DELETE FROM organization WHERE id=$1', [org.id])
    expect(await rows.count()).toBe(0)
  })

  it.each(['multiple', 'filtered', 'headers'])('protects existing %s subscriptions', async (kind) => {
    endpoints = [{ id: 'ep_1', url: first }]
    if (kind === 'multiple') endpoints.push({ id: 'ep_2', url: second })
    if (kind === 'filtered') endpoints[0].filterTypes = ['box.updated']
    if (kind === 'headers') sensitive = ['Authorization']
    expect((await service.get(org)).status).toBe('conflict')
    expect((await service.save(org, second)).status).toBe('conflict')
    await expect(service.remove(org)).rejects.toMatchObject({ status: 409 })
    expect(calls.filter((c) => /^(POST|PATCH|DELETE) \/endpoint/.test(c.route))).toEqual([])
  })

  it('refuses a concurrent edit while another replica holds the organization lease', async () => {
    const lease = await locks.acquireLease('webhook:callback:' + org.id, 60)
    try {
      await expect(service.save(org, first)).rejects.toMatchObject({ status: 409 })
      expect(await rows.count()).toBe(0)
      expect(calls).toEqual([])
    } finally {
      await lease?.release()
    }
  })
})
