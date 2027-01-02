// Copyright 2027 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { execFile, type ExecFileOptions } from 'node:child_process'
import { randomBytes } from 'node:crypto'
import { mkdir, stat, writeFile } from 'node:fs/promises'
import type { IncomingMessage } from 'node:http'
import { join } from 'node:path'
import { Readable } from 'node:stream'
import { claudeUsage, renewClaude } from './claude-oauth'
import { CredentialRefused } from './openai.client'
import { sendToProvider } from './provider-request'

jest.mock('node:child_process', () => ({ ...jest.requireActual('node:child_process'), execFile: jest.fn() }))
jest.mock('./provider-request', () => ({ sendToProvider: jest.fn() }))

const send = jest.mocked(sendToProvider)
type Complete = (error: Error | null, stdout: string, stderr: string) => void
const run = execFile as unknown as jest.Mock<void, [string, string[], ExecFileOptions, Complete]>
const token = () => 'sk-ant-oat01-' + randomBytes(64).toString('base64url')
const refresh = () => 'sk-ant-ort01-' + randomBytes(64).toString('base64url')
const session = { key: token(), refresh: refresh(), scopes: ['user:profile', 'user:inference'], expiresAt: Date.now() }
const next = {
  accessToken: token(),
  refreshToken: refresh(),
  scopes: [...session.scopes, 'user:sessions:claude_code'],
  expiresAt: Date.now() + 3_600_000,
  refreshTokenExpiresAt: Date.now() + 86_400_000,
}

afterEach(() => jest.clearAllMocks())

describe('rotating a Claude login', () => {
  function saved(result: unknown) {
    run.mockImplementationOnce(async (_, __, options, done) => {
      const dir = join(String(options.cwd), '.claude')
      await mkdir(dir)
      await writeFile(join(dir, '.credentials.json'), JSON.stringify({ claudeAiOauth: result }))
      done(null, '', '')
    })
  }

  it('exchanges the grant once in a private home and reads both replacement deadlines', async () => {
    saved(next)
    await expect(renewClaude(session)).resolves.toEqual({
      key: next.accessToken,
      refresh: next.refreshToken,
      scopes: next.scopes,
      expiresAt: next.expiresAt,
      refreshExpiresAt: next.refreshTokenExpiresAt,
    })
    expect(run).toHaveBeenCalledTimes(1)
    const [file, args, { env, cwd, timeout }] = run.mock.calls[0]
    expect(file).toBe('/usr/local/bin/claude')
    expect(args).toEqual(['auth', 'login', '--claudeai'])
    expect(timeout).toBeGreaterThan(0)
    expect(env).toMatchObject({
      HOME: cwd,
      TMPDIR: cwd,
      CLAUDE_CODE_OAUTH_REFRESH_TOKEN: session.refresh,
      CLAUDE_CODE_OAUTH_SCOPES: session.scopes.join(' '),
    })
    expect(Object.values(env ?? {})).not.toContain(session.key)
    await expect(stat(String(cwd))).rejects.toMatchObject({ code: 'ENOENT' })
  })

  it.each([
    { scopes: ['user:inference'] },
    { scopes: ['user:profile'] },
    { refreshToken: session.refresh },
    { refreshToken: null },
    { expiresAt: Date.now() - 1 },
    { refreshTokenExpiresAt: Date.now() - 1 },
    { expiresAt: 'tomorrow' },
    { accessToken: next.accessToken + '\n' },
    { extra: 'x'.repeat(65536) },
  ])('fails closed on an unusable replacement %#', async (changes) => {
    saved({ ...next, ...changes })
    await expect(renewClaude(session)).rejects.toThrow('Claude account data is unavailable.')
    await expect(stat(String(run.mock.calls[0][2].cwd))).rejects.toMatchObject({ code: 'ENOENT' })
  })

  it.each([
    ['invalid_grant', true],
    ['Request failed with status code 400', false],
    ['ETIMEDOUT', false],
  ])('only treats an explicit refusal as terminal (%s)', async (message, refused) => {
    run.mockImplementationOnce((_, __, ___, done) =>
      done(new Error(session.key), session.refresh, "Couldn't log in: " + message + '\r\n'),
    )
    const error = await renewClaude(session).catch((cause) => cause)
    expect(error).toBeInstanceOf(Error)
    expect(error instanceof CredentialRefused).toBe(refused)
    expect(error.message).not.toContain(session.key)
    expect(error.message).not.toContain(session.refresh)
    expect(run).toHaveBeenCalledTimes(1)
    await expect(stat(String(run.mock.calls[0][2].cwd))).rejects.toMatchObject({ code: 'ENOENT' })
  })

  it.each([429, 503])(
    'recovers from an explicit HTTP %i during rotation without asking for a new login',
    async (status) => {
      run.mockImplementationOnce((_, __, ___, done) =>
        done(new Error('temporary'), '', "Couldn't log in: Request failed with status code " + status + '\r\n'),
      )
      saved(next)
      expect((await renewClaude(session)).key).toBe(next.accessToken)
      expect(run).toHaveBeenCalledTimes(2)
    },
  )

  it('bounds transient failures and never treats continuing throttling as revocation', async () => {
    for (let n = 0; n < 2; n++)
      run.mockImplementationOnce((_, __, ___, done) =>
        done(new Error('throttle'), '', "Couldn't log in: Request failed with status code 429\n"),
      )
    await expect(renewClaude(session)).rejects.toThrow('Claude account data is unavailable.')
    expect(run).toHaveBeenCalledTimes(2)
  })
})

