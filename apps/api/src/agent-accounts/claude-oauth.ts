// Copyright 2027 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { execFile } from 'node:child_process'
import { mkdtemp, readFile, rm, stat } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { setTimeout as delay } from 'node:timers/promises'
import { z } from 'zod'
import { CredentialRefused } from './openai.client'
import { sendToProvider } from './provider-request'

const MAX_BYTES = 65536
const unavailable = () => new Error('Claude account data is unavailable.')
const deadline = z
  .number()
  .int()
  .max(8640000000000000)
  .refine((time) => time > Date.now())
const printable = z.string().regex(/^[\x21-\x7e]+$/)
const login = z.object({
  accessToken: z
    .string()
    .max(4096)
    .regex(/^sk-ant-oat\d+-[\w-]+$/),
  refreshToken: printable.max(4096),
  expiresAt: deadline,
  refreshTokenExpiresAt: deadline.nullish(),
  scopes: z.array(printable.max(128)).max(64),
})

export type ClaudeSession = {
  key: string
  refresh: string
  scopes: string[]
  expiresAt: number
  refreshExpiresAt?: number
}

export const claudeEnv = (home: string) => ({
  HOME: home,
  TMPDIR: home,
  PATH: '/usr/bin:/bin',
  LANG: 'C.UTF-8',
  TERM: 'xterm-256color',
  CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC: '1',
})

/** Only read the private Linux home after the CLI has exited successfully. */
export async function claudeSession(home: string): Promise<ClaudeSession> {
  try {
    const file = join(home, '.claude', '.credentials.json')
    if ((await stat(file)).size > MAX_BYTES) throw unavailable()
    const { accessToken, refreshToken, expiresAt, refreshTokenExpiresAt, scopes } = login.parse(
      JSON.parse(await readFile(file, 'utf8')).claudeAiOauth,
    )
    if (!scopes.includes('user:inference') || !scopes.includes('user:profile')) throw unavailable()
    return {
      key: accessToken,
      refresh: refreshToken,
      scopes,
      expiresAt,
      ...(refreshTokenExpiresAt && { refreshExpiresAt: refreshTokenExpiresAt }),
    }
  } catch {
    // JSON errors can quote the credential file.
    throw unavailable()
  }
}

class TemporaryRefusal extends Error {}

/** Keep the two attempts within the exchange budget. A timeout or lost reply is ambiguous. */
export async function renewClaude(session: ClaudeSession): Promise<ClaudeSession> {
  const deadline = Date.now() + 15_000
  try {
    return await exchange(session, 15_000)
  } catch (error) {
    if (!(error instanceof TemporaryRefusal)) throw error
    await delay(1000)
    const remaining = deadline - Date.now()
    if (remaining < 1000) throw unavailable()
    return exchange(session, remaining)
  }
}

/** The CLI spends a single-use refresh token. The caller serializes rotation across replicas. */
async function exchange(session: ClaudeSession, timeout: number): Promise<ClaudeSession> {
  const home = await mkdtemp(join(tmpdir(), 'claude-refresh-'))
  try {
    const env = {
      ...claudeEnv(home),
      CLAUDE_CODE_OAUTH_REFRESH_TOKEN: session.refresh,
      CLAUDE_CODE_OAUTH_SCOPES: session.scopes.join(' '),
    }
    await new Promise<void>((resolve, reject) => {
      const options = { cwd: home, env, timeout, killSignal: 'SIGKILL' as const, maxBuffer: MAX_BYTES }
      execFile('/usr/local/bin/claude', ['auth', 'login', '--claudeai'], options, (error, _, stderr) => {
        if (!error) return resolve()
        // A plain HTTP 400 also covers configuration errors. It cannot prove revocation.
        if (/^(?:Couldn't log in: )?invalid_grant$/m.test(stderr))
          return reject(new CredentialRefused('Claude refused the saved login.'))
        if (/^(?:Couldn't log in: )?Request failed with status code (?:429|5\d\d)$/m.test(stderr))
          return reject(new TemporaryRefusal(unavailable().message))
        reject(unavailable())
      })
    })
    const next = await claudeSession(home)
    if (next.refresh === session.refresh) throw unavailable()
    return next
  } finally {
    await rm(home, { recursive: true, force: true })
  }
}

type Window = { utilization: number; reset_at?: string }
const windowSchema = z.object({
  utilization: z.number().min(0).max(100),
  resets_at: z.iso.datetime({ offset: true }).nullish(),
})

// The usage endpoint reports percentages, while the model relay stores fractions.
function usageWindow(value: unknown): Window | undefined {
  const result = windowSchema.safeParse(value)
  if (!result.success) return
  const { utilization, resets_at } = result.data
  return { utilization: utilization / 100, ...(resets_at && { reset_at: new Date(resets_at).toISOString() }) }
}

export async function claudeUsage(key: string): Promise<{ five_hour?: Window; seven_day?: Window }> {
  const answer = await sendToProvider({
    url: 'https://api.anthropic.com/api/oauth/usage',
    method: 'GET',
    headers: { authorization: 'Bearer ' + key, 'anthropic-beta': 'oauth-2025-04-20' },
    signal: AbortSignal.timeout(5000),
    guarded: false,
  })
  if (answer.statusCode !== 200) {
    answer.destroy()
    if (answer.statusCode === 401) throw new CredentialRefused('Claude refused the access token.')
    throw unavailable()
  }
  try {
    const parts: Buffer[] = []
    let size = 0
    for await (const chunk of answer) {
      size += chunk.length
      if (size > MAX_BYTES) throw unavailable()
      parts.push(chunk)
    }
    const body = JSON.parse(Buffer.concat(parts).toString())
    const five_hour = usageWindow(body.five_hour)
    const seven_day = usageWindow(body.seven_day)
    if (!five_hour && !seven_day) throw unavailable()
    return { five_hour, seven_day }
  } catch {
    throw unavailable()
  }
}
