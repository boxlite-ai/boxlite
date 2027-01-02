// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { NotFoundException, ValidationPipe } from '@nestjs/common'
import type { Redis } from 'ioredis'
import { randomUUID } from 'node:crypto'
import { Readable } from 'node:stream'
import { text } from 'node:stream/consumers'
import { runInNewContext } from 'node:vm'
import tar from 'tar-stream'
import { DataSource } from 'typeorm'
import { AccountNotConnected, type AgentAccountsService } from '../agent-accounts/agent-accounts.service'
import type { AgentKeysService } from '../agent-accounts/agent-keys.service'
import { AddAgentKeys1798502400000 } from '../migrations/pre-deploy/1798502400000-add-agent-keys-migration'
import { AgentModelService } from '../agent-model/agent-model.service'
import { AgentIndex } from '../boxlite-rest/agent-console'
import type { BoxService } from '../box/services/box.service'
import type { OrganizationAuthContext } from '../common/interfaces/auth-context.interface'
import type { TypedConfigService } from '../config/typed-config.service'
import type { McpDispatcher } from '../mcp/mcp-dispatcher'
import { AgentConsole1798000000000 } from '../migrations/pre-deploy/1798000000000-agent-console-migration'
import { AddAgentAccountsAndStarts1798210800000 } from '../migrations/pre-deploy/1798210800000-add-agent-accounts-and-starts-migration'
import { AddAgentAccountTypes1798416000000 } from '../migrations/pre-deploy/1798416000000-add-agent-account-types-migration'
import { AgentStartsController, OpenTerminalInput, StartAgentInput } from './agent-starts.controller'
import { AgentStartsService, type StartInput } from './agent-starts.service'
import { AgentTerminalsService } from './agent-terminals.service'

// Reached through `McpDispatcher`; it ships ESM that Jest does not transform.
jest.mock('http-proxy-middleware', () => ({ createProxyMiddleware: jest.fn() }))

const describeIfDatabase = process.env.DB_HOST ? describe : describe.skip
const schema = `agent_starts_${process.pid}_${randomUUID().replaceAll('-', '')}`
const KEY = 'blm_the-key-of-the-box'

type Call = { user: Record<string, unknown>; method: string; path: string; body: any }
const scriptOf = (call: Call): string => call.body?.args?.join('\n') ?? ''