describe('Claude usage without a model request', () => {
  function answer(statusCode: number, body: unknown) {
    const stream = Readable.from([Buffer.from(JSON.stringify(body))])
    send.mockResolvedValueOnce(Object.assign(stream, { statusCode }) as IncomingMessage)
    return stream
  }

  it('reads only plan windows and converts percentages to fractions and offsets to UTC', async () => {
    answer(200, {
      five_hour: { utilization: 12.5, resets_at: '2027-01-03T07:00:00.001+08:00' },
      seven_day: { utilization: 100, resets_at: null },
      extra_usage: { is_enabled: true },
    })
    await expect(claudeUsage(session.key)).resolves.toEqual({
      five_hour: { utilization: 0.125, reset_at: '2027-01-02T23:00:00.001Z' },
      seven_day: { utilization: 1 },
    })
    expect(send).toHaveBeenCalledTimes(1)
    expect(send).toHaveBeenCalledWith({
      url: 'https://api.anthropic.com/api/oauth/usage',
      method: 'GET',
      headers: { authorization: 'Bearer ' + session.key, 'anthropic-beta': 'oauth-2025-04-20' },
      signal: expect.any(AbortSignal),
      guarded: false,
    })
  })

  it('keeps a zero reading when the other window is unavailable', async () => {
    answer(200, { five_hour: null, seven_day: { utilization: 0 } })
    await expect(claudeUsage(session.key)).resolves.toEqual({ seven_day: { utilization: 0 } })
  })

  it.each([401, 403, 429, 503])('only rejects the access token for HTTP 401 (%s)', async (status) => {
    const stream = answer(status, { error: session.key })
    const error = await claudeUsage(session.key).catch((cause) => cause)
    expect(error).toBeInstanceOf(Error)
    expect(error instanceof CredentialRefused).toBe(status === 401)
    expect(error.message).not.toContain(session.key)
    expect(stream.destroyed).toBe(true)
  })

  it.each([null, -1, '25', 101, 'x'.repeat(65536)])('rejects invalid or oversized readings %#', async (utilization) => {
    answer(200, { five_hour: { utilization } })
    await expect(claudeUsage(session.key)).rejects.toThrow('Claude account data is unavailable.')
  })
})
