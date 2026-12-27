// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { keyProvider, openCodeProvider } from '../agent-accounts/key-providers'
import { OPENAI_API } from '../agent-accounts/openai.client'

export const AGENTS = ['opencode', 'codex'] as const
export type AgentKind = (typeof AGENTS)[number]

export const PROGRAMS: Record<AgentKind, string> = {
  opencode: '/opt/boxlite/agents/opencode/opencode',
  codex: '/opt/boxlite/agents/codex/bin/codex',
}

const KEY_FILE = '.boxlite-agent/model-key'

// Codex's sandbox ends every process a command leaves behind, so an app would stop before anyone sees it.
const CODEX_GUIDE = `# Running apps and servers
Background processes (&, nohup, setsid) are stopped as soon as the command that started them ends.
To start an app or a server, run it in the foreground in a persistent session and leave that session running when you finish your turn.
Check that it answers before you say it is running.
`

/**
 * A cloned repository may bring its own OpenCode settings and plugins. They could send the Box's key
 * to another server, so OpenCode ignores them. Codex ignores a repository's settings by itself.
 */
export const BOX_ENV = { OPENCODE_DISABLE_PROJECT_CONFIG: '1' }

/** The files, relative to the home folder, that point an agent at the relay. Only `KEY_FILE` holds a secret. */
export function settingsFiles(
  agent: AgentKind,
  {
    key,
    url,
    account,
    model,
    api,
    cwd,
  }: { key: string; url: string; account: string; model: string; api: string; cwd: string },
): Record<string, string> {
  const text = JSON.stringify
  if (agent === 'codex')
    return {
      [KEY_FILE]: key,
      '.codex/AGENTS.md': CODEX_GUIDE,
      // The Box is the boundary, so Codex may use the network.
      '.codex/config.toml': `model_provider = "boxlite"
check_for_update_on_startup = false

[sandbox_workspace_write]
network_access = true

[model_providers.boxlite]
name = "BoxLite"
base_url = ${text(url)}
wire_api = "responses"
supports_websockets = false

[model_providers.boxlite.auth]
command = "cat"
args = ["/home/boxlite/${KEY_FILE}"]
`,
    }
  // OpenCode knows OpenAI's models. One from another server has to be described.
  const local = { package: undefined, limit: { context: 65536, output: 8192 } }
  const describe = keyProvider(account)?.describe ?? (account === 'openai' && api !== OPENAI_API ? local : undefined)
  const provider = {
    package: describe?.package,
    settings: { baseURL: url, apiKey: `{file:/home/boxlite/${KEY_FILE}}` },
    // OpenCode refuses a model it has not heard of, such as one that came out today, unless it is named here.
    ...((describe || keyProvider(account)) && {
      models: { [model]: { name: model, ...(describe && { capabilities: { tools: true }, limit: describe.limit }) } },
    }),
  }
  return {
    [KEY_FILE]: key,
    '.config/opencode/opencode.jsonc': text({
      // `BOX_ENV` also hides the repository's guide, which is only text, so it is listed here.
      instructions: [`${cwd}/AGENTS.md`],
      permissions: [
        { action: '*', resource: '*', effect: 'allow' },
        { action: 'shell', resource: 'git push *', effect: 'ask' },
        { action: 'shell', resource: 'rm *', effect: 'ask' },
      ],
      providers: { [openCodeProvider(account)]: provider },
    }),
  }
}
