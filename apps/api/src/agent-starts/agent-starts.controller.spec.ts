// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { type ExecutionContext, type INestApplication, ValidationPipe } from '@nestjs/common'
import { Test } from '@nestjs/testing'
import { randomUUID } from 'node:crypto'
import { CombinedAuthGuard } from '../auth/combined-auth.guard'
import { AuthenticatedRateLimitGuard } from '../common/guards/authenticated-rate-limit.guard'
import { OrganizationService } from '../organization/services/organization.service'
import { OrganizationUserService } from '../organization/services/organization-user.service'
import { AgentStartsController } from './agent-starts.controller'
import { AgentStartsService } from './agent-starts.service'

// Reached through `McpDispatcher`; it ships ESM that Jest does not transform.
jest.mock('http-proxy-middleware', () => ({ createProxyMiddleware: jest.fn() }))

describe('agent start routes', () => {
  const id = randomUUID()
  const starts = {
    start: jest.fn(async () => ({ id })),
    open: jest.fn(async () => ({ id })),
    get: jest.fn(async () => ({ id, phase: 'box' })),
  }
  const before = process.env.AGENTS_CONSOLE_ENABLED
  let permissions: string[]
  let apiKey: object | undefined
  let app: INestApplication
  let base: string

  beforeAll(async () => {
    process.env.AGENTS_CONSOLE_ENABLED = 'true'
    const module = await Test.createTestingModule({
      controllers: [AgentStartsController],
      providers: [
        { provide: AgentStartsService, useValue: starts },
        { provide: OrganizationService, useValue: { findOne: async (org: string) => ({ id: org }) } },
        {
          provide: OrganizationUserService,
          useValue: { findOneCached: async () => ({ role: 'member', assignedRoles: [{ permissions }] }) },
        },
      ],
    })
      .useMocker(() => ({}))
      .overrideGuard(CombinedAuthGuard)
      .useValue({
        canActivate(context: ExecutionContext) {
          context.switchToHttp().getRequest().user = { userId: 'ana', role: 'user', organizationId: 'org', apiKey }
          return true
        },
      })
      .overrideGuard(AuthenticatedRateLimitGuard)
      .useValue({ canActivate: () => true })
      .compile()
    app = module.createNestApplication()
    app.useGlobalPipes(new ValidationPipe({ transform: true }))
    await app.listen(0, '127.0.0.1')
    base = `${await app.getUrl()}/v1/org/agent-starts`
  })
  afterAll(async () => {
    await app?.close()
    if (before === undefined) delete process.env.AGENTS_CONSOLE_ENABLED
    else process.env.AGENTS_CONSOLE_ENABLED = before
  })
  beforeEach(() => {
    jest.clearAllMocks()
    apiKey = undefined
  })

  const post = () =>
    fetch(base, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ task: 'Do it', agent: 'codex', account: 'openai', model: 'gpt-6' }),
    })

  it('starts and follows an agent for a caller who may write Boxes', async () => {
    permissions = ['write:boxes']
    const made = await post()
    expect([made.status, await made.json()]).toEqual([202, { id }])
    expect((await fetch(`${base}/${id}`)).status).toBe(200)
    expect(starts.start).toHaveBeenCalledWith(
      expect.objectContaining({ userId: 'ana', organizationId: 'org' }),
      expect.objectContaining({ task: 'Do it' }),
    )
  })

  const terminal = (choice: object) =>
    fetch(`${base}/terminal`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ agent: 'codex', ...choice }),
    })

  it('accepts one structured target and rejects invalid agent, model and account combinations', async () => {
    permissions = ['write:boxes']
    const use = (fallback_agent: unknown) =>
      fetch(base, {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({
          task: 'Explain',
          agent: 'claude',
          account: 'claude-plan',
          model: 'claude-sonnet-4-6',
          credential_id: id,
          fallback_agent,
        }),
      })
    const codex = { agent: 'codex', account: 'chatgpt', model: 'gpt-6' }
    for (const invalid of [
      [],
      [codex],
      { ...codex, model: 'a\nb' },
      { ...codex, agent: 'claude' },
      { ...codex, account: 'claude-plan' },
      { ...codex, credential_id: 'wrong' },
    ])
      expect((await use(invalid)).status).toBe(400)
    expect((await use(codex)).status).toBe(202)
    expect(starts.start).toHaveBeenCalledTimes(1)
  })

  it('only forwards an explicit model and plan together from an authorized dashboard', async () => {
    const choice = { account: 'chatgpt', model: 'gpt-6' }
    permissions = ['write:boxes']
    for (const invalid of [
      { account: 'chatgpt' },
      { model: 'gpt-6' },
      { ...choice, account: 'openai' },
      { ...choice, account: null },
      { ...choice, model: '' },
    ])
      expect((await terminal(invalid)).status).toBe(400)
    expect((await terminal(choice)).status).toBe(202)
    expect(starts.open).toHaveBeenCalledWith(
      expect.objectContaining({ userId: 'ana' }),
      'codex',
      expect.objectContaining(choice),
    )
    permissions = []
    expect((await terminal(choice)).status).toBe(403)
    permissions = ['write:boxes']
    apiKey = { organizationId: 'org', permissions }
    expect((await terminal(choice)).status).toBe(403)
    expect(starts.open).toHaveBeenCalledTimes(1)
  })

  it('refuses an API key, which must not spend the account of its owner', async () => {
    permissions = ['write:boxes']
    apiKey = { organizationId: 'org', permissions }
    expect((await post()).status).toBe(403)
    expect(starts.start).not.toHaveBeenCalled()
    expect((await fetch(`${base}/${id}`)).status).toBe(200)
  })

  it.each([[[]], [['delete:boxes']]])('refuses a caller with only %j', async (held) => {
    permissions = held
    expect([(await post()).status, (await fetch(`${base}/${id}`)).status]).toEqual([403, 403])
    expect(starts.start).not.toHaveBeenCalled()
    expect(starts.get).not.toHaveBeenCalled()
  })
})
