// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { type Fields, type Format, keyProvider, openCodeProvider } from '../agent-accounts/key-providers'
import { OPENAI_API } from '../agent-accounts/openai.client'

export const AGENTS = ['opencode', 'codex'] as const
export type AgentKind = (typeof AGENTS)[number]

export const PROGRAMS: Record<AgentKind, string> = {
  opencode: '/opt/boxlite/agents/opencode/opencode',
  codex: '/opt/boxlite/agents/codex/bin/codex',
}

export const KEY_FILE = '.boxlite-agent/model-key'

// OpenCode 2.2.2 can dispatch several shell calls from one reply in parallel. Reserve the
// first before it runs. Throwing here gives each duplicate its own failed tool result.
const MESSAGES_PLUGIN = `export default {
  id: 'boxlite-messages',
  async setup({ tool, session }) {
    const replies = new Map()
    await tool.hook('execute.before', ({ tool, sessionID, messageID, input }) => {
      if (tool !== 'shell' || typeof input?.command !== 'string') return
      let reply = replies.get(sessionID)
      if (reply?.messageID !== messageID) {
        reply = { messageID, commands: new Set() }
        replies.set(sessionID, reply)
      }
      const { command, workdir, background = false, timeout = background ? 0 : 120000 } = input
      const key = JSON.stringify([command, workdir, background, timeout])
      if (reply.commands.has(key)) throw new Error('Skipped duplicate shell command in this reply. Check the first result.')
      reply.commands.add(key)
    })
    await session.hook('experimental.idle', ({ sessionID }) => {
      replies.delete(sessionID)
    })
  },
}
`

// Codex's sandbox ends every process a command leaves behind, so an app would stop before anyone sees it.
const CODEX_GUIDE = `# Running apps and servers
Background processes (&, nohup, setsid) are stopped as soon as the command that started them ends.
To start an app or a server, run it in the foreground in a persistent session and leave that session running when you finish your turn.
Check that it answers before you say it is running.
`

/** How OpenCode talks to a provider it does not know. */
const PACKAGES: Record<Format, string> = {
  responses: '@opencode/ai/providers/openai-compatible/responses',
  messages: '@opencode/ai/providers/anthropic-compatible',
  chat: '@opencode/ai/providers/openai-compatible',
}

/**
 * A cloned repository may bring its own OpenCode settings and plugins. They could send the Box's key
 * to another server, so OpenCode ignores them. Codex ignores a repository's settings by itself.
 */
export const BOX_ENV = { OPENCODE_DISABLE_PROJECT_CONFIG: '1' }

// The Box is the boundary, so Codex may use the network.
export function codexConfig(url: string, model?: string, keyFile = KEY_FILE) {
  const selected = model === undefined ? '' : `model = ${JSON.stringify(model)}\n`
  return `${selected}model_provider = "boxlite"
check_for_update_on_startup = false

[sandbox_workspace_write]
network_access = true

[model_providers.boxlite]
name = "BoxLite"
base_url = ${JSON.stringify(url)}
wire_api = "responses"
supports_websockets = false

[model_providers.boxlite.auth]
command = "cat"
args = ["/home/boxlite/${keyFile}"]
`
}

/** The files, relative to the home folder, that point an agent at the relay. Only `KEY_FILE` holds a secret. */
export function settingsFiles(
  agent: AgentKind,
  {
    key,
    url,
    account,
    fields = {},
    models,
    api,
    cwd,
    fallback = false,
  }: {
    key: string
    url: string
    account: string
    fields?: Fields
    models: string[]
    api: string
    cwd: string
    fallback?: boolean
  },
): Record<string, string> {
  const keyFile = fallback ? '.boxlite-agent/fallback-key' : KEY_FILE
  if (agent === 'codex')
    return {
      [keyFile]: key,
      '.codex/AGENTS.md': CODEX_GUIDE,
      '.codex/config.toml': codexConfig(url, undefined, keyFile),
    }
  const local = account === 'openai' && api !== OPENAI_API
  const entry = (model: string) => {
    const format = keyProvider(account)?.speaks?.(model, fields)
    // OpenCode looks up what a model can do. It has to be told for a server it does not know.
    const limit = (format && { context: 131_072, output: 32_000 }) || (local && { context: 65536, output: 8192 })
    return {
      name: model,
      ...(format && { package: PACKAGES[format] }),
      ...(limit && { capabilities: { tools: true }, limit }),
    }
  }
  const provider = {
    settings: { baseURL: url, apiKey: `{file:/home/boxlite/${keyFile}}` },
    // Listing a model lets the agent switch to it, even to one OpenCode has not heard of, such as one from today.
    // It already knows how to call the models of OpenAI itself.
    ...((local || keyProvider(account)) && { models: Object.fromEntries(models.map((id) => [id, entry(id)])) }),
  }
  return {
    [keyFile]: key,
    ...(account === 'anthropic-compatible' && { '.config/opencode/plugins/boxlite-messages.js': MESSAGES_PLUGIN }),
    '.config/opencode/opencode.jsonc': JSON.stringify({
      // `BOX_ENV` also hides the repository's guide, which is only text, so it is listed here.
      instructions: [`${cwd}/AGENTS.md`],
      permissions: fallback
        ? [
            { action: '*', resource: '*', effect: 'ask' },
            { action: 'read', resource: '*.env*', effect: 'deny' },
          ]
        : [
            { action: '*', resource: '*', effect: 'allow' },
            { action: 'shell', resource: 'git push *', effect: 'ask' },
            { action: 'shell', resource: 'rm *', effect: 'ask' },
          ],
      providers: { [openCodeProvider(account)]: provider },
    }),
  }
}
