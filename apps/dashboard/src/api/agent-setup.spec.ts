// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import { afterEach, describe, expect, it, vi } from 'vitest'
import { agentSetup } from './agent-setup'
import type { ApiClient } from './apiClient'

class Socket {
  static OPEN = 1
  readyState = 1
  onopen?: () => void
  onmessage?: (event: { data: ArrayBuffer | string }) => void
  sent: string[] = []
  send(data: Uint8Array) {
    this.sent.push(JSON.parse(new TextDecoder().decode(data)).method)
  }
  close = vi.fn()
  output(s: string, channel = 1) {
    for (const byte of new TextEncoder().encode(s)) this.onmessage?.({ data: Uint8Array.of(channel, byte).buffer })
  }
  reply(value: unknown) {
    this.output(JSON.stringify(value) + '\n')
  }
}
function start(agent: 'opencode' | 'codex', login = false) {
  const ws = new Socket()
  vi.stubGlobal(
    'WebSocket',
    class extends Socket {
      constructor() {
        super()
        return ws
      }
    },
  )
  const api = {
    axiosInstance: { post: vi.fn().mockResolvedValue({ data: { execution_id: 'exec1' } }) },
    terminalAttachUrl: vi.fn().mockResolvedValue('ws://localhost'),
    killTerminalExec: vi.fn().mockResolvedValue(undefined),
  }
  const controller = new AbortController()
  const code = vi.fn()
  const result = agentSetup(
    api as unknown as ApiClient,
    'org',
    'box',
    agent,
    controller.signal,
    login ? code : undefined,
  )
  return { api, ws, result, controller, code }
}
const device = { loginId: 'id', userCode: 'CODE-123', verificationUrl: 'https://auth.openai.com/codex/device' }
describe('Agent setup over Exec', () => {
  afterEach(() => vi.unstubAllGlobals())
  it('parses fragmented UTF-8 and ignores stderr and hidden models', async () => {
    const { ws, result, api } = start('codex')
    await vi.waitFor(() => expect(ws.onopen).toBeDefined())
    ws.onopen?.()
    ws.output('private\n', 2)
    ws.reply({ id: 1, result: {} })
    ws.reply({ id: 4, result: { account: null } })
    expect(ws.sent).toEqual(['initialize', 'initialized', 'account/read', 'model/list'])
    const row = { model: 'm', displayName: '模型', supportedReasoningEfforts: [{ reasoningEffort: 'high' }] }
    ws.reply({ id: 2, result: { data: [row, { ...row, hidden: true }] } })
    expect(await result).toEqual([{ id: 'm', name: '模型', efforts: ['high'] }])
    expect(api.killTerminalExec).toHaveBeenCalledWith('org', 'box', 'exec1')
  })
  it('only accepts confirmation for the current login', async () => {
    const { ws, result, code } = start('codex', true)
    await vi.waitFor(() => expect(ws.onopen).toBeDefined())
    ws.onopen?.()
    ws.reply({ id: 1, result: {} })
    ws.reply({ id: 2, result: device })
    expect(code).toHaveBeenCalledWith({ userCode: device.userCode, verificationUrl: device.verificationUrl })
    const method = 'account/login/completed'
    ws.reply({ method, params: { loginId: 'other', success: true } })
    expect(ws.close).not.toHaveBeenCalled()
    ws.reply({ method, params: { loginId: 'id', success: true } })
    expect(await result).toEqual([])
  })
  it('rejects untrusted verification links', async () => {
    const { ws, result, code } = start('codex', true)
    await vi.waitFor(() => expect(ws.onopen).toBeDefined())
    ws.reply({ id: 2, result: { ...device, verificationUrl: 'https://untrusted.invalid' } })
    await expect(result).rejects.toThrow()
    expect(code).not.toHaveBeenCalled()
  })
  it('cancels an active login and ignores late messages', async () => {
    const { ws, result, controller, code } = start('codex', true)
    await vi.waitFor(() => expect(ws.onopen).toBeDefined())
    ws.reply({ id: 2, result: device })
    controller.abort()
    await expect(result).rejects.toThrow()
    expect(ws.sent).toContain('account/login/cancel')
    ws.reply({ id: 2, result: device })
    expect(code).toHaveBeenCalledTimes(1)
  })
  it('keeps the provider and nested model identifier', async () => {
    const { ws, result } = start('opencode')
    await vi.waitFor(() => expect(ws.onopen).toBeDefined())
    ws.output('provider/org/model\r\n')
    ws.onmessage?.({ data: '{"type":"exit","exit_code":0}' })
    expect(await result).toEqual([{ id: 'provider/org/model', name: 'org/model', efforts: [] }])
  })
})
