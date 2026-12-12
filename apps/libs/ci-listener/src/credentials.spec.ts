/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { generateKeyPairSync, randomUUID } from 'node:crypto'
import { mkdtempSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { GitHubAppSource } from './github-app'
import { ListenerCredentials } from './credentials'
import { ExecutionLease, ListenerState } from './state/store'
import { SqliteStateDatabase } from './state/sqlite'

describe('CI shared credential ownership', () => {
  const original = global.fetch,
    keys = generateKeyPairSync('rsa', { modulusLength: 2048 })
  const installation = {
    id: 7,
    account: { id: 8, login: 'owner', type: 'User' },
    permissions: { metadata: 'read', actions: 'read', administration: 'write' },
    suspended_at: null,
  }
  let directory: string,
    namespace: string,
    lease: ExecutionLease,
    db: SqliteStateDatabase,
    state: ListenerState,
    provider: ListenerCredentials
  let clock: number,
    issued: number,
    failClose: number,
    failIssue: boolean,
    calls: { path: string; method: string; authorization: string }[]
  let issueGate: { entered: () => void; wait: Promise<void> } | undefined
  beforeEach(async () => {
    directory = mkdtempSync(join(tmpdir(), 'ci-credentials-'))
    db = new SqliteStateDatabase(directory)
    namespace = 'app:' + randomUUID()
    state = new ListenerState(db, namespace)
    await state.initialize()
    lease = (await state.acquire(randomUUID(), 300000))!
    clock = Date.now()
    issued = 0
    failClose = 0
    failIssue = false
    calls = []
    issueGate = undefined
    global.fetch = jest.fn(async (input, options) => {
      const path = new URL(String(input)).pathname,
        method = options?.method ?? 'GET',
        authorization = (options?.headers as Record<string, string>).Authorization
      calls.push({ path, method, authorization })
      if (path === '/app/installations/7') return new Response(JSON.stringify(installation))
      if (path.endsWith('/access_tokens')) {
        const stored = await db.transaction(namespace, (tx) => tx.page('', 100))
        expect(
          stored.some(
            (row) => row.key.startsWith('credential/') && (row.payload as { phase: string }).phase === 'requested',
          ),
        ).toBe(true)
        issueGate?.entered()
        if (issueGate) await issueGate.wait
        if (failIssue) throw new Error('unknown issue response')
        const request = JSON.parse(String(options?.body))
        issued++
        return new Response(
          JSON.stringify({
            token: 'test-private-token-' + issued,
            expires_at: new Date(clock + 3600000).toISOString(),
            permissions: { ...request.permissions, metadata: 'read' },
            ...(request.repository_ids ? { repositories: request.repository_ids.map((id: number) => ({ id })) } : {}),
          }),
          { status: 201 },
        )
      }
      if (path === '/installation/token')
        return failClose-- > 0 ? new Response('{}', { status: 503 }) : new Response(null, { status: 204 })
      return new Response(JSON.stringify({ id: 55 }))
    }) as typeof fetch
    const app = new GitHubAppSource({ issuer: 'test-app', privateKey: () => keys.privateKey, now: () => clock })
    provider = new ListenerCredentials(state, lease, 'scope/test', {
      kind: 'app',
      app,
      installation: await app.installation(7),
    })
  })
  afterEach(async () => {
    failClose = 0
    await provider.close().catch(() => {})
    global.fetch = original
    await db.close()
    rmSync(directory, { recursive: true, force: true })
  })
  const posts = () => calls.filter((call) => call.path.endsWith('/access_tokens'))
  const deletes = () => calls.filter((call) => call.path === '/installation/token')
  it('rejects a new isolated reader after its credential owner closes', async () => {
    await provider.open({ kind: 'jobs', repository: 11 })
    await provider.close()
    expect(() => provider.fork('scope/read')).toThrow('closed')
    expect(posts()).toHaveLength(1)
    expect(deletes()).toHaveLength(1)
  })
  it.each(['app', 'pat'] as const)('retires %s locally after deployment takeover', async (kind) => {
    state = new ListenerState(db, namespace, 1)
    await state.activate()
    lease = (await state.acquire('original-holder', 300000))!
    const app = new GitHubAppSource({ issuer: 'test-app', privateKey: () => keys.privateKey, now: () => clock })
    provider = new ListenerCredentials(
      state,
      lease,
      'scope/takeover',
      kind === 'app'
        ? { kind, app, installation: await app.installation(7) }
        : { kind, repository: 11, token: () => 'test-user-managed-pat' },
    )
    const borrow = await provider.open({ kind: 'jobs', repository: 11 })
    const replacement = new ListenerState(db, namespace, 2)
    await replacement.activate()
    const current = (await replacement.acquire('replacement-holder', 300000))!
    await expect(provider.close()).resolves.toBeUndefined()
    await expect(provider.close()).resolves.toBeUndefined()
    expect(borrow.credential.usable).toBe(false)
    expect(deletes()).toHaveLength(kind === 'app' ? 1 : 0)
    expect(await replacement.scan(current, { prefix: 'credential/' })).toHaveLength(1)
  })
  it('retains remote revocation failure after deployment takeover until a later close succeeds', async () => {
    const borrow = await provider.open({ kind: 'jobs', repository: 11 })
    const replacement = new ListenerState(db, namespace, 2)
    await replacement.activate()
    const current = (await replacement.acquire('replacement-holder', 300000))!
    failClose = 1
    await expect(provider.close()).rejects.toThrow('retirement remains pending')
    expect(borrow.credential.usable).toBe(false)
    expect(deletes()).toHaveLength(1)
    expect(await replacement.scan(current, { prefix: 'credential/' })).toHaveLength(1)
    await expect(provider.close()).resolves.toBeUndefined()
    expect(deletes()).toHaveLength(2)
  })
  it.each([
    null,
    { kind: 'unknown' },
    { kind: 'jobs', repository: 0 },
    { kind: 'repository-runners', repository: 1.5 },
  ])('rejects invalid credential purposes before issuance: %p', async (purpose) => {
    await expect(provider.open(purpose as any)).rejects.toThrow('Invalid GitHub credential')
    expect(posts()).toHaveLength(0)
  })
  it('keeps providers memory-only and makes closing a borrow idempotent', async () => {
    expect(() => JSON.stringify(provider)).toThrow('memory-only')
    const borrow = await provider.open({ kind: 'jobs', repository: 11 })
    await borrow.close()
    await borrow.close()
    expect(deletes()).toHaveLength(1)
  })
  it('preserves issuance and retirement failures and retries the retained cleanup debt', async () => {
    const originalCommit = state.commit.bind(state)
    const commit = jest.spyOn(state, 'commit').mockImplementation(async (lease, mutations) => {
      if (mutations.some((row) => (row.payload as any)?.phase === 'issued')) throw Error('issued state unavailable')
      return originalCommit(lease, mutations)
    })
    failClose = 1
    try {
      const error = await provider.open({ kind: 'jobs', repository: 11 }).catch((error) => error)
      expect(error).toBeInstanceOf(AggregateError)
      expect(error.errors[0].message).toBe('issued state unavailable')
      expect(error.errors).toHaveLength(2)
    } finally {
      commit.mockRestore()
    }
    await provider.close()
    expect(deletes()).toHaveLength(2)
    expect(await state.scan(lease, { prefix: 'credential/' })).toEqual([])
  })
  it('journals issuance before HTTP and retires its exact private credential', async () => {
    const borrow = await provider.open({ kind: 'jobs', repository: 11 })
    expect(await borrow.credential.request('/repos/owner/repo/actions/jobs/55')).toEqual({ id: 55 })
    const rows = await db.transaction(namespace, (tx) => tx.page('', 100))
    expect(JSON.stringify(rows)).not.toContain('test-private-token-')
    expect(rows.filter((row) => row.key.startsWith('credential/'))).toHaveLength(1)
    await borrow.close()
    expect(deletes().map((call) => call.authorization)).toEqual(['Bearer test-private-token-1'])
    expect(
      (await db.transaction(namespace, (tx) => tx.page('', 100))).filter((row) => row.key.startsWith('credential/')),
    ).toEqual([])
  })
  it('rejects a second borrower while the same purpose is active', async () => {
    const borrow = await provider.open({ kind: 'jobs', repository: 11 })
    await expect(provider.open({ kind: 'jobs', repository: 11 })).rejects.toThrow('already in use')
    expect(posts()).toHaveLength(1)
    await borrow.close()
  })
  it('retries failed retirement before minting a replacement', async () => {
    const borrow = await provider.open({ kind: 'jobs', repository: 11 })
    failClose = 2
    await expect(borrow.close()).rejects.toThrow()
    await expect(provider.open({ kind: 'jobs', repository: 11 })).rejects.toThrow()
    expect(posts()).toHaveLength(1)
    const next = await provider.open({ kind: 'jobs', repository: 11 })
    expect(next.credential.usable).toBe(true)
    expect(posts()).toHaveLength(2)
    await next.close()
  })
  it('does not let a stale borrow close a replacement credential', async () => {
    const first = await provider.open({ kind: 'jobs', repository: 11 })
    failClose = 1
    await expect(first.close()).rejects.toThrow()
    const second = await provider.open({ kind: 'jobs', repository: 11 })
    await first.close()
    expect(second.credential.usable).toBe(true)
    await expect(provider.open({ kind: 'jobs', repository: 11 })).rejects.toThrow('already in use')
    await second.close()
  })
  it('shares concurrent retirement of one borrow instead of deleting its record twice', async () => {
    const borrow = await provider.open({ kind: 'jobs', repository: 11 })
    await Promise.all([borrow.close(), borrow.close()])
    expect(deletes()).toHaveLength(1)
  })
  it('retries durable retirement after revocation succeeded but deletion failed', async () => {
    const borrow = await provider.open({ kind: 'jobs', repository: 11 })
    const commit = jest.spyOn(state, 'commit').mockRejectedValueOnce(new Error('retirement commit failed'))
    await expect(borrow.close()).rejects.toThrow('retirement commit failed')
    expect(deletes()).toHaveLength(1)
    expect(
      (await db.transaction(namespace, (tx) => tx.page('', 100))).some((row) => row.key.startsWith('credential/')),
    ).toBe(true)
    commit.mockRestore()
    await provider.close()
    expect(
      (await db.transaction(namespace, (tx) => tx.page('', 100))).filter((row) => row.key.startsWith('credential/')),
    ).toEqual([])
    expect(deletes()).toHaveLength(1)
  })
  it('renews by retiring an expired local window and issuing a fresh credential', async () => {
    const first = await provider.open({ kind: 'jobs', repository: 11 })
    clock += 61000
    expect(first.credential.usable).toBe(false)
    await first.close()
    const second = await provider.open({ kind: 'jobs', repository: 11 })
    expect(second.credential.usable).toBe(true)
    expect(posts()).toHaveLength(2)
    await second.close()
  })
  it('keeps rejected catalog reads out of the issuance journal', async () => {
    const fetch = global.fetch
    global.fetch = jest.fn(async (input, options) => {
      if (new URL(String(input)).pathname === '/app/installations/7')
        return Response.json({ ...installation, suspended_at: '2026-01-01T00:00:00Z' })
      return fetch(input, options)
    })
    await expect(provider.open({ kind: 'catalog' })).rejects.toThrow('installation authority changed')
    expect(posts()).toHaveLength(0)
    expect(await state.scan(lease, { prefix: 'credential/' })).toEqual([])
  })
  it('retains an unknown issuance intent and defers an immediate remint', async () => {
    failIssue = true
    await expect(provider.open({ kind: 'jobs', repository: 11 })).rejects.toMatchObject({ uncertain: true })
    await expect(provider.open({ kind: 'jobs', repository: 11 })).rejects.toThrow('deferred')
    expect(posts()).toHaveLength(1)
    const rows = await db.transaction(namespace, (tx) => tx.page('', 100))
    expect(
      rows.filter((row) => row.key.startsWith('credential/')).map((row) => (row.payload as { phase: string }).phase),
    ).toEqual(['requested'])
  })
  it('retains issuance cooldown across replacement reader forks until its exact deadline', async () => {
    const now = jest.spyOn(Date, 'now').mockImplementation(() => clock),
      first = provider.fork('scope/read/first')
    let replacement: ListenerCredentials | undefined
    try {
      failIssue = true
      await expect(first.open({ kind: 'jobs', repository: 11 })).rejects.toMatchObject({ uncertain: true })
      await first.close()
      failIssue = false
      replacement = provider.fork('scope/read/replacement')
      await expect(replacement.open({ kind: 'jobs', repository: 11 })).rejects.toThrow('deferred')
      expect(posts()).toHaveLength(1)
      const otherRepository = await replacement.open({ kind: 'jobs', repository: 12 }),
        otherPurpose = await replacement.open({ kind: 'repository-runners', repository: 11 })
      expect(posts()).toHaveLength(3)
      await otherRepository.close()
      await otherPurpose.close()
      clock += 59_999
      await expect(replacement.open({ kind: 'jobs', repository: 11 })).rejects.toThrow('deferred')
      expect(posts()).toHaveLength(3)
      clock++
      const resumed = await replacement.open({ kind: 'jobs', repository: 11 })
      expect(resumed.credential.usable).toBe(true)
      expect(posts()).toHaveLength(4)
      await resumed.close()
    } finally {
      await Promise.all([first.close(), replacement?.close()])
      now.mockRestore()
    }
  })
  it('retires a late token response after the provider was closed', async () => {
    let entered!: () => void, release!: () => void
    const entering = new Promise<void>((resolve) => {
        entered = resolve
      }),
      wait = new Promise<void>((resolve) => {
        release = resolve
      })
    issueGate = { entered, wait }
    const pending = provider.open({ kind: 'jobs', repository: 11 })
    await entering
    await provider.close()
    release()
    await expect(pending).rejects.toThrow('provider is closed')
    expect(deletes()).toHaveLength(1)
    await expect(provider.open({ kind: 'jobs', repository: 11 })).rejects.toThrow('provider is closed')
  })
  it('never forwards a personal token outside its pinned repository or revokes it', async () => {
    await provider.close()
    provider = new ListenerCredentials(state, lease, 'scope/pat', {
      kind: 'pat',
      repository: 11,
      token: () => 'test-personal-token',
    })
    await expect(provider.open({ kind: 'jobs', repository: 12 })).rejects.toThrow('pinned repository')
    await expect(provider.open({ kind: 'organization-runners' })).rejects.toThrow('pinned repository')
    const borrow = await provider.open({ kind: 'repository-runners', repository: 11 })
    expect(await borrow.credential.request('/repos/owner/repo')).toEqual({ id: 55 })
    await borrow.close()
    expect(posts()).toHaveLength(0)
    expect(deletes()).toHaveLength(0)
  })
})