describeIfDatabase('agent starts (real PostgreSQL)', () => {
  const org = randomUUID()
  const as = (userId: string) => ({ organizationId: org, userId }) as OrganizationAuthContext
  const ana = as('ana')
  const task: StartInput = {
    task: 'Fix the build\nand the tests',
    agent: 'codex',
    account: 'openai',
    model: 'gpt-6',
    repository: 'octocat/Hello-World',
  }
  let db: DataSource
  let calls: Call[]
  let made: number
  /** Runs before a route answers. Throw or return an answer to change what happens. */
  let on: (call: Call) => Promise<{ status: number; json?: unknown } | void> | void
  const destroy = jest.fn()
  let service: AgentStartsService

  /** The API's routes, as far as a start uses them. */
  const request = async (user: Call['user'], method: string, url: string, body: unknown) => {
    const call = { user, method, path: url.replace(`/api/v1/${org}`, ''), body: body as Call['body'] }
    calls.push(call)
    const other = await on(call)
    if (other) return other
    if (call.path === '/boxes') {
      const id = `box-${++made}`
      await db.query('INSERT INTO box VALUES ($1, $2, $3)', [id, org, call.body.name])
      return { status: 201, json: { box_id: id } }
    }
    if (call.path.endsWith('/exec')) return { status: 200, json: { exit_code: 0 } }
    if (call.path.endsWith('/agents')) return { status: 201, json: { id: 'codex_1' } }
    return { status: 200, json: {} }
  }
  const issueKey = jest.fn()
  const fallback = {
    prepare: jest.fn(),
    arm: jest.fn().mockResolvedValue({ key: 'bkf_test', api: 'https://api.openai.com/v1' }),
  }
  let types: string[]
  let pairs: string[]
  /** There for a ChatGPT account from a one-time code. */
  let chatgptAccount: string | undefined
  const named = { prepare: jest.fn(), issue: jest.fn() }
  const models = jest.fn(async (_: unknown, account: string) =>
    account === 'bedrock' ? ['us.anthropic.claude-sonnet-5', 'openai.gpt-6'] : ['gpt-6', 'azure-gpt'],
  )
  const instance = (url: string | undefined = 'https://api.example.com/api/agent-model/v1') =>
    new AgentStartsService(
      db,
      {
        get: (name: string) => (name === 'agentAccounts.pairs' ? pairs : name === 'agentAccounts.types' ? types : url),
        getOrThrow: () => url,
      } as unknown as TypedConfigService,
      {
        models,
        credential: async (_: unknown, account: string) => ({
          api: 'https://api.openai.com/v1',
          token: 'the-real-credential',
          fields: account === 'foundry' ? { resource: 'ana-ai', claude: 'gpt-6' } : undefined,
          chatgptAccount,
        }),
      } as unknown as AgentAccountsService,
      { issueKey, fallback } as unknown as AgentModelService,
      { destroy } as unknown as BoxService,
      { request } as unknown as McpDispatcher,
      new AgentTerminalsService(db, {} as BoxService),
      named as unknown as AgentKeysService,
    )
  const ended = async (id: string) => {
    for (;;) {
      const start = await service.get(ana, id)
      if (start.error || start.phase === 'done') return start
      await new Promise((next) => setTimeout(next, 5))
    }
  }
  const goSilent = () => db.query(`UPDATE agent_start SET seen_at = now() - interval '3 minutes'`)
  const boxes = async () => (await db.query(`SELECT id FROM box WHERE "desiredState" <> 'destroyed'`)).length
  /** A failed start shows its error before it deletes its Box, so this waits for the deletion. */
  const noBoxLeft = async () => {
    const deadline = Date.now() + 2000
    while (await boxes()) {
      if (Date.now() > deadline) throw new Error('A failed start left its Box behind')
      await new Promise((next) => setTimeout(next, 5))
    }
  }
  /** Stops the job inside a step until `go` is called. */
  const pauseAt = (step: (call: Call) => boolean) => {
    let go = () => undefined as void
    const paused = new Promise<void>((reached) => {
      const wait = new Promise<void>((resume) => (go = resume))
      on = async (call) => {
        if (!step(call)) return
        reached()
        await wait
      }
    })
    return { paused, go: () => go() }
  }

  beforeAll(async () => {
    db = await new DataSource({
      type: 'postgres',
      host: process.env.DB_HOST,
      port: Number(process.env.DB_PORT || 5432),
      username: process.env.DB_USERNAME,
      password: process.env.DB_PASSWORD,
      database: process.env.DB_DATABASE,
      extra: { options: `-c search_path=${schema}` },
    }).initialize()
    await db.query(`CREATE SCHEMA "${schema}"`)
    await db.query('CREATE TABLE organization (id uuid PRIMARY KEY)')
    await db.query(`CREATE TABLE box (id varchar PRIMARY KEY, "organizationId" uuid, name text,
      state text DEFAULT 'started', "desiredState" text DEFAULT 'started')`)
    await db.query('INSERT INTO organization VALUES ($1)', [org])
    await db.query(
      'CREATE TABLE organization_user ("organizationId" uuid, "userId" varchar, UNIQUE("organizationId","userId"))',
    )
    const runner = db.createQueryRunner()
    await new AgentConsole1798000000000().up(runner)
    await new AddAgentAccountsAndStarts1798210800000().up(runner)
    await new AddAgentAccountTypes1798416000000().up(runner)
    await new AddAgentKeys1798502400000().up(runner)
    await runner.release()
  })
  afterAll(async () => {
    if (!db?.isInitialized) return
    await db.query(`DROP SCHEMA IF EXISTS "${schema}" CASCADE`)
    await db.destroy()
  })
  beforeEach(async () => {
    calls = []
    made = 0
    issueKey.mockReset().mockResolvedValue(KEY)
    on = () => undefined
    types = ['claude']
    pairs = []
    chatgptAccount = undefined
    named.prepare.mockReset().mockResolvedValue({ api: 'unused', token: 'provider-secret' })
    named.issue.mockReset().mockResolvedValue('bkn_box-key')
    await db.query('TRUNCATE box, agent_start, console_agent, agent_account, organization_user CASCADE')
    await db.query('INSERT INTO organization_user VALUES ($1, $2)', [org, 'ana'])
    destroy.mockReset().mockImplementation(async (id: string) => {
      const [, deleted] = await db.query(`UPDATE box SET "desiredState" = 'destroyed' WHERE id = $1`, [id])
      if (!deleted) throw new NotFoundException()
    })
    service = instance()
  })
  // Each test names its first Box box-1, so a deletion that outlives its test would delete the next test's Box.
  afterEach(() => Promise.allSettled(destroy.mock.results.map(({ value }) => value)))

  it('starts only Codex on a ChatGPT account from a one-time code', async () => {
    const openCode: StartInput = { ...task, agent: 'opencode', account: 'chatgpt', model: 'openai/gpt-6' }
    expect((await ended((await service.start(ana, openCode)).id)).phase).toBe('done')
    chatgptAccount = 'acct-ana'
    await expect(service.start(ana, openCode)).rejects.toMatchObject({ status: 409 })
    expect((await ended((await service.start(ana, { ...task, account: 'chatgpt' })).id)).phase).toBe('done')
  })

  it('makes a Box, sets up the agent and gives it the task', async () => {
    const { id } = await service.start(ana, task)
    expect(await ended(id)).toEqual({
      id,
      task: task.task,
      agent: 'codex',
      phase: 'done',
      box_id: 'box-1',
      agent_id: 'codex_1',
    })
    expect(calls.map(({ method, path }) => `${method} ${path}`)).toEqual([
      'POST /boxes',
      'POST /boxes/box-1/exec',
      'PUT /boxes/box-1/files?path=%2Fhome%2Fboxlite',
      'POST /boxes/box-1/exec',
      'POST /boxes/box-1/agents',
      'PATCH /boxes/box-1/agents/codex_1',
      'POST /boxes/box-1/agents/codex_1/turns',
    ])
    expect(calls.every(({ user }) => user.userId === 'ana')).toBe(true)
    expect(calls[0].body.name).toMatch(/^agent-[0-9a-f]{12}$/)
    expect(calls[4].body).toEqual({
      agent: 'codex',
      options: { cwd: '/workspace/Hello-World', config: { model: 'gpt-6' } },
    })
    expect(calls[5].body).toEqual({ title: 'Fix the build' })
    expect(calls[6].body).toEqual({ text: task.task })
    expect(
      await db.query('SELECT box_id, agent_id, account_provider, repository, created_by FROM console_agent'),
    ).toEqual([
      {
        box_id: 'box-1',
        agent_id: 'codex_1',
        account_provider: 'openai',
        repository: task.repository,
        created_by: 'ana',
      },
    ])
    expect(issueKey.mock.calls).toEqual([[ana, 'box-1', 'openai']])
    await expect(service.get(as('ben'), id)).rejects.toBeInstanceOf(NotFoundException)
  })

  it('puts only the key of the Box in it, in a file its owner alone can read', async () => {
    await ended((await service.start(ana, task)).id)
    const files: Record<string, { mode?: number; text: string }> = {}
    const extract = tar.extract()
    Readable.from(calls[2].body).pipe(extract)
    for await (const entry of extract) files[entry.header.name] = { mode: entry.header.mode, text: await text(entry) }
    expect(files['.boxlite-agent/model-key']).toEqual({ mode: 0o600, text: KEY })
    expect(files['.codex/config.toml'].text).toContain('base_url = "https://api.example.com/api/agent-model/v1"')
    const others = JSON.stringify([calls.filter((_, i) => i !== 2), await db.query('SELECT * FROM agent_start')])
    expect(others).not.toContain(KEY)
    expect(others + JSON.stringify(files)).not.toContain('the-real-credential')
  })

  /** What OpenCode reads in the Box. */
  const openCodeFiles = async () => {
    const extract = tar.extract()
    Readable.from(calls[2].body).pipe(extract)
    const files: Record<string, string> = {}
    for await (const entry of extract) files[entry.header.name] = await text(entry)
    return files
  }
  const openCodeSettings = async () => JSON.parse((await openCodeFiles())['.config/opencode/opencode.jsonc'])

  it.each(['provider', 'named'])('runs a repeated Messages shell write once with a %s key', async (kind) => {
    const account = 'anthropic-compatible'
    const input: StartInput = { ...task, agent: 'opencode', account, model: 'anthropic-compatible/gpt-6' }
    if (kind === 'named') input.credential_id = randomUUID()
    await expect(ended((await service.start(ana, input)).id)).resolves.toMatchObject({ phase: 'done' })
    expect(calls[0].body.env).toEqual({ OPENCODE_DISABLE_PROJECT_CONFIG: '1' })
    const files = await openCodeFiles()
    const source = files['.config/opencode/plugins/boxlite-messages.js']

    // Run the plugin shipped to the Box. Without a hook OpenCode dispatches every call.
    const load = async () => {
      type Hook = (event: Record<string, unknown>) => void
      const hooks: Record<string, Hook> = {}
      const domain = {
        hook: (name: string, fn: Hook) => {
          hooks[name] = fn
        },
      }
      if (source) {
        const plugin = runInNewContext(`(${source.replace(/^export default /, '')})`)
        await plugin.setup({ tool: domain, session: domain })
      }
      return hooks
    }
    const hooks = await load()
    const command = 'printf X >> marker'
    const call = { tool: 'shell', sessionID: 's1', messageID: 'm1', input: { command } }
    const dispatch = async (id: string, changes = {}) => {
      await hooks['execute.before']?.({ ...call, id, ...changes })
      return id
    }
    const attempts = await Promise.allSettled([
      dispatch('first'),
      dispatch('other', { input: { command: 'pwd' } }),
      dispatch('repeat', { input: { timeout: 120000, command, background: false } }),
      dispatch('again'),
    ])
    expect(attempts.filter((a) => a.status === 'fulfilled').map((a) => a.value)).toEqual(['first', 'other'])
    expect(attempts[2]).toMatchObject({ status: 'rejected', reason: { message: expect.stringMatching(/duplicate/i) } })

    await dispatch('directory', { input: { command, workdir: 'subdir' } })
    await dispatch('timeout', { input: { command, timeout: 0 } })
    await dispatch('background', { input: { command, background: true } })
    await dispatch('different tool', { tool: 'write' })
    await dispatch('different session', { sessionID: 's2' })
    await expect(dispatch('still reserved')).rejects.toThrow(/duplicate/i)
    await dispatch('next reply', { messageID: 'm2' })
    await hooks['experimental.idle']({ sessionID: 's1' })
    await dispatch('after idle', { messageID: 'm2' })
    await expect(dispatch('other session still reserved', { sessionID: 's2' })).rejects.toThrow(/duplicate/i)
    const restarted = await load()
    await restarted['execute.before']({ ...call, id: 'replay' })
  })

  it.each([
    ['grok', 'xai/gpt-6', { xai: { models: { 'gpt-6': { name: 'gpt-6' }, 'azure-gpt': { name: 'azure-gpt' } } } }],
    [
      'aster',
      'aster/gpt-6',
      {
        aster: { models: { 'gpt-6': { name: 'gpt-6', package: '@opencode/ai/providers/openai-compatible' } } },
      },
    ],
    [
      'foundry',
      'foundry/gpt-6',
      // Each model of one account may need another format.
      {
        foundry: {
          models: {
            'gpt-6': { name: 'gpt-6', package: '@opencode/ai/providers/anthropic-compatible' },
            'azure-gpt': { name: 'azure-gpt', package: '@opencode/ai/providers/openai-compatible/responses' },
          },
        },
      },
    ],
    ['openai', 'openai/gpt-6', { openai: { settings: { baseURL: 'https://api.example.com/api/agent-model/v1' } } }],
  ] as const)('points OpenCode at the relay for a %s account', async (account, model, providers) => {
    await ended((await service.start(ana, { ...task, agent: 'opencode', account, model })).id)
    const settings = await openCodeSettings()
    expect(Object.keys(await openCodeFiles()).some((file) => file.startsWith('.config/opencode/plugins/'))).toBe(false)
    expect(settings.providers).toMatchObject(providers)
    expect(Object.keys(settings.providers)).toEqual(Object.keys(providers))
    expect(calls[4].body.options.config).toEqual({ model })
    expect(issueKey.mock.calls).toEqual([[ana, 'box-1', account]])
  })

  it('gates new pairings, filters deployments before allocating a Box, and launches a Responses deployment', async () => {
    const input = { ...task, account: 'foundry' as const, model: 'azure-gpt' }
    await expect(service.start(ana, input)).rejects.toMatchObject({ status: 409 })
    pairs = ['codex:foundry', 'claude:bedrock']
    await expect(service.start(ana, { ...input, model: 'gpt-6' })).rejects.toMatchObject({ status: 409 })
    await expect(
      service.start(ana, { ...task, account: 'bedrock', agent: 'claude', model: 'openai.gpt-6' }),
    ).rejects.toMatchObject({ status: 409 })
    await expect(service.start(ana, { ...input, fallback_ids: [randomUUID()] })).rejects.toMatchObject({ status: 409 })
    expect(calls).toHaveLength(0)
    expect(await ended((await service.start(ana, input)).id)).toMatchObject({ phase: 'done', agent_id: 'codex_1' })
    expect(calls[4].body.options.config).toEqual({ model: 'azure-gpt' })
    expect(issueKey).toHaveBeenCalledWith(ana, 'box-1', 'foundry')
  })

  it('starts the native program once with a repository and a relay key, without a personal login', async () => {
    pairs = ['claude:bedrock']
    const input: StartInput = { ...task, agent: 'claude', account: 'bedrock', model: 'us.anthropic.claude-sonnet-5' }
    expect(await ended((await service.start(ana, input)).id)).toMatchObject({ phase: 'done', agent_id: 'terminal' })
    expect(calls.some((c) => c.path.endsWith('/agents'))).toBe(false)
    expect(calls.filter((c) => scriptOf(c).includes('open start'))).toHaveLength(1)
    expect(scriptOf(calls[calls.length - 2])).toContain('git clone')
    const files: Record<string, string> = {}
    const extract = tar.extract()
    Readable.from(calls.find((c) => c.method === 'PUT')?.body).pipe(extract)
    for await (const entry of extract) files[entry.header.name] = await text(entry)
    expect(files).toMatchObject({
      '.boxlite-agent/task': task.task,
      '.boxlite-agent/cwd': '/workspace/Hello-World',
      '.boxlite-agent/model-key': KEY,
      '.boxlite-agent/model': input.model,
    })
    expect(JSON.stringify(files)).not.toContain('the-real-credential')
    expect(await db.query('SELECT 1 FROM agent_terminal')).toEqual([])
    expect((await new AgentIndex(db).list(org, 'ana')).items[0]).toMatchObject({
      agent_id: 'terminal',
      provider: 'claude',
      account: 'bedrock',
      repository: task.repository,
    })
  })

  it('starts a managed Claude chat with only its relay grant in a shared Box', async () => {
    await db.query('INSERT INTO organization_user VALUES ($1, $2)', [org, 'ben'])
    const input: StartInput = { ...task, agent: 'claude', account: 'claude-plan', model: 'claude-sonnet-4-6' }
    await expect(service.start(ana, input)).rejects.toMatchObject({ status: 409 })
    expect(calls).toHaveLength(0)
    on = async (call) => (call.path.endsWith('/agents') ? { status: 201, json: { id: 'claude_1' } } : undefined)
    const { id } = await service.start(ana, { ...input, credential_id: randomUUID() })
    expect(await ended(id)).toMatchObject({ phase: 'done', agent_id: 'claude_1' })
    const files: Record<string, string> = {}
    const extract = tar.extract()
    Readable.from(calls.find((c) => c.method === 'PUT')?.body).pipe(extract)
    for await (const entry of extract) files[entry.header.name] = await text(entry)
    expect(files).toEqual({
      '.boxlite-agent': '',
      '.boxlite-agent/model-key': 'bkn_box-key',
      '.boxlite-agent/model': input.model,
      '.boxlite-agent/base': 'https://api.example.com/api/agent-model',
    })
    expect(calls.filter((c) => c.path.endsWith('/turns')).map((c) => c.body)).toEqual([{ text: task.task }])
    expect(await db.query('SELECT 1 FROM agent_terminal')).toEqual([])
  })

  it.each(['codex', 'opencode'] as const)(
    'prepares the %s fallback in the same workspace with a separate dormant key',
    async (agent) => {
      const input: StartInput = {
        ...task,
        agent: 'claude',
        account: 'claude-plan',
        model: 'claude-sonnet-4-6',
        credential_id: randomUUID(),
        fallback_agent: { agent, model: agent === 'codex' ? 'gpt-6' : 'openai/gpt-6', account: 'openai' },
      }
      await expect(service.start(ana, { ...input, agent: 'codex' })).rejects.toMatchObject({ status: 409 })
      expect(calls).toHaveLength(0)
      on = async (call) => (call.path.endsWith('/agents') ? { status: 201, json: { id: 'claude_fork' } } : undefined)
      const start = await service.start(ana, input)
      expect(await ended(start.id)).toMatchObject({ phase: 'done', agent_id: 'claude_fork' })
      const files: Record<string, string> = {}
      const extract = tar.extract()
      Readable.from(calls.find((c) => c.method === 'PUT')?.body).pipe(extract)
      for await (const entry of extract) files[entry.header.name] = await text(entry)
      expect(files['.boxlite-agent/model-key']).toBe('bkn_box-key')
      expect(files['.boxlite-agent/fallback-key']).toBe('bkf_test')
      expect(JSON.parse(files['.boxlite-agent/fallback.json'])).toEqual({ agent, model: input.fallback_agent?.model })
      const config = files[agent === 'codex' ? '.codex/config.toml' : '.config/opencode/opencode.jsonc']
      expect(config).toContain('/home/boxlite/.boxlite-agent/fallback-key')
      expect(config).not.toContain('bkf_test')
      expect(JSON.stringify(files)).not.toContain('provider-secret')
      expect(calls.filter((c) => c.path.endsWith('/turns'))).toHaveLength(1)
      expect(made).toBe(1)
    },
  )

  it('uses only the selected named keys and rejects an unauthorized selection before allocation', async () => {
    const input = { ...task, credential_id: randomUUID(), fallback_ids: [randomUUID()] }
    named.prepare.mockRejectedValueOnce(new Error('Revoked'))
    await expect(service.start(ana, input)).rejects.toThrow('Revoked')
    expect(calls).toHaveLength(0)
    expect(await ended((await service.start(ana, input)).id)).toMatchObject({ phase: 'done' })
    expect(named.issue).toHaveBeenCalledWith(ana, 'box-1', input)
    expect(issueKey).not.toHaveBeenCalled()
    expect(calls[2].body.toString()).toContain('bkn_box-key')
    expect(calls[2].body.toString()).not.toContain('provider-secret')
  })

  it.each([
    ['codex', 'codex-cli'],
    ['gemini', 'google'],
    ['muse', 'muse-plan'],
    ['copilot', 'copilot'],
  ] as const)('prepares %s for an in-Box sign-in with the requested repository', async (agent, type) => {
    await expect(service.open(ana, agent)).rejects.toMatchObject({ status: 503 })
    expect(calls).toHaveLength(0)
    types = [type]
    const options = { task: task.task, repository: task.repository }
    const { id } = await service.open(ana, agent, options)
    expect(await ended(id)).toMatchObject({ task: task.task, agent_id: 'terminal', phase: 'done' })
    expect(scriptOf(calls[calls.length - 1])).toContain('git clone')
    expect(calls[3].body.toString()).toContain(task.task)
    expect(issueKey).not.toHaveBeenCalled()
    await db.query('INSERT INTO organization_user VALUES ($1,$2)', [org, 'ben'])
    await expect(service.open(ana, agent, options)).rejects.toMatchObject({ status: 409 })
    expect(made).toBe(1)
  })

  describe('a terminal with a personal dashboard connection', () => {
    const selection = { account: 'chatgpt', model: 'gpt-6' } as const
    beforeEach(async () => {
      types = ['codex-cli', 'claude']
      await db.query(
        `INSERT INTO agent_account (org_id, user_id, provider, credential, status)
         VALUES ($1, 'ana', 'chatgpt', 'sealed', 'connected')`,
        [org],
      )
      const relay = new AgentModelService(
        db,
        {} as Redis,
        {} as AgentAccountsService,
        {} as BoxService,
        {} as AgentKeysService,
      )
      issueKey.mockImplementation(relay.issueKey.bind(relay))
    })

    it('opens Codex on an account from a one-time code', async () => {
      chatgptAccount = 'acct-ana'
      const { id } = await service.open(ana, 'codex', selection)
      expect(await ended(id)).toMatchObject({ phase: 'done', agent_id: 'terminal' })
      expect(issueKey).toHaveBeenCalledWith(ana, 'box-1', 'chatgpt')
    })

    it('uses one private Box grant and lists the terminal once, including after disconnect', async () => {
      const { id } = await service.open(ana, 'codex', { ...selection, repository: task.repository })
      expect(await ended(id)).toMatchObject({ phase: 'done', agent_id: 'terminal' })
      expect(issueKey).toHaveBeenCalledWith(ana, 'box-1', 'chatgpt')
      expect(calls.some((c) => c.path.includes('/agents'))).toBe(false)
      expect(await db.query('SELECT box_id FROM agent_terminal')).toEqual([{ box_id: 'box-1' }])
      const files: Record<string, string> = {}
      const extract = tar.extract()
      Readable.from(calls.find((c) => c.method === 'PUT')?.body).pipe(extract)
      for await (const entry of extract) files[entry.header.name] = await text(entry)
      expect(files['.boxlite-agent/model-key']).toMatch(/^blm_/)
      expect(files['.boxlite-agent/task']).toBeUndefined()
      expect(JSON.stringify(files)).not.toContain('the-real-credential')
      const list = async (user: string) => (await new AgentIndex(db).list(org, user)).items
      expect(await list('ana')).toMatchObject([
        { box_id: 'box-1', account: 'chatgpt', agent_id: 'terminal', key_revoked: false, repository: task.repository },
      ])
      expect(await list('ben')).toMatchObject([{ account: null }])
      await db.query('DELETE FROM agent_account')
      expect(await list('ana')).toMatchObject([{ account: 'chatgpt', key_revoked: true }])
    })

    it('refuses an incompatible, stale or disabled choice before creating a Box', async () => {
      await expect(service.open(ana, 'claude', selection)).rejects.toMatchObject({ status: 400 })
      await expect(service.open(ana, 'codex', { ...selection, model: 'gone' })).rejects.toMatchObject({ status: 409 })
      await expect(instance('').open(ana, 'codex', selection)).rejects.toMatchObject({ status: 503 })
      models.mockRejectedValueOnce(new AccountNotConnected())
      await expect(service.open(ana, 'codex', selection)).rejects.toThrow(AccountNotConnected)
      types = []
      await expect(service.open(ana, 'codex', selection)).rejects.toMatchObject({ status: 503 })
      expect(calls).toEqual([])
    })

    it('checks membership again before issuing a grant', async () => {
      const { paused, go } = pauseAt((c) => c.path === '/boxes')
      const { id } = await service.open(ana, 'codex', selection)
      await paused
      await db.query('INSERT INTO organization_user VALUES ($1,$2)', [org, 'ben'])
      go()
      expect((await ended(id)).error).toContain('only member')
      expect(issueKey).not.toHaveBeenCalled()
      await noBoxLeft()
    })

    it('discards the Box when the person disconnects before key issuance', async () => {
      const { paused, go } = pauseAt((c) => c.path.endsWith('/exec'))
      const { id } = await service.open(ana, 'codex', selection)
      await paused
      await db.query('DELETE FROM agent_account')
      go()
      expect((await ended(id)).error).toContain('Connect it again')
      expect(issueKey).toHaveBeenCalledTimes(1)
      expect(await db.query('SELECT 1 FROM agent_model_key')).toEqual([])
      expect(calls.some((c) => c.method === 'PUT')).toBe(false)
      await noBoxLeft()
    })
  })

  it('opens the mounted Codex CLI in a personal terminal without a relay key or managed chat', async () => {
    types = ['codex-cli']
    const { id } = await service.open(ana, 'codex')
    expect(await ended(id)).toMatchObject({ phase: 'done', agent: 'codex', agent_id: 'terminal' })
    expect(calls[0].body).toMatchObject({ auto_stop: 8 * 60 * 60, auto_resume: false })
    expect(calls[1].body.args).toEqual(expect.arrayContaining(['test -x "$1"', '/opt/boxlite/agents/codex/bin/codex']))
    expect(scriptOf(calls[2])).toContain('tmux')
    expect(calls.some(({ path }) => path.includes('/agents'))).toBe(false)
    expect(issueKey).not.toHaveBeenCalled()
    expect(named.issue).not.toHaveBeenCalled()
    expect((await new AgentIndex(db).list(org, 'ana')).items).toMatchObject([
      { box_id: 'box-1', agent_id: 'terminal', provider: 'codex', account: null },
    ])
  })

  it('cleans up a personal Box if the Runner did not mount Codex', async () => {
    types = ['codex-cli']
    on = async (call) =>
      scriptOf(call).includes('/opt/boxlite/agents/codex/bin/codex')
        ? { status: 200, json: { exit_code: 1 } }
        : undefined
    const { id } = await service.open(ana, 'codex')
    expect(await ended(id)).toMatchObject({
      phase: 'install',
      error: 'This Box did not get the agent program. Try again later.',
    })
    expect(calls).toHaveLength(2)
    await service.cleanUp()
    expect(await boxes()).toBe(0)
  })

  it('does not start Codex on an account it cannot use', async () => {
    await expect(service.start(ana, { ...task, account: 'grok' })).rejects.toMatchObject({ status: 409 })
    expect(calls).toEqual([])
  })

  it("gives OpenCode the repository's guide, but not its settings", async () => {
    await ended((await service.start(ana, { ...task, agent: 'opencode', model: 'openai/gpt-6' })).id)
    expect(calls[0].body.env).toEqual({ OPENCODE_DISABLE_PROJECT_CONFIG: '1' })
    expect((await openCodeSettings()).instructions).toEqual(['/workspace/Hello-World/AGENTS.md'])
    expect(calls[4].body.options.cwd).toBe('/workspace/Hello-World')
  })

  it.each([
    ['box', (c: Call) => c.path === '/boxes', 'You reached your Box limit.', 0],
    ['install', (c: Call) => c.path.includes('/files'), 'You reached your Box limit.', 1],
    ['repository', (c: Call) => scriptOf(c).includes('git clone'), 'You reached your Box limit.', 1],
    ['agent', (c: Call) => c.path.endsWith('/turns'), 'You reached your Box limit.', 1],
  ])('says why it failed in %s, and leaves no Box', async (phase, step, message, deleted) => {
    on = async (call) => (step(call) ? { status: 403, json: { error: { message } } } : undefined)
    expect(await ended((await service.start(ana, task)).id)).toMatchObject({ phase, error: message })
    await noBoxLeft()
    expect(destroy).toHaveBeenCalledTimes(deleted)
  })

  it.each([
    ['goes on after one', 1, undefined],
    ['says what failed after two', 2, 'Could not install Claude Code. Try again later.'],
  ])('installs on a slow connection: %s command ran out of time', async (_, slow, error) => {
    types = ['claude']
    let late = 0
    on = async (call) =>
      scriptOf(call).includes('sha256sum') && late++ < slow ? { status: 200, json: { exit_code: 124 } } : undefined
    expect((await ended((await service.open(ana, 'claude')).id)).error).toBe(error)
  })

  it('names the repository that could not be read, and hides a server fault', async () => {
    on = async (call) =>
      scriptOf(call).includes('git clone') ? { status: 200, json: { exit_code: 128, stderr: 'fatal' } } : undefined
    expect((await ended((await service.start(ana, task)).id)).error).toContain('Could not get octocat/Hello-World')
    await db.query('TRUNCATE box CASCADE')
    on = async (call) => (call.path.endsWith('/agents') ? { status: 502, json: { message: 'at 10.0.0.7' } } : undefined)
    expect((await ended((await service.start(ana, task)).id)).error).toBe(
      'Something went wrong. Start the agent again.',
    )
  })

  it('fails the start, and leaves no Box, when the account is gone by then', async () => {
    issueKey.mockRejectedValue(new Error('no account'))
    expect(await ended((await service.start(ana, task)).id)).toMatchObject({ phase: 'install' })
    await service.cleanUp()
    expect(await boxes()).toBe(0)
  })

  it('names the account in the list of agents only to its owner', async () => {
    await ended((await service.start(ana, task)).id)
    const list = async (userId: string) => (await new AgentIndex(db).list(org, userId)).items
    expect(await list('ana')).toEqual([
      expect.objectContaining({ box_id: 'box-1', repository: task.repository, account: 'openai' }),
    ])
    expect(await list('ben')).toEqual([
      expect.objectContaining({ box_id: 'box-1', repository: task.repository, account: null }),
    ])
  })

  it('tells every member when the key of an agent is gone', async () => {
    await ended((await service.start(ana, task)).id)
    await db.query(
      `WITH a AS (INSERT INTO agent_account (org_id, user_id, provider, credential, status)
         VALUES ($1, 'ana', 'openai', 'sealed', 'connected') RETURNING id)
       INSERT INTO agent_model_key (box_id, key_hash, account_id) SELECT 'box-1', 'hash', id FROM a`,
      [org],
    )
    await db.query(`INSERT INTO box (id, "organizationId", name) VALUES ('own', $1, 'own')`, [org])
    await db.query(
      `INSERT INTO console_agent (org_id, box_id, agent_id, provider, created_by) VALUES ($1, 'own', 'a', 'codex', 'ana')`,
      [org],
    )
    const revoked = async (userId: string) =>
      Object.fromEntries(
        (await new AgentIndex(db).list(org, userId)).items.map((item) => [item.box_id, item.key_revoked]),
      )
    // An agent someone set up in a Box never had a key.
    expect(await revoked('ana')).toEqual({ 'box-1': false, own: false })
    await db.query('DELETE FROM agent_account')
    expect(await revoked('ana')).toEqual({ 'box-1': true, own: false })
    expect(await revoked('ben')).toEqual({ 'box-1': true, own: false })
  })

  it('makes nothing without the address of the relay, or with agents turned off', async () => {
    await expect(instance('').start(ana, task)).rejects.toMatchObject({ status: 503 })
    const before = process.env.AGENTS_CONSOLE_ENABLED
    process.env.AGENTS_CONSOLE_ENABLED = 'false'
    try {
      const controller = new AgentStartsController(service)
      expect(() => controller.start(ana, task)).toThrow(NotFoundException)
      expect(() => controller.get(ana, randomUUID())).toThrow(NotFoundException)
    } finally {
      if (before === undefined) delete process.env.AGENTS_CONSOLE_ENABLED
      else process.env.AGENTS_CONSOLE_ENABLED = before
    }
    expect(await db.query('SELECT 1 FROM agent_start')).toEqual([])
    expect(calls).toEqual([])
  })

  it('refuses a model the account does not offer, before anything is made', async () => {
    await expect(service.start(ana, { ...task, model: 'gpt-1' })).rejects.toMatchObject({ status: 409 })
    expect(await db.query('SELECT 1 FROM agent_start')).toEqual([])
  })

  it.each([
    ['install', (c: Call) => c.path.includes('/files')],
    ['repository', (c: Call) => scriptOf(c).includes('git clone')],
    ['agent', (c: Call) => c.path.endsWith('/agents')],
  ])('ends a start that went silent in %s, and the old job can no longer change it', async (phase, step) => {
    const { paused, go } = pauseAt(step)
    const { id } = await service.start(ana, task)
    await paused
    await instance().cleanUp()
    expect(await service.get(ana, id)).toEqual(expect.not.objectContaining({ error: expect.anything() }))
    expect(await boxes()).toBe(1)
    await goSilent()
    await instance().cleanUp()
    const over = await service.get(ana, id)
    expect(over).toMatchObject({ phase, error: expect.stringContaining('interrupted') })
    expect(await boxes()).toBe(0)
    go()
    await new Promise((next) => setTimeout(next, 50))
    expect(await service.get(ana, id)).toEqual(over)
    expect(calls.some(({ path }) => path.endsWith('/turns') && phase !== 'agent')).toBe(false)
  })

  it('deletes a Box that appears only after the start was ended', async () => {
    const { paused, go } = pauseAt((call) => call.path === '/boxes')
    const { id } = await service.start(ana, task)
    await paused
    await goSilent()
    await instance().cleanUp()
    destroy.mockRejectedValueOnce(new Error('this instance stops here'))
    go()
    while (!(await boxes())) await new Promise((next) => setTimeout(next, 5))
    await new Promise((next) => setTimeout(next, 20))
    expect(await boxes()).toBe(1)
    await instance().cleanUp()
    expect(await boxes()).toBe(0)
    expect((await service.get(ana, id)).error).toContain('interrupted')
  })

  it('remembers a failed start for as long as its Box cannot be deleted', async () => {
    on = async (call) => (call.path.includes('/files') ? { status: 500 } : undefined)
    destroy.mockRejectedValue(new Error('the Runner is away'))
    await ended((await service.start(ana, task)).id)
    await db.query(`UPDATE agent_start SET created_at = now() - interval '25 hours'`)
    await service.cleanUp()
    expect([await boxes(), (await db.query('SELECT 1 FROM agent_start')).length]).toEqual([1, 1])
    destroy.mockImplementation((id: string) =>
      db.query(`UPDATE box SET "desiredState" = 'destroyed' WHERE id = $1`, [id]),
    )
    await service.cleanUp()
    expect([await boxes(), (await db.query('SELECT 1 FROM agent_start')).length]).toEqual([0, 0])
  })

  it('opens Claude Code in a Box marked for one person before anything is installed', async () => {
    on = async (call) => {
      if (call.path.endsWith('/exec')) expect(await db.query('SELECT 1 FROM agent_terminal')).toHaveLength(1)
    }
    const { id } = await service.open(ana, 'claude')
    expect(await ended(id)).toEqual({
      id,
      task: 'Claude Code',
      agent: 'claude',
      phase: 'done',
      box_id: 'box-1',
      agent_id: 'terminal',
    })
    expect(calls.map(({ method, path }) => `${method} ${path}`)).toEqual([
      'POST /boxes',
      'POST /boxes/box-1/exec',
      'POST /boxes/box-1/exec',
      'PUT /boxes/box-1/files?path=%2Fhome%2Fboxlite',
    ])
    expect(calls[0].body).toMatchObject({ auto_stop: 8 * 60 * 60, auto_resume: false })
    expect(calls.slice(1, 3).map(({ body }) => body.user)).toEqual(['root', 'root'])
    expect(issueKey).not.toHaveBeenCalled()
    expect(await db.query('SELECT box_id, org_id, user_id, program FROM agent_terminal')).toEqual([
      { box_id: 'box-1', org_id: org, user_id: 'ana', program: 'claude' },
    ])
    const { items } = await new AgentIndex(db).list(org, 'ana')
    expect(items).toEqual([expect.objectContaining({ box_id: 'box-1', agent_id: 'terminal', provider: 'claude' })])
    const files: Record<string, string> = {}
    const extract = tar.extract()
    Readable.from(calls[3].body).pipe(extract)
    for await (const entry of extract) files[entry.header.name] = await text(entry)
    expect(files['.boxlite-agent/open']).toContain('export CLAUDE_CONFIG_DIR=/dev/shm/')
  })

  it('leaves no Box when somebody joined while it was made', async () => {
    on = async (call) => {
      if (call.path === '/boxes') await db.query('INSERT INTO organization_user VALUES ($1, $2)', [org, 'ben'])
    }
    const { error } = await ended((await service.open(ana, 'claude')).id)
    expect(error).toContain('only member')
    expect(calls).toHaveLength(1)
    await noBoxLeft()
    await expect(service.open(ana, 'claude')).rejects.toMatchObject({ status: 409 })
    expect(calls).toHaveLength(1)
  })

  it('does not open a program that is switched off', async () => {
    types = []
    await expect(service.open(ana, 'claude')).rejects.toMatchObject({ status: 503 })
    expect(calls).toEqual([])
  })

  it('cleans up nothing else', async () => {
    await ended((await service.start(ana, task)).id)
    const failAt = async (step: (call: Call) => boolean) => {
      on = async (call) => (step(call) ? { status: 500 } : undefined)
      const { id } = await service.start(ana, task)
      await ended(id)
      return (await db.query('SELECT box_name FROM agent_start WHERE id = $1', [id]))[0].box_name
    }
    const freed = await failAt((call) => call.path.includes('/files'))
    const unused = await failAt((call) => call.path === '/boxes')
    await db.query(`INSERT INTO box VALUES ('reused-name', $1, $2), ('other-organization', $3, $4)`, [
      org,
      freed,
      randomUUID(),
      unused,
    ])
    await goSilent()
    await service.cleanUp()
    expect(await boxes()).toBe(3)
    await db.query(`UPDATE agent_start SET created_at = now() - interval '25 hours'`)
    await service.cleanUp()
    expect(await db.query('SELECT 1 FROM agent_start')).toEqual([])
  })
})

