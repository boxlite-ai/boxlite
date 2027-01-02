// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import aws4 from 'aws4'
import { createHash } from 'node:crypto'

/** The request formats that agents speak. The relay passes each one on unchanged. */
export const FORMATS = { responses: '/responses', messages: '/messages', chat: '/chat/completions' } as const
export type Format = keyof typeof FORMATS

/** What a person enters besides the key, by name. */
export type Fields = Record<string, string>
export type KeyCredential = { key: string; fields?: Fields }
type SignedRequest = { url: string; method: string; format?: Format; body?: Buffer[] }

/** A free request that only a working key gets past. */
type Check = {
  url: string
  /** Sent as an empty request, which a provider refuses for its content only after it has accepted the key. */
  post?: true
  /** The statuses that mean a wrong key, when it is not `401` alone. */
  refused?: number[]
}

/** In every address, `{name}` stands for the field of that name. */
export type KeyProvider = {
  /** Starts a sentence, such as "Grok did not accept this key." */
  name: string
  /** OpenCode's own ID for it. OpenCode then knows the format and the limits of each model. */
  opencode: string
  /** For a provider OpenCode does not know: which format a model speaks. */
  speaks?: (model: string, fields: Fields) => Format
  fields?: Record<string, { label: string; rule: RegExp; optional?: true }>
  /** Where each format is served. Any other format is refused. */
  api: Partial<Record<Format, string>>
  /** The headers that prove a request comes from the account. */
  sign: (credential: KeyCredential, request: SignedRequest) => Record<string, string>
  /** Needed where the list of models is public, so that reading it proves nothing. */
  check?: Check
  /** What a `403` means here. Otherwise it is a policy or a region, and the key itself still works. */
  forbidden?: string
  /** Where the models are listed. */
  models: string | string[]
  /** Finds them in an answer that is not `{data: [{id}]}`. */
  entries?: (body: Record<string, unknown>) => unknown
  /** The models a person named, which then replace the provider's list. */
  named?: (fields: Fields) => string[]
  /** Set when the provider cannot list what the person has: what to say when they named nothing. */
  unlisted?: string
  /** Leaves out a model that cannot run an agent. */
  usable?: (model: Record<string, unknown>) => boolean
}

const bearer = ({ key }: KeyCredential) => ({ authorization: `Bearer ${key}` })
const anthropic = ({ key }: KeyCredential) => ({ 'x-api-key': key, 'anthropic-version': '2023-06-01' })
const same = (api: string, ...formats: Format[]) => Object.fromEntries(formats.map((format) => [format, api]))
const names = (list = '') =>
  list
    .split(',')
    .map((name) => name.trim())
    .filter(Boolean)

