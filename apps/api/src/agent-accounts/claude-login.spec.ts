// Copyright 2027 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { spawn, type ChildProcess } from 'node:child_process'
import { EventEmitter, once } from 'node:events'
import { mkdir, mkdtemp, rm, stat, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { PassThrough } from 'node:stream'
import { randomBytes } from 'node:crypto'
import type { Response } from 'express'
import Redis from 'ioredis'
import { ClaudeLogin } from './claude-login.service'
import { planBinding, planCompletion, planInput } from './claude-plan'

jest.mock('node:child_process', () => ({ ...jest.requireActual('node:child_process'), spawn: jest.fn() }))

const who = { organizationId: 'org', userId: 'user' }
const target = { scope: 'personal', label: 'Work', id: 'cafeface-cafe-41fe-86ff-111111111111' }
const binding = planBinding(planInput(target))
const code = randomBytes(24).toString('base64url') + '#' + randomBytes(32).toString('base64url')
const token = 'sk-ant-oat01-' + randomBytes(64).toString('base64url')
const refresh = 'sk-ant-ort01-' + randomBytes(64).toString('base64url')
const scopes = ['user:profile', 'user:inference', 'user:sessions:claude_code']
const expiresAt = Date.now() + 3600_000
const provider = 'https://claude.ai/oauth/authorize?' + randomBytes(33).toString('base64url') + '_'
const config = { get: jest.fn().mockReturnValue(randomBytes(32).toString('base64')) }

class Terminal extends EventEmitter {
  stdin = new PassThrough()
  stdout = new PassThrough()
  stderr = new PassThrough()
  kill = jest.fn(() => this.emit('close', null))
}

class Stream extends EventEmitter {
  headersSent = false
  records = ''
  set = jest.fn()
  status = jest.fn().mockReturnThis()
  write(record: string) {
    this.headersSent = true
    this.records += record
    this.emit('record')
  }
  end = jest.fn()
}

describe('Claude login across two API instances', () => {
  let dir: string
  let server: ChildProcess
  let redis: Redis
  let second: Redis
  let owner: ClaudeLogin
  let receiver: ClaudeLogin
  let child: Terminal
  let stream: Stream
  let held: Promise<void>

  beforeAll(async () => {
    dir = await mkdtemp(join(tmpdir(), 'login-'))
    const path = join(dir, 'redis.sock')
    server = jest
      .requireActual('node:child_process')
      .spawn('redis-server', ['--port', '0', '--unixsocket', path, '--save', '', '--appendonly', 'no'])
    await new Promise<void>((resolve, reject) => {
      server.stdout.on('data', (b) => {
        if (b.toString().includes('Ready to accept connections')) resolve()
      })
      server.once('error', reject)
      server.once('exit', () => reject(new Error('Redis exited')))
    })
    redis = new Redis({ path })
    second = redis.duplicate()
    owner = new ClaudeLogin(redis, config as never)
    receiver = new ClaudeLogin(second, config as never)
  })

  beforeEach(() => {
    child = new Terminal()
    stream = new Stream()
    jest.mocked(spawn).mockReturnValue(child as never)
  })

  afterEach(async () => {
    stream.emit('close')
    await held
    expect(await redis.dbsize()).toBe(0)
  })

  afterAll(async () => {
    redis?.disconnect()
    second?.disconnect()
    if (server?.pid && server.exitCode === null) {
      const exited = once(server, 'exit')
      server.kill()
      await exited
    }
    await rm(dir, { force: true, recursive: true })
  })

  async function start() {
    const ready = once(stream, 'record')
    held = owner.stream(who, binding, stream as unknown as Response)
    child.stdout.write('Private output\r\n\x1b[1m' + provider.slice(0, 51))
    child.stdout.write(provider.slice(51) + '\x1b[0m\r\n')
    await ready
    return JSON.parse(stream.records) as { id: string; url: string; expires_at: string }
  }

  it('relays the isolated browser session exactly once without sending it in the stream or Redis plaintext', async () => {
    const { id, url, expires_at } = await start()
    const call = jest.mocked(spawn).mock.calls.at(-1)
    if (!call) throw new Error('Claude login did not start')
    const [, args, options] = call
    expect(args).toContainEqual(expect.stringContaining('claude auth login --claudeai'))
    const home = String(options?.cwd)
    expect(options?.env?.HOME).toBe(home)
    expect(url).toBe(provider)
    expect(Date.parse(expires_at)).toBeGreaterThan(Date.now())
    expect(stream.records).not.toContain('Private output')
    const save = jest.fn(async () => true)
    const input = once(child.stdin, 'data')
    const result = receiver.complete(who, binding, id, code, save)
    await expect(receiver.complete(who, binding, id, code, save)).rejects.toThrow('ended')
    expect((await input)[0].toString()).toBe(code + '\r')
    await expect(receiver.attempt(who, binding, id, 'cancel')).resolves.toEqual({ waiting: false })
    const mailbox = await redis.get((await redis.keys('*'))[0])
    expect(mailbox).not.toContain(code)
    const operations = jest.spyOn(redis, 'eval')
    await mkdir(join(home, '.claude'))
    await writeFile(
      join(home, '.claude', '.credentials.json'),
      JSON.stringify({ claudeAiOauth: { accessToken: token, refreshToken: refresh, scopes, expiresAt } }),
    )
    child.stdout.write('Login successful\r\n')
    child.emit('close', 0)
    await expect(result).resolves.toBe(true)
    await held
    for (const secret of [token, refresh, code]) {
      expect(JSON.stringify(operations.mock.calls)).not.toContain(secret)
      expect(stream.records).not.toContain(secret)
    }
    expect(save).toHaveBeenCalledTimes(1)
    expect(save).toHaveBeenCalledWith({ key: token, refresh, scopes, expiresAt })
    await expect(stat(home)).rejects.toMatchObject({ code: 'ENOENT' })
    await expect(receiver.complete(who, binding, id, code, save)).rejects.toThrow('ended')
    operations.mockRestore()
  })

  it('rejects a successful CLI exit with a printed token but no saved session', async () => {
    const { id } = await start()
    const save = jest.fn()
    const input = once(child.stdin, 'data')
    const result = receiver.complete(who, binding, id, code, save)
    await input
    child.stdout.write(token + '\r\n')
    child.emit('close', 0)
    await expect(result).rejects.toThrow('ended')
    await held
    expect(save).not.toHaveBeenCalled()
  })

  it('binds submissions and cancellation to the person, organization, requested account and attempt', async () => {
    const { id } = await start()
    const save = jest.fn()
    const changed = planCompletion({ ...target, keep_chats: true, attempt_id: id, code })
    for (const [person, scope, attempt] of [
      [{ ...who, userId: 'other' }, binding, id],
      [{ ...who, organizationId: 'other' }, binding, id],
      [who, 'organization', id],
      [who, planBinding(changed), id],
      [who, binding, id + '0'],
    ] as const) {
      await receiver.cancel(person, scope, attempt)
      await expect(receiver.complete(person, scope, attempt, code, save)).rejects.toThrow('ended')
    }
    await expect(receiver.complete(who, binding, id, code + '\r\n', save)).rejects.toThrow('Enter the code')
    await expect(receiver.stream(who, 'organization', new Stream() as unknown as Response)).rejects.toThrow('previous')
    expect(await redis.dbsize()).toBe(1)
    await receiver.cancel(who, binding, id)
    await held
    expect(child.kill).toHaveBeenCalled()
    expect(save).not.toHaveBeenCalled()
  })

  it('checks and releases only the matching waiting attempt across replicas without extending its expiry', async () => {
    const { id } = await start()
    const key = (await redis.keys('*'))[0]
    await redis.pexpire(key, 60_000)
    for (const [person, scope, attempt] of [
      [{ ...who, userId: 'other' }, binding, id],
      [{ ...who, organizationId: 'other' }, binding, id],
      [who, 'another target', id],
      [who, binding, id + '0'],
    ] as const) {
      for (const action of ['check', 'cancel'] as const) {
        await expect(receiver.attempt(person, scope, attempt, action)).resolves.toEqual({ waiting: false })
      }
    }
    await expect(receiver.attempt(who, binding, id, 'check')).resolves.toEqual({ waiting: true })
    expect(await redis.pttl(key)).toBeLessThanOrEqual(60_000)
    await expect(receiver.attempt(who, binding, id, 'cancel')).resolves.toEqual({ waiting: false })
    await expect(receiver.attempt(who, binding, id, 'check')).resolves.toEqual({ waiting: false })
    await held
    expect(child.kill).toHaveBeenCalled()
    await expect(receiver.complete(who, binding, id, code, jest.fn())).rejects.toThrow('ended')
  })

  it('stops on disconnect and drops a late response', async () => {
    const { id } = await start()
    const save = jest.fn()
    const input = once(child.stdin, 'data')
    const result = receiver.complete(who, binding, id, code, save)
    await input
    stream.emit('close')
    child.stdout.write(token)
    child.emit('close', 0)
    await expect(result).rejects.toThrow('ended')
    await held
    expect(save).not.toHaveBeenCalled()
  })

  it('rejects an expired mailbox and closes the terminal', async () => {
    const { id } = await start()
    const key = (await redis.keys('*'))[0]
    expect(await redis.ttl(key)).toBeLessThanOrEqual(300)
    await redis.pexpire(key, 0)
    await expect(receiver.complete(who, binding, id, code, jest.fn())).rejects.toThrow('ended')
    await held
    expect(child.kill).toHaveBeenCalled()
  })

  it('keeps foreign URLs, partial challenges and failed CLI output out of the response', async () => {
    const result = owner.stream(who, binding, stream as unknown as Response)
    child.stdout.write(provider.replace('claude.ai', 'claude.ai.invalid') + '\n' + provider.slice(0, -1) + '\n')
    child.stderr.write(token)
    await once(child.stdout, 'resume')
    child.emit('close', 1)
    await expect(result).rejects.toThrow('Could not start Claude sign-in')
    expect(stream.records).toBe('')
  })
})
