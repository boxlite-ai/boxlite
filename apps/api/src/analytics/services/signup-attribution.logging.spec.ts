/* Copyright 2026 BoxLite AI. SPDX-License-Identifier: AGPL-3.0 */
import { AsyncLocalStorage } from 'node:async_hooks'
import { createServer, ServerResponse } from 'node:http'
import type { AddressInfo } from 'node:net'
import { Logger } from '@nestjs/common'
import type Redis from 'ioredis'
import type { DataSource } from 'typeorm'
import type { TypedConfigService } from '../../config/typed-config.service'
import { signupAttributionEvent } from '../signup-attribution-log'
import { AnalyticsConsentService } from './analytics-consent.service'
import { noAccountFacts } from '../../../test/no-account-facts'
import { AnalyticsService } from './analytics.service'
import { readPostHogRequest } from '../../../test/posthog-request'

function consentWithLookup(status: string, lookup: (id: string) => Promise<string>) {
  const query = async (_sql: string, [id]: string[]) => [{ value: await lookup(id) }]
  return new AnalyticsConsentService(
    { options: {}, query } as unknown as DataSource,
    { status, get: async () => 'default' } as unknown as Redis,
    { getOrThrow: () => 10 } as unknown as TypedConfigService,
  )
}

describe('Signup attribution logging', () => {
  const eventTime = new Date('2025-01-01T00:00:00Z')
  const users = { users: ['user'], organizations: [] }
  const nobody = { users: [], organizations: [] }

  it.each([
    ['invalid_event_time', new Date(NaN), 'ready', users, ''],
    ['invalid_event_time', new Date('2999-01-01T00:00:00Z'), 'ready', users, ''],
    ['redis_unavailable', eventTime, 'end', users, ''],
    ['organization_creator_unavailable', eventTime, 'ready', { ...users, organizations: ['org'] }, ''],
    ['no_subjects', eventTime, 'ready', nobody, ''],
    ['consent_unavailable', eventTime, 'ready', users, ''],
    ['consent_declined', eventTime, 'ready', users, 'usage'],
    ['consent_declined', eventTime, 'ready', users, 'off'],
  ])('reports %s from consent dispatch without sending', async (reason, time, status, subjects, decision) => {
    const consent = consentWithLookup(status, async () => decision)
    const send = jest.fn(async () => {})
    const onSkip = jest.fn()

    await expect(consent.dispatch(subjects, time, send, onSkip, 'signup')).resolves.toBe(false)
    expect(send).not.toHaveBeenCalled()
    expect(onSkip.mock.calls).toEqual([[reason]])
  })

  it('logs signup attempts before the response and acknowledges only accepted events', async () => {
    const context = new AsyncLocalStorage<string>()
    const logged: Array<{ scope?: string; fields: object }> = []
    const warnings: Array<{ scope?: string; message: unknown }> = []
    const requests: Array<{ distinct_id: string; event: string }> = []
    let observeHeld!: () => void
    let observeRejection!: () => void
    let heldResponse: ServerResponse | undefined
    const held = new Promise<void>((resolve) => (observeHeld = resolve))
    const rejected = new Promise<void>((resolve) => (observeRejection = resolve))
    const info = jest.spyOn(Logger.prototype, 'log').mockImplementation((message, fields) => {
      if (typeof message === 'string' && message.startsWith('signup.attribution ')) {
        logged.push({ scope: context.getStore(), fields })
      }
    })
    const warn = jest.spyOn(Logger.prototype, 'warn').mockImplementation((message) => {
      const scope = context.getStore()
      warnings.push({ scope, message })
      if (scope === 'rejected') observeRejection()
    })
    const server = createServer(async (request, response) => {
      const [event] = (await readPostHogRequest(request)).batch
      requests.push(event)
      if (event.distinct_id === 'accepted') {
        heldResponse = response
        observeHeld()
      } else if (event.distinct_id === 'disconnected') {
        request.socket.destroy()
      } else if (event.distinct_id === 'dropped') {
        response.writeHead(200).end(JSON.stringify({ results: { [event.uuid]: { result: 'drop', details: 'quota' } } }))
      } else if (event.distinct_id === 'malformed') {
        response.writeHead(200).end('not JSON')
      } else {
        response.writeHead(event.distinct_id === 'rejected' ? 429 : 200).end('{"results":{}}')
      }
    })

    let analytics: AnalyticsService | undefined
    let shutdown: Promise<void> | undefined
    try {
      await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve))
      const consent = consentWithLookup('ready', async (id) => {
        if (id === 'lookup-failed') throw new Error('Consent lookup failed')
        return id === 'denied' ? 'usage' : 'default'
      })
      const config = {
        'posthog.apiKey': 'phc_test',
        'posthog.host': 'http://127.0.0.1:' + (server.address() as AddressInfo).port,
        'posthog.environment': 'test',
      }
      analytics = new AnalyticsService(
        { get: (key: keyof typeof config) => config[key] } as TypedConfigService,
        consent,
        noAccountFacts,
      )
      const disabled = new AnalyticsService(
        { get: () => undefined } as unknown as TypedConfigService,
        consent,
        noAccountFacts,
      )
      const event = {
        event: signupAttributionEvent,
        uuid: '2dfd7b11-7b07-4efb-ad36-16afd0db4cd1',
        properties: { 'signup.source': 'example.com' },
        groups: { organization: 'org' },
      }
      const capture = (scope: string, name = signupAttributionEvent) =>
        context.run(scope, () => {
          analytics!.capture({ ...event, event: name, distinctId: scope }, { users: [scope], organizations: [] })
        })
      context.run('disabled', () => disabled.capture({ ...event, distinctId: 'disabled' }, users))
      context.run('empty', () => analytics!.capture({ ...event, distinctId: 'empty' }, nobody))
      capture('accepted')
      await held
      capture('rejected')
      capture('disconnected')
      capture('dropped')
      capture('malformed')
      capture('other', 'user.login')
      capture('denied')
      capture('lookup-failed')

      let drained = false
      shutdown = analytics.onApplicationShutdown().then(() => {
        drained = true
      })
      capture('closing')
      await rejected
      expect(drained).toBe(false)
      const outcomes = (scope: string) =>
        logged.filter((record) => record.scope === scope).map((record) => record.fields)
      const fields = { 'event.name': 'signup.attribution' }
      const sending = { ...fields, outcome: 'sending' }
      expect(outcomes('accepted')).toEqual([sending])
      heldResponse!.writeHead(202).end('{"results":{}}')
      await shutdown

      expect(requests.map((request) => request.distinct_id).sort()).toEqual([
        'accepted',
        'disconnected',
        'dropped',
        'malformed',
        'other',
        'rejected',
      ])
      expect(requests.find((request) => request.distinct_id === 'accepted')).toMatchObject({
        event: signupAttributionEvent,
        uuid: event.uuid,
        properties: { 'signup.source': 'example.com', $groups: { organization: 'org' }, environment: 'test' },
      })
      expect(outcomes('accepted')).toEqual([sending, { ...fields, outcome: 'delivered', http_status: 202 }])
      expect(outcomes('rejected')).toEqual([sending])
      expect(outcomes('disconnected')).toEqual([sending])
      expect(outcomes('dropped')).toEqual([sending])
      expect(outcomes('malformed')).toEqual([sending])
      expect(outcomes('other')).toEqual([])
      expect(outcomes('lookup-failed')).toEqual([])
      for (const [scope, reason] of [
        ['disabled', 'analytics_disabled'],
        ['empty', 'no_subjects'],
        ['closing', 'shutdown_in_progress'],
        ['denied', 'consent_declined'],
      ]) {
        expect(outcomes(scope)).toEqual([{ ...fields, outcome: 'skipped', reason }])
      }
      expect(warnings).toHaveLength(5)
      expect(warnings).toEqual(
        expect.arrayContaining([
          { scope: 'rejected', message: 'PostHog analytics delivery failed' },
          { scope: 'disconnected', message: 'PostHog analytics delivery failed' },
          { scope: 'dropped', message: 'PostHog analytics delivery failed' },
          { scope: 'malformed', message: 'PostHog analytics delivery failed' },
          { scope: 'lookup-failed', message: 'PostHog analytics capture failed' },
        ]),
      )
    } finally {
      heldResponse?.end()
      await (shutdown ?? analytics?.onApplicationShutdown())
      await new Promise<void>((resolve) => server.close(() => resolve()))
      warn.mockRestore()
      info.mockRestore()
    }
  })
})