// They become a part of a host name, so they may not hold a dot, a slash or an @.
const HOST_PART = /^[a-z0-9][a-z0-9-]{0,62}$/i
const NAMES = /^[\w.:/@-]+(\s*,\s*[\w.:/@-]+)*$/
const ADDRESS = /^https:\/\/[^\s?#@\\{}]+$/i

const GO = 'https://opencode.ai/inference/go'
const OPENROUTER = 'https://openrouter.ai/api/v1'
const OLLAMA = '{ollama}'
const META = 'https://api.meta.ai/v1'
const XAI = 'https://api.x.ai/v1'
const ANTHROPIC = 'https://api.anthropic.com/v1'
const ASTER = 'https://api.asterlab.ai/v1'
const FOUNDRY = 'https://{resource}.openai.azure.com/openai/v1'
const BEDROCK = 'https://bedrock-runtime.{region}.amazonaws.com'
const BEDROCK_LISTS = 'https://bedrock.{region}.amazonaws.com'
/**
 * Models that answer only in AWS's own formats, which the relay does not carry. The lists do not tell, so these come from
 * https://docs.aws.amazon.com/bedrock/latest/userguide/models-api-compatibility.html. A newer model is offered.
 */
const BEDROCK_OWN_FORMAT = new RegExp(
  [
    'embed|image|rerank|amazon\\.(nova|titan)|(ai21|cohere|luma|meta|stability|twelvelabs)\\.',
    'claude-(3|instant|v2|(opus|sonnet)-4(?!-[78]))',
    'deepseek\\.r1|kimi-k2-thinking|palmyra-x|mixtral|pixtral|mistral-(7b|small|large-24)',
  ].join('|'),
)

/** Accounts that are a key for another provider than OpenAI. A new one is an entry here and a value in the database's check. */
export const KEY_PROVIDERS = {
  openrouter: {
    name: 'OpenRouter',
    opencode: 'openrouter',
    api: same(OPENROUTER, 'chat', 'responses'),
    sign: bearer,
    check: { url: `${OPENROUTER}/key` },
    models: `${OPENROUTER}/models`,
    usable: ({ supported_parameters: can }) => Array.isArray(can) && can.includes('tools'),
  },
  anthropic: {
    name: 'Anthropic',
    opencode: 'anthropic',
    api: same(ANTHROPIC, 'messages'),
    sign: anthropic,
    models: `${ANTHROPIC}/models?limit=1000`,
  },
  ollama: {
    name: 'Ollama',
    opencode: 'ollama-cloud',
    fields: {
      address: { label: 'Ollama address', rule: /^https:\/\/[^\s?#@\\{}]+\/v1$/i, optional: true },
      models: { label: 'Models', rule: NAMES, optional: true },
    },
    named: ({ models }) => names(models),
    api: same(OLLAMA, 'chat', 'responses', 'messages'),
    sign: bearer,
    check: { url: `${OLLAMA}/chat/completions`, post: true },
    models: `${OLLAMA}/models`,
  },
  'opencode-go': {
    name: 'OpenCode Go',
    opencode: 'opencode-go',
    api: { ...same(`${GO}/openai/v1`, 'chat', 'responses'), messages: `${GO}/anthropic/v1` },
    sign: bearer,
    check: { url: `${GO}/v1/usage` },
    forbidden: 'This key has no OpenCode Go subscription.',
    models: `${GO}/v1/models`,
    // These speak Google's own format, which the relay does not carry.
    usable: ({ id }) => !/^gemini/.test(String(id)),
  },
  grok: {
    name: 'Grok',
    opencode: 'xai',
    api: same(XAI, 'responses', 'chat'),
    sign: bearer,
    // It answers 400 to a wrong key, here and for the list.
    check: { url: `${XAI}/api-key`, refused: [400, 401] },
    models: `${XAI}/models`,
    usable: ({ id }) => !/image|video|voice/.test(String(id)),
  },
  muse: {
    name: 'Muse',
    opencode: 'meta',
    api: same(META, 'responses', 'chat'),
    sign: bearer,
    models: `${META}/models`,
  },
  aster: {
    name: 'Aster',
    opencode: 'aster',
    speaks: () => 'chat',
    api: same(ASTER, 'chat'),
    sign: bearer,
    check: { url: `${ASTER}/chat/completions`, post: true },
    models: `${ASTER}/models`,
  },
  foundry: {
    name: 'Microsoft Foundry',
    opencode: 'foundry',
    fields: {
      resource: { label: 'Resource name', rule: HOST_PART },
      deployments: { label: 'OpenAI deployments', rule: NAMES, optional: true },
      claude: { label: 'Claude deployments', rule: NAMES, optional: true },
    },
    speaks: (model, { claude }) => (names(claude).includes(model) ? 'messages' : 'responses'),
    api: { responses: FOUNDRY, messages: 'https://{resource}.services.ai.azure.com/anthropic/v1' },
    sign: (credential, { format }) => (format === 'messages' ? anthropic(credential) : { 'api-key': credential.key }),
    // It lists what could be deployed, not what is, so the person names the deployments.
    check: { url: `${FOUNDRY}/models` },
    models: `${FOUNDRY}/models`,
    named: ({ deployments, claude }) => [...names(deployments), ...names(claude)],
    unlisted: 'Enter the name of at least one deployment.',
  },
  bedrock: {
    name: 'AWS Bedrock',
    opencode: 'bedrock',
    fields: {
      region: { label: 'Region', rule: HOST_PART },
      accessKeyId: { label: 'Access key ID', rule: /^[A-Z0-9]{16,128}$/, optional: true },
    },
    // An ID may start with where it runs, as in `us.anthropic.claude-sonnet-5`.
    speaks: (model) => {
      if (/(^|\.)anthropic\./.test(model)) return 'messages'
      return /(^|\.)(openai\.gpt-\d|xai\.)/.test(model) ? 'responses' : 'chat'
    },
    api: { ...same(`${BEDROCK}/openai/v1`, 'responses', 'chat'), messages: `${BEDROCK}/anthropic/v1` },
    sign: signForAws,
    // The first list has the newest models, which only run across regions. The second has the rest.
    models: [
      `${BEDROCK_LISTS}/inference-profiles?maxResults=1000`,
      `${BEDROCK_LISTS}/foundation-models?byInferenceType=ON_DEMAND&byOutputModality=TEXT`,
    ],
    entries: ({ inferenceProfileSummaries: profiles, modelSummaries: models }) =>
      Array.isArray(profiles)
        ? profiles.map((profile) => ({ id: profile?.inferenceProfileId }))
        : Array.isArray(models) && models.map((model) => ({ id: model?.modelId })),
    usable: ({ id }) => !BEDROCK_OWN_FORMAT.test(String(id)),
    forbidden:
      'AWS did not accept this key, or it may not list models. It needs bedrock:ListInferenceProfiles and bedrock:ListFoundationModels.',
  },
  'openai-compatible': {
    name: 'This server',
    opencode: 'openai-compatible',
    fields: {
      address: { label: 'Address', rule: ADDRESS },
      format: { label: 'Format', rule: /^(responses|chat)$/, optional: true },
      models: { label: 'Models', rule: NAMES, optional: true },
    },
    speaks: (_, fields) => (fields.format === 'responses' ? 'responses' : 'chat'),
    api: same('{address}', 'chat', 'responses'),
    sign: bearer,
    check: { url: '{address}{completion}', post: true },
    models: '{address}/models',
    named: ({ models }) => names(models),
  },
  'anthropic-compatible': {
    name: 'This server',
    opencode: 'anthropic-compatible',
    fields: {
      address: { label: 'Address', rule: ADDRESS },
      models: { label: 'Models', rule: NAMES, optional: true },
    },
    speaks: () => 'messages',
    api: { messages: '{address}' },
    sign: anthropic,
    check: { url: '{address}/messages', post: true },
    models: '{address}/models',
    named: ({ models }) => names(models),
  },
} satisfies Record<string, KeyProvider>

export type KeyProviderId = keyof typeof KEY_PROVIDERS
export const isKeyProvider = (id: string): id is KeyProviderId => Object.hasOwn(KEY_PROVIDERS, id)
export const keyProvider = (id: string): KeyProvider | undefined => (isKeyProvider(id) ? KEY_PROVIDERS[id] : undefined)

export const fill = (address: string, fields: Fields = {}): string =>
  address.replace(/\{(\w+)\}/g, (_, name) => {
    if (name === 'ollama') return fields.address ?? 'https://ollama.com/v1'
    if (name === 'completion') return fields.format === 'responses' ? FORMATS.responses : FORMATS.chat
    return fields[name] ?? ''
  })

/** OpenCode names a model `provider/model`. Both of OpenAI's accounts are its `openai`. */
export const openCodeProvider = (account: string): string => keyProvider(account)?.opencode ?? 'openai'
/** The format for a specific deployment takes precedence over the program's default. */
export function wireFormat(agent: string, account: string, model: string, fields: Fields = {}): Format {
  const fixed = keyProvider(account)?.speaks?.(model, fields)
  if (fixed) return fixed
  if (agent === 'claude' || account === 'anthropic') return 'messages'
  if (agent === 'codex' || agent === 'muse' || !isKeyProvider(account)) return 'responses'
  return 'chat'
}

const PAIRINGS: Record<string, string[]> = {
  claude: ['anthropic', 'anthropic-compatible', 'foundry', 'bedrock', 'ollama'],
  codex: ['openai-compatible', 'foundry', 'ollama'],
  pi: ['opencode-go', 'aster', 'openrouter', 'openai-compatible', 'ollama'],
  muse: ['muse'],
}

/** Listing and launch share this map. A rollout setting can enable only a supported pairing. */
export function agentModels(
  account: string,
  models: string[],
  fields: Fields = {},
  pairs: string[] = [],
  codexOnly = false,
): Record<string, string[]> {
  if (account === 'claude-plan') return { claude: models }
  const opencode = models.map((model) => `${openCodeProvider(account)}/${model}`)
  if (!isKeyProvider(account)) return { codex: models, ...(!codexOnly && { opencode }) }
  const result: Record<string, string[]> = {}
  const custom = (account === 'ollama' && (fields.address || fields.models)) || fields.format === 'responses'
  if (!custom || pairs.includes(`opencode:${account}`)) result.opencode = opencode
  for (const [agent, providers] of Object.entries(PAIRINGS)) {
    if (!providers.includes(account) || !pairs.includes(`${agent}:${account}`)) continue
    const compatible = models.filter((model) => {
      const format = wireFormat(agent, account, model, fields)
      if (agent === 'claude') return format === 'messages'
      if (agent === 'codex' || account === 'openai-compatible') return format === 'responses'
      return true
    })
    if (compatible.length) result[agent] = compatible
  }
  return result
}

/** An access key signs each request. A Bedrock key is sent as it is. */
function signForAws({ key, fields }: KeyCredential, { url, method, format, body = [] }: SignedRequest) {
  const version: Record<string, string> = format === 'messages' ? { 'anthropic-version': '2023-06-01' } : {}
  if (!fields?.accessKeyId) return { ...bearer({ key }), ...version }
  const { host, pathname, search } = new URL(url)
  const hash = createHash('sha256')
  for (const chunk of body) hash.update(chunk)
  const request = {
    host,
    path: pathname + search,
    method,
    service: 'bedrock',
    region: fields.region,
    headers: { host, 'x-amz-content-sha256': hash.digest('hex') },
  }
  const { headers } = aws4.sign(request, { accessKeyId: fields.accessKeyId, secretAccessKey: key })
  return { ...headers, ...version }
}
