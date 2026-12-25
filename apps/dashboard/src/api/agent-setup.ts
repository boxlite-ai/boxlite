// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import { z } from 'zod'
import type { ApiClient } from './apiClient'
import { decodeAttachFrame } from '@/components/boxes/attachFrame'

export type ModelChoice = { id: string; name: string; efforts: string[] }
export type DeviceCode = { verificationUrl: string; userCode: string }
const code = z.object({
  loginId: z.string().min(1),
  verificationUrl: z.literal('https://auth.openai.com/codex/device'),
  userCode: z.string().regex(/^[A-Za-z0-9-]{4,32}$/),
})
const catalog = z.object({
  data: z.array(
    z.object({
      model: z.string().min(1),
      displayName: z.string(),
      hidden: z.boolean().optional(),
      supportedReasoningEfforts: z.array(z.object({ reasoningEffort: z.string() })),
    }),
  ),
})

export function agentSetup(
  api: ApiClient,
  org: string,
  box: string,
  agent: 'codex' | 'opencode',
  signal: AbortSignal,
  showCode?: (device: DeviceCode) => void,
  connected?: (method: string) => void,
): Promise<ModelChoice[]> {
  const codex = agent === 'codex'
  const seconds = showCode ? 960 : 30
  return new Promise((resolve, reject) => {
    let socket: WebSocket | undefined
    let execution: string | undefined
    let loginId: string | undefined
    let finished = false
    const decoder = new TextDecoder('utf-8', { fatal: true })
    let buffer = ''
    let size = 0
    const timer = setTimeout(() => finish(), seconds * 1000)
    const abort = () => finish()
    signal.addEventListener('abort', abort, { once: true })

    function send(method: string, params: object, id?: number) {
      socket?.send(new TextEncoder().encode(JSON.stringify({ method, params, id }) + '\n'))
    }
    function terminate(id: string) {
      void api.killTerminalExec(org, box, id).catch(() => {})
    }
    function finish(models?: ModelChoice[]) {
      if (finished) return
      finished = true
      clearTimeout(timer)
      signal.removeEventListener('abort', abort)
      if (loginId && socket?.readyState === WebSocket.OPEN) send('account/login/cancel', { loginId }, 3)
      socket?.close()
      if (execution) terminate(execution)
      if (models) resolve(models)
      else reject(new Error(showCode ? 'Sign-in ended. Try again or use Terminal.' : 'Could not load models.'))
    }
    function receive(line: string) {
      const reply = JSON.parse(line)
      if (reply.id === 4) {
        const type = reply.result?.account?.type
        if (type === 'chatgpt' || type === 'apiKey') connected?.(type === 'chatgpt' ? 'ChatGPT' : 'API key')
        send('model/list', {}, 2)
        return
      }
      if (reply.error) return finish()
      if (reply.id === 1) {
        send('initialized', {})
        if (showCode) send('account/login/start', { type: 'chatgptDeviceCode' }, 2)
        else send('account/read', { refreshToken: false }, 4)
      } else if (reply.id === 2 && showCode) {
        const device = code.parse(reply.result)
        loginId = device.loginId
        showCode({ verificationUrl: device.verificationUrl, userCode: device.userCode })
      } else if (reply.id === 2) {
        const models = catalog.parse(reply.result).data.filter((m) => !m.hidden)
        finish(
          models.map((m) => ({
            id: m.model,
            name: m.displayName || m.model,
            efforts: m.supportedReasoningEfforts.map((e) => e.reasoningEffort),
          })),
        )
      } else if (loginId && reply.method === 'account/login/completed' && reply.params?.loginId === loginId) {
        loginId = undefined
        finish(reply.params.success === true ? [] : undefined)
      }
    }
    function read({ data }: MessageEvent<ArrayBuffer | string>) {
      if (finished) return
      try {
        // Only stdout carries the protocol. Guest stderr can include credentials.
        if (typeof data !== 'string' && new Uint8Array(data)[0] !== 1) return
        const frame = decodeAttachFrame(data)
        if (frame.kind === 'output') {
          size += frame.bytes.length
          if (size > 2 * 1024 * 1024) return finish()
          buffer += decoder.decode(frame.bytes, { stream: true })
          if (!codex) return
          const lines = buffer.split('\n')
          buffer = lines.pop() ?? ''
          for (const line of lines) if (!finished && line.trim()) receive(line)
        } else if (frame.kind === 'exit' && !codex && frame.exitCode === 0) {
          const ids = (buffer + decoder.decode()).split(/\r?\n/).filter((id) => /^[^\s/]+\/\S+$/.test(id))
          finish(ids.map((id) => ({ id, name: id.slice(id.indexOf('/') + 1), efforts: [] })))
        } else if (frame.kind !== 'ignored') finish()
      } catch {
        finish()
      }
    }
    async function start() {
      if (signal.aborted) return finish()
      const { data } = await api.axiosInstance.post<{ execution_id: string }>(
        '/v1/' + encodeURIComponent(org) + '/boxes/' + encodeURIComponent(box) + '/exec',
        {
          command: '/opt/boxlite/agents/' + (codex ? 'codex/bin/codex' : 'opencode/opencode'),
          args: codex ? ['app-server', '--listen', 'stdio://'] : ['models'],
          tty: false,
          timeout_seconds: seconds,
        },
        { timeout: 30000 },
      )
      execution = data.execution_id
      if (!execution) return finish()
      if (finished) return terminate(execution)
      const url = await api.terminalAttachUrl(org, box, execution)
      if (finished) return
      socket = new WebSocket(url)
      socket.binaryType = 'arraybuffer'
      socket.onmessage = read
      socket.onclose = socket.onerror = () => finish()
      socket.onopen = () => {
        if (codex && !finished) send('initialize', { clientInfo: { name: 'boxlite', version: '1' } }, 1)
      }
    }
    void start().catch(() => finish())
  })
}
