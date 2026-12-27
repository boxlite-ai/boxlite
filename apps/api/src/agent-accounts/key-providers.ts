// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

/** The request formats that agents speak. The relay passes each one on unchanged. */
export const FORMATS = { responses: '/responses', messages: '/messages', chat: '/chat/completions' } as const
export type Format = keyof typeof FORMATS

/** A free request that only a working key gets past. */
type Check = {
  url: string
  /** Sent as an empty request, which a provider refuses for its content only after it has accepted the key. */
  post?: true
  /** The statuses that mean a wrong key, when it is not `401` alone. */
  refused?: number[]
  /** What a `403` means here. */
  forbidden?: string
}

export type KeyProvider = {
  name: string
  /** OpenCode's own ID for it. OpenCode then knows the format and the limits of each model. */
  opencode: string
  /** For a provider OpenCode does not know: how to talk to it, and what its models can do. */
  describe?: { package: string; limit: { context: number; output: number } }
  /** Where each format is served. Any other format is refused. */
  api: Partial<Record<Format, string>>
  headers: (key: string, format?: Format) => Record<string, string>
  /** Needed where the list of models is public, so that reading it proves nothing. */
  check?: Check
  models: string
  /** Leaves out a model that cannot run an agent. */
  usable?: (model: Record<string, unknown>) => boolean
}

const bearer = (key: string) => ({ authorization: `Bearer ${key}` })
const same = (api: string, ...formats: Format[]) => Object.fromEntries(formats.map((format) => [format, api]))

const GO = 'https://opencode.ai/inference/go'
const OPENROUTER = 'https://openrouter.ai/api/v1'
const OLLAMA = 'https://ollama.com/v1'
const META = 'https://api.meta.ai/v1'
const XAI = 'https://api.x.ai/v1'
const ANTHROPIC = 'https://api.anthropic.com/v1'
const ASTER = 'https://api.asterlab.ai/v1'

/** Accounts that are a key for one fixed service. A new one is an entry here and a value in the database's check. */
export const KEY_PROVIDERS = {
  openrouter: {
    name: 'OpenRouter',
    opencode: 'openrouter',
    api: same(OPENROUTER, 'chat', 'responses'),
    headers: bearer,
    check: { url: `${OPENROUTER}/key` },
    models: `${OPENROUTER}/models`,
    usable: ({ supported_parameters: can }) => Array.isArray(can) && can.includes('tools'),
  },
  anthropic: {
    name: 'Anthropic',
    opencode: 'anthropic',
    api: same(ANTHROPIC, 'messages'),
    headers: (key) => ({ 'x-api-key': key, 'anthropic-version': '2023-06-01' }),
    models: `${ANTHROPIC}/models?limit=1000`,
  },
  ollama: {
    name: 'Ollama',
    opencode: 'ollama-cloud',
    api: same(OLLAMA, 'chat', 'responses'),
    headers: bearer,
    check: { url: `${OLLAMA}/chat/completions`, post: true },
    models: `${OLLAMA}/models`,
  },
  'opencode-go': {
    name: 'OpenCode Go',
    opencode: 'opencode-go',
    api: { ...same(`${GO}/openai/v1`, 'chat', 'responses'), messages: `${GO}/anthropic/v1` },
    headers: bearer,
    check: { url: `${GO}/v1/usage`, forbidden: 'This key has no OpenCode Go subscription.' },
    models: `${GO}/v1/models`,
    // These speak Google's own format, which the relay does not carry.
    usable: ({ id }) => !/^gemini/.test(String(id)),
  },
  grok: {
    name: 'Grok',
    opencode: 'xai',
    api: same(XAI, 'responses', 'chat'),
    headers: bearer,
    // It answers 400 to a wrong key, here and for the list.
    check: { url: `${XAI}/api-key`, refused: [400, 401] },
    models: `${XAI}/models`,
    usable: ({ id }) => !/image|video|voice/.test(String(id)),
  },
  muse: {
    name: 'Muse',
    opencode: 'meta',
    api: same(META, 'responses', 'chat'),
    headers: bearer,
    models: `${META}/models`,
  },
  aster: {
    name: 'Aster',
    opencode: 'aster',
    describe: { package: '@opencode/ai/providers/openai-compatible', limit: { context: 131_072, output: 32_000 } },
    api: same(ASTER, 'chat'),
    headers: bearer,
    check: { url: `${ASTER}/chat/completions`, post: true },
    models: `${ASTER}/models`,
  },
} satisfies Record<string, KeyProvider>

export type KeyProviderId = keyof typeof KEY_PROVIDERS
export const isKeyProvider = (id: string): id is KeyProviderId => Object.hasOwn(KEY_PROVIDERS, id)
export const keyProvider = (id: string): KeyProvider | undefined => (isKeyProvider(id) ? KEY_PROVIDERS[id] : undefined)

/** OpenCode names a model `provider/model`. Both of OpenAI's accounts are its `openai`. */
export const openCodeProvider = (account: string): string => keyProvider(account)?.opencode ?? 'openai'
/** What each agent calls the models of an account. Codex runs on OpenAI's own accounts only. */
export function agentModels(account: string, models: string[]): Record<string, string[]> {
  const opencode = models.map((model) => `${openCodeProvider(account)}/${model}`)
  return isKeyProvider(account) ? { opencode } : { codex: models, opencode }
}
