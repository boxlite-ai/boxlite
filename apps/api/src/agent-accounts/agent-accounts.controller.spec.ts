// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { type INestApplication, ServiceUnavailableException, ValidationPipe } from '@nestjs/common'
import { APP_INTERCEPTOR } from '@nestjs/core'
import { Test } from '@nestjs/testing'
import type { AddressInfo } from 'node:net'
import { AuditInterceptor } from '../audit/interceptors/audit.interceptor'
import { AuditService } from '../audit/services/audit.service'
import { CombinedAuthGuard } from '../auth/combined-auth.guard'
import { AuthenticatedRateLimitGuard } from '../common/guards/authenticated-rate-limit.guard'
import { TypedConfigService } from '../config/typed-config.service'
import { OrganizationResourceActionGuard } from '../organization/guards/organization-resource-action.guard'
import { AgentAccountCallbackController, AgentAccountsController } from './agent-accounts.controller'
import { AgentAccountsService } from './agent-accounts.service'
import { ClaudeLogin } from './claude-login.service'
import { AgentKeysService } from './agent-keys.service'

describe('agent account routes', () => {
  const target = { scope: 'personal', label: 'Work' }
  const login = { stream: jest.fn(), complete: jest.fn(), attempt: jest.fn() }
  const plans = {
    refreshUsage: jest.fn(),
    setClaudePolicy: jest.fn(),
    orderClaude: jest.fn(),
    authorizeClaude: jest.fn(),
    saveClaude: jest.fn().mockResolvedValue({ id: 'connection' }),
  }
  const before = process.env.AGENTS_CONSOLE_ENABLED
  const who = expect.objectContaining({ organizationId: 'org', userId: 'ana' })
  const accounts = {
    shared: jest.fn().mockResolvedValue(true),
    list: jest.fn().mockResolvedValue([]),
    usesCodes: jest.fn().mockReturnValue(false),
    startCode: jest.fn().mockResolvedValue({ url: 'https://auth.openai.com/codex/device', code: 'AB-12' }),
    finishCode: jest.fn().mockResolvedValue(false),
    startSignIn: jest.fn().mockResolvedValue('https://auth.openai.com/x'),
    completeSignIn: jest.fn(),
    connectKey: jest.fn(),
    test: jest.fn(),
    remove: jest.fn().mockResolvedValue(false),
  }
  const audit = { createLog: jest.fn().mockResolvedValue({ id: 'log' }), updateLog: jest.fn() }
  let app: INestApplication
  let base: string
  let apiKey: object | undefined

  beforeAll(async () => {
    const signedIn = {
      canActivate(context: { switchToHttp: () => { getRequest: () => Record<string, unknown> } }) {
        context.switchToHttp().getRequest().user = { organizationId: 'org', userId: 'ana', apiKey }
        return true
      },
    }
    const module = await Test.createTestingModule({
      controllers: [AgentAccountsController, AgentAccountCallbackController],
      providers: [
        { provide: ClaudeLogin, useValue: login },
        { provide: AgentAccountsService, useValue: accounts },
        {
          provide: AgentKeysService,
          useValue: { ...plans, list: async () => ({ items: [{ label: 'Research' }], can_manage: false }) },
        },
        { provide: AuditService, useValue: audit },
        { provide: APP_INTERCEPTOR, useClass: AuditInterceptor },
        { provide: TypedConfigService, useValue: { getOrThrow: () => 'https://console.example.com' } },
      ],
    })
      .overrideGuard(CombinedAuthGuard)
      .useValue(signedIn)
      .overrideGuard(OrganizationResourceActionGuard)
      .useValue({ canActivate: () => true })
      .overrideGuard(AuthenticatedRateLimitGuard)
      .useValue({ canActivate: () => true })
      .compile()
    app = module.createNestApplication({ logger: false })
    app.useGlobalPipes(new ValidationPipe({ transform: true }))
    await app.listen(0, '127.0.0.1')
    base = `http://127.0.0.1:${(app.getHttpServer().address() as AddressInfo).port}`
  })
  beforeEach(() => {
    process.env.AGENTS_CONSOLE_ENABLED = 'true'
    jest.clearAllMocks()
    apiKey = undefined
  })
  afterAll(async () => {
    if (before === undefined) delete process.env.AGENTS_CONSOLE_ENABLED
    else process.env.AGENTS_CONSOLE_ENABLED = before
    await app?.close()
  })

  async function call(method: string, path: string, body?: object) {
    const response = await fetch(`${base}/v1/org/agent-accounts${path}`, {
      method,
      headers: { 'content-type': 'application/json' },
      body: body && JSON.stringify(body),
    })
    const text = await response.text()
    return { status: response.status, body: text ? JSON.parse(text) : undefined }
  }

  it('accepts only one credential type, bound to the intended Claude account', async () => {
    const path = '/claude-plan/complete'
    const token = 'sk-ant-oat01-test'
    const callback = { ...target, attempt_id: 'attempt', code: 'code' }
    expect(await call('POST', path, { ...callback, token })).toMatchObject({ status: 400 })
    expect(await call('POST', path, { ...target, token: 'sk-ant-api03-invalid' })).toMatchObject({ status: 400 })
    expect(plans.saveClaude).not.toHaveBeenCalled()
    expect(await call('POST', path, { ...target, token })).toMatchObject({ status: 200, body: { id: 'connection' } })
    const session = { key: token, refresh: 'rotation', scopes: ['user:profile'], expiresAt: Date.now() + 3_600_000 }
    login.complete.mockImplementationOnce((_who, _binding, _attempt, _code, save) => save(session))
    expect(await call('POST', path, callback)).toMatchObject({ status: 200, body: { id: 'connection' } })
    expect(login.complete).toHaveBeenCalledWith(
      who,
      '["personal","Work",null,false]',
      'attempt',
      'code',
      expect.any(Function),
    )
    expect(JSON.stringify(audit.createLog.mock.calls)).not.toContain(token)
  })

  it('requires a specific connection before authorizing existing chats to use a replacement', async () => {
    const connect = '/claude-plan/connect'
    const complete = '/claude-plan/complete'
    const token = 'sk-ant-oat01-test'
    const callback = { attempt_id: 'attempt', code: 'code' }
    const id = 'cafeface-cafe-41fe-86ff-111111111111'
    for (const invalid of [
      { ...target, keep_chats: true },
      { ...target, id, keep_chats: 'false' },
    ]) {
      expect((await call('POST', connect, invalid)).status).toBe(400)
      expect((await call('POST', complete, { ...invalid, token })).status).toBe(400)
      expect((await call('POST', complete, { ...invalid, ...callback })).status).toBe(400)
    }
    expect(plans.authorizeClaude).not.toHaveBeenCalled()
    expect(plans.saveClaude).not.toHaveBeenCalled()
    expect(login.complete).not.toHaveBeenCalled()

    const renewal = { ...target, id, keep_chats: true }
    login.stream.mockImplementationOnce((_who, _binding, res) => res.end())
    expect((await call('POST', connect, renewal)).status).toBe(200)
    const binding = login.stream.mock.calls[0][1]
    expect(binding).toBe(`["personal","Work","${id}",true]`)
    const session = { key: token, refresh: 'rotation', scopes: ['user:profile'], expiresAt: Date.now() + 3_600_000 }
    login.complete.mockImplementationOnce((_who, _binding, _attempt, _code, save) => save(session))
    expect((await call('POST', complete, { ...renewal, ...callback })).status).toBe(200)
    expect(login.complete).toHaveBeenCalledWith(who, binding, 'attempt', 'code', expect.any(Function))
    expect(plans.saveClaude).toHaveBeenCalledWith(who, expect.objectContaining(renewal), session)
    for (const keep_chats of [true, false]) {
      const imported = { ...target, id, keep_chats, token }
      expect((await call('POST', complete, imported)).status).toBe(200)
      expect(plans.saveClaude).toHaveBeenLastCalledWith(who, imported, token)
    }
  })

  it('accepts only signed-in checks and cancellations bound to the original Claude sign-in', async () => {
    const path = '/claude-plan/attempt'
    const attempt_id = 'cafeface-cafe-41fe-86ff-111111111111'
    const check = { ...target, attempt_id, action: 'check' }
    for (const invalid of [{ action: 'extend' }, { code: 'private' }, { attempt_id: '' }, { keep_chats: true }]) {
      expect((await call('POST', path, { ...check, ...invalid })).status).toBe(400)
    }
    expect(login.attempt).not.toHaveBeenCalled()
    for (const action of ['check', 'cancel']) {
      login.attempt.mockResolvedValueOnce({ waiting: action === 'check' })
      expect(await call('POST', path, { ...check, action })).toEqual({
        status: 200,
        body: { waiting: action === 'check' },
      })
      expect(login.attempt).toHaveBeenLastCalledWith(who, '["personal","Work",null,false]', attempt_id, action)
    }
    apiKey = { permissions: ['write:boxes'] }
    expect((await call('POST', path, check)).status).toBe(403)
    expect((await call('POST', path, { ...check, action: 'cancel' })).status).toBe(403)
    expect(login.attempt).toHaveBeenCalledTimes(2)
  })

  it('only refreshes usage for a signed-in caller and a single subscription ID', async () => {
    const path = '/claude-plan/usage'
    const id = 'cafeface-cafe-41fe-86ff-111111111111'
    expect((await call('POST', path, { id, token: 'unexpected' })).status).toBe(400)
    expect((await call('POST', path, { id })).status).toBe(204)
    apiKey = { permissions: ['write:boxes'] }
    expect((await call('POST', path, { id })).status).toBe(403)
    expect(plans.refreshUsage).toHaveBeenCalledTimes(1)
    expect(plans.refreshUsage).toHaveBeenCalledWith(who, id)
  })

  it('validates one policy or complete plan order at a time', async () => {
    const path = '/claude-plan/'
    const ids = ['cafeface-cafe-41fe-86ff-111111111111']
    for (const invalid of [{}, { automatic_fallback: 1 }, { automatic_fallback: true, personal_only: true }]) {
      expect((await call('POST', path + 'policy', invalid)).status).toBe(400)
    }
    for (const invalid of [[], ['abc'], Array(101).fill(ids[0])]) {
      expect((await call('POST', path + 'order', { ids: invalid })).status).toBe(400)
    }
    expect(plans.orderClaude).not.toHaveBeenCalled()
    expect(plans.setClaudePolicy).not.toHaveBeenCalled()
    expect((await call('POST', path + 'order', { ids })).status).toBe(204)
    expect(plans.orderClaude).toHaveBeenCalledWith(who, ids)
    expect((await call('POST', path + 'policy', { automatic_fallback: false })).status).toBe(204)
    expect(plans.setClaudePolicy).toHaveBeenCalledWith(who, { automatic_fallback: false })
  })

  it('allows only interactive sign-ins to connect, replace, remove or share Claude plans', async () => {
    apiKey = { permissions: ['write:boxes'] }
    const path = '/claude-plan/'
    expect((await call('POST', path + 'connect', target)).status).toBe(403)
    expect((await call('POST', path + 'complete', { ...target, token: 'sk-ant-oat01-fixture' })).status).toBe(403)
    expect((await call('POST', path + 'policy', { personal_only: false })).status).toBe(403)
    expect((await call('POST', path + 'order', { ids: [] })).status).toBe(403)
    expect((await call('DELETE', path + 'cafeface-cafe-41fe-86ff-111111111111')).status).toBe(403)
    expect(plans.saveClaude).not.toHaveBeenCalled()
    expect(login.stream).not.toHaveBeenCalled()
  })

  it('acts for the signed-in person', async () => {
    expect(await call('GET', '')).toEqual({
      status: 200,
      body: { items: [{ label: 'Research' }], shared: true, can_manage: false },
    })
    expect(await call('POST', '/chatgpt/connect', {})).toEqual({
      status: 200,
      body: { url: 'https://auth.openai.com/x' },
    })
    const answer = { code: 'c', state: 's', client_id: 'oaiapp_1' }
    expect(await call('POST', '/chatgpt/complete', answer)).toMatchObject({ status: 204 })
    expect(accounts.completeSignIn).toHaveBeenCalledWith(who, { code: 'c', state: 's', clientId: 'oaiapp_1' })
    expect(await call('POST', '/openai/connect', { key: 'sk-1' })).toEqual({ status: 200, body: {} })
    expect(accounts.connectKey).toHaveBeenCalledWith(who, 'openai', 'sk-1', undefined)
    const fields = { region: 'us-east-1' }
    expect(await call('POST', '/bedrock/connect', { key: 'k', fields })).toEqual({ status: 200, body: {} })
    expect(accounts.connectKey).toHaveBeenCalledWith(who, 'bedrock', 'k', fields)
    expect(await call('POST', '/openai/test')).toMatchObject({ status: 204 })
    expect(await call('DELETE', '/openai')).toEqual({ status: 200, body: { revoked: false } })
    expect(accounts.remove).toHaveBeenCalledWith(who, 'openai')
  })

  it('lets an API key see and test the accounts of its owner, but not change them', async () => {
    apiKey = { permissions: ['write:boxes'] }
    expect(await call('GET', '')).toEqual({ status: 200, body: { items: [] } })
    expect(await call('POST', '/openai/test')).toMatchObject({ status: 204 })
    for (const [method, path, body] of [
      ['POST', '/chatgpt/connect', {}],
      ['POST', '/chatgpt/complete', { code: 'c', state: 's' }],
      ['POST', '/openai/connect', { key: 'sk-other' }],
      ['DELETE', '/openai'],
    ] as const)
      expect(await call(method, path, body)).toMatchObject({
        status: 403,
        body: { message: 'Sign in to the Dashboard to connect or remove an account.' },
      })
    for (const change of ['startSignIn', 'completeSignIn', 'connectKey', 'remove'] as const)
      expect(accounts[change]).not.toHaveBeenCalled()
  })

  it.each([
    ['no key', '/openai/connect', {}],
    ['fields that are not a list of names', '/bedrock/connect', { key: 'k', fields: 'us-east-1' }],
    ['a key with a line break', '/openai/connect', { key: 'sk-1\nx: y' }],
    ['no state', '/chatgpt/complete', { code: 'c' }],
    ['a client ID that is not one', '/chatgpt/complete', { code: 'c', state: 's', client_id: 'a b' }],
  ])('refuses %s', async (_, path, body) => {
    expect((await call('POST', path, body)).status).toBe(400)
    expect(accounts.connectKey).not.toHaveBeenCalled()
    expect(accounts.completeSignIn).not.toHaveBeenCalled()
  })

  it('knows no other provider, and nothing while the console is off', async () => {
    expect((await call('POST', '/claude/connect', { key: 'k' })).status).toBe(404)
    process.env.AGENTS_CONSOLE_ENABLED = 'false'
    for (const [method, path, body] of [
      ['GET', ''],
      ['POST', '/chatgpt/connect', {}],
      ['POST', '/chatgpt/complete', { code: 'c', state: 's' }],
      ['POST', '/openai/test'],
      ['DELETE', '/openai'],
    ] as const)
      expect((await call(method, path, body)).status).toBe(404)
    expect((await fetch(base + '/agent-accounts/chatgpt/callback', { redirect: 'manual' })).status).toBe(404)
    for (const method of Object.values(accounts)) expect(method).not.toHaveBeenCalled()
  })

  it('records who connected or removed an account, and never the credential', async () => {
    accounts.connectKey.mockRejectedValueOnce(new ServiceUnavailableException('Try again.'))
    await call('GET', '')
    await call('POST', '/chatgpt/connect')
    await call('POST', '/openai/test')
    expect(audit.createLog).not.toHaveBeenCalled()

    await call('POST', '/openai/connect', { key: 'sk-secret' })
    await call('POST', '/chatgpt/complete', { code: 'code-secret', state: 'state-secret' })
    await call('DELETE', '/openai')
    const log = { actorId: 'ana', organizationId: 'org', targetType: 'agent_account' }
    expect(audit.createLog.mock.calls.map(([entry]) => entry)).toMatchObject([
      { ...log, action: 'create', targetId: 'openai' },
      { ...log, action: 'create', targetId: 'chatgpt' },
      { ...log, action: 'delete', targetId: 'openai' },
    ])
    expect(audit.updateLog.mock.calls.map(([, result]) => result.statusCode)).toEqual([503, 204, 200])
    expect(JSON.stringify([audit.createLog.mock.calls, audit.updateLog.mock.calls])).not.toContain('secret')
  })

  it('gives a one-time code where the server uses them, but to no API key', async () => {
    accounts.usesCodes.mockReturnValueOnce(true)
    expect(await call('POST', '/chatgpt/connect')).toEqual({
      status: 200,
      body: { url: 'https://auth.openai.com/codex/device', code: 'AB-12' },
    })
    expect(accounts.startSignIn).not.toHaveBeenCalled()
    apiKey = { permissions: ['write:boxes'] }
    expect(await call('POST', '/chatgpt/connect')).toMatchObject({ status: 403 })
    await call('GET', '')
    expect(accounts.startCode).toHaveBeenCalledTimes(1)
    expect(accounts.finishCode).not.toHaveBeenCalled()
  })

  it('records the listing that ended a one-time code sign-in, and lists even when it cannot', async () => {
    accounts.finishCode.mockResolvedValueOnce(true)
    expect((await call('GET', '')).status).toBe(200)
    await call('GET', '')
    expect(audit.createLog).toHaveBeenCalledTimes(1)
    expect(audit.createLog).toHaveBeenCalledWith(
      expect.objectContaining({
        actorId: 'ana',
        organizationId: 'org',
        action: 'create',
        targetType: 'agent_account',
        targetId: 'chatgpt',
        statusCode: 204,
      }),
    )
    accounts.finishCode.mockResolvedValueOnce(true)
    audit.createLog.mockRejectedValueOnce(new Error('no database'))
    expect((await call('GET', '')).status).toBe(200)
  })

  it('passes a provider failure on', async () => {
    accounts.test.mockRejectedValueOnce(new ServiceUnavailableException('Try again.'))
    expect(await call('POST', '/chatgpt/test')).toMatchObject({ status: 503, body: { message: 'Try again.' } })
  })

  it('sends the answer from OpenAI to the Dashboard, and nowhere else', async () => {
    const response = await fetch(
      `${base}/agent-accounts/chatgpt/callback?code=a%26b&state=org.s&client_id=oaiapp_1&next=https://evil.example&code2=x`,
      { redirect: 'manual' },
    )
    expect(response.status).toBe(302)
    expect(response.headers.get('location')).toBe(
      'https://console.example.com/dashboard/agent-accounts?code=a%26b&state=org.s&client_id=oaiapp_1',
    )
    expect(response.headers.get('referrer-policy')).toBe('no-referrer')
    expect(response.headers.get('cache-control')).toBe('no-store')
  })
})