describe('which program a person can open', () => {
  const check = (agent: unknown) =>
    new ValidationPipe({ transform: true }).transform({ agent }, { type: 'body', metatype: OpenTerminalInput })
  it('takes only personal terminal programs', async () => {
    for (const agent of ['claude', 'codex', 'copilot', 'gemini', 'muse'])
      await expect(check(agent)).resolves.toEqual({ agent })
    for (const agent of ['codex-cli', 'pi', 'grok-build', 'constructor', undefined])
      await expect(check(agent)).rejects.toMatchObject({ status: 400 })
  })
})

describe('what a start accepts', () => {
  const check = (change: object) =>
    new ValidationPipe({ transform: true }).transform(
      { task: 'Do it', agent: 'codex', account: 'openai', model: 'gpt-6', ...change },
      { type: 'body', metatype: StartAgentInput },
    )
  it.each([{}, { repository: 'a/b' }, { repository: 'my-org/.github' }, { agent: 'opencode' }])(
    'takes %j',
    async (change) => {
      await expect(check(change)).resolves.toMatchObject(change)
    },
  )
  it.each([
    { task: ' \n' },
    { task: undefined },
    { task: 'x'.repeat(20_001) },
    { agent: 'grok-build' },
    { credential_id: 'unknown' },
    { fallback_ids: ['invalid'] },
    { fallback_ids: Array.from({ length: 5 }, () => randomUUID()) },
    { agent: 'constructor' },
    { account: 'copilot' },
    { account: 'codex-cli' },
    { model: 1 },
    { repository: 'a' },
    { repository: 'a/..' },
    { repository: '../b' },
    { repository: 'a/b/c' },
    { repository: '--upload-pack=x' },
    { repository: 'a/b\n' },
  ])('refuses %j', async (change) => {
    await expect(check(change)).rejects.toMatchObject({ status: 400 })
  })
})
