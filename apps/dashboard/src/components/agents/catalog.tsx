// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import type { ComponentType } from 'react'
import type { AgentAccount, AgentStatus, KeyScope, KeyUsage, UsageWindow } from '@/api/agents'
import {
  AnthropicMark,
  BedrockMark,
  ClaudeMark,
  CodexMark,
  CopilotMark,
  FoundryMark,
  GoogleMark,
  GrokMark,
  MetaMark,
  OllamaMark,
  OpenRouterMark,
  PiMark,
} from '@/assets/AgentLogos'
import { Cpu, Globe } from '@/components/ui/icon'

export type Mark = ComponentType<{ className?: string; 'aria-hidden'?: true }>
const OpenCodeMark: Mark = ({ className }) => (
  <svg viewBox="0 0 24 24" className={className} aria-hidden="true">
    <path fill="currentColor" fillRule="evenodd" d="M4 2h16v20H4V2Zm4 4v12h8V6H8Z" />
  </svg>
)

type Provider = {
  name: string
  short: string
  Mark: Mark
  use: string
  /** Set only for an account that is a key instead of a sign-in. */
  key?: KeyForm
}
export type KeyForm = {
  /** Where the person makes a key. */
  page?: string
  /** What the provider calls the key, when not "API key". */
  label?: string
  /** What the provider needs besides the key. The API checks it. */
  fields?: { name: string; label: string; placeholder: string; note?: string; optional?: true }[]
}
const key = (short: string, Mark: Mark, page: string, use = 'OpenCode'): Provider => ({
  name: `${short} API key`,
  short,
  Mark,
  use,
  key: { page },
})
/** A server of the person's own choice. */
const compatible = (format: string, address: string, model: string, use: string): Provider => ({
  name: `${format}-compatible server`,
  short: `${format}-compatible`,
  Mark: Globe,
  use,
  key: {
    fields: [
      { name: 'address', label: 'Address', placeholder: 'https://example.com/v1', note: address },
      {
        name: 'models',
        label: 'Models',
        placeholder: model,
        note: 'Only if the server does not list them. Separate names with commas.',
        optional: true,
      },
    ],
  },
})
const KEYS: Record<string, Provider> = {
  openrouter: key('OpenRouter', OpenRouterMark, 'https://openrouter.ai/settings/keys'),
  anthropic: key('Anthropic', AnthropicMark, 'https://platform.claude.com/settings/keys'),
  ollama: {
    name: 'Ollama API key',
    short: 'Ollama',
    Mark: OllamaMark,
    use: 'Ollama Cloud or your own server',
    key: {
      page: 'https://ollama.com/settings/keys',
      fields: [
        {
          name: 'address',
          label: 'Server address',
          placeholder: 'https://ollama.com/v1',
          optional: true,
          note: 'Use an HTTPS address ending in /v1. Leave blank for Ollama Cloud.',
        },
        {
          name: 'models',
          label: 'Models',
          placeholder: 'qwen3-coder, glm-5.4',
          optional: true,
          note: 'Separate names with commas.',
        },
      ],
    },
  },
  'opencode-go': key('OpenCode Go', OpenCodeMark, 'https://opencode.ai/auth'),
  grok: key('Grok', GrokMark, 'https://console.x.ai'),
  'grok-build': { name: 'Grok Build API key', short: 'Grok Build', Mark: GrokMark, use: 'Grok Build', key: {} },
  muse: key('Muse', MetaMark, 'https://dev.meta.ai/api-keys'),
  aster: key('Aster', Cpu, 'https://www.asterlab.ai/inference/console'),
  foundry: {
    name: 'Microsoft Foundry key',
    short: 'Foundry',
    Mark: FoundryMark,
    use: 'OpenCode',
    key: {
      page: 'https://ai.azure.com',
      fields: [
        { name: 'resource', label: 'Resource name', placeholder: 'my-resource' },
        { name: 'deployments', label: 'OpenAI deployments', placeholder: 'gpt-6.3-astra', optional: true },
        {
          name: 'claude',
          label: 'Claude deployments',
          placeholder: 'claude-sonnet-5-6',
          note: 'Name at least one deployment. Separate names with commas.',
          optional: true,
        },
      ],
    },
  },
  bedrock: {
    name: 'AWS Bedrock key',
    short: 'Bedrock',
    Mark: BedrockMark,
    use: 'OpenCode',
    key: {
      page: 'https://console.aws.amazon.com/bedrock/home#/api-keys',
      label: 'Bedrock API key or secret access key',
      fields: [
        { name: 'region', label: 'Region', placeholder: 'us-east-1' },
        {
          name: 'accessKeyId',
          label: 'Access key ID',
          placeholder: 'AKIA…',
          note: 'Only with a secret access key.',
          optional: true,
        },
      ],
    },
  },
  'openai-compatible': compatible(
    'OpenAI',
    'The part before /chat/completions or /responses.',
    'qwen3-coder, glm-5.4',
    'Chat Completions or Responses',
  ),
  'anthropic-compatible': compatible('Anthropic', 'The part before /messages.', 'claude-sonnet-5-6', 'OpenCode'),
}
const PROVIDERS: Record<string, Provider> = {
  chatgpt: { name: 'ChatGPT subscription', short: 'ChatGPT', Mark: CodexMark, use: 'Codex' },
  'codex-cli': {
    name: 'ChatGPT in Codex CLI (separate sign-in)',
    short: 'ChatGPT in terminal',
    Mark: CodexMark,
    use: 'Codex CLI',
  },
  openai: {
    name: 'OpenAI API key',
    short: 'OpenAI key',
    Mark: CodexMark,
    use: 'OpenCode and Codex',
    key: { page: 'https://platform.openai.com/api-keys' },
  },
  ...KEYS,
  'claude-plan': { name: 'Claude subscription', short: 'Claude', Mark: ClaudeMark, use: 'Claude Code chat' },
  claude: { name: 'Claude subscription', short: 'Claude', Mark: ClaudeMark, use: 'Claude Code' },
  google: { name: 'Google subscription', short: 'Google', Mark: GoogleMark, use: 'Antigravity' },
  'muse-plan': { name: 'Muse subscription', short: 'Muse', Mark: MetaMark, use: 'Muse Code' },
  copilot: { name: 'GitHub Copilot subscription', short: 'GitHub Copilot', Mark: CopilotMark, use: 'GitHub Copilot' },
}
export const provider = (id: string, name = id): Provider =>
  PROVIDERS[id] ?? { name, short: name, Mark: Cpu, use: 'OpenCode' }

export function accountProvider(account: AgentAccount, accounts?: AgentAccount[]): Provider {
  const item = provider(account.provider, account.name)
  return account.provider === 'claude' && accounts?.some((entry) => entry.provider === 'claude-plan')
    ? { ...item, name: 'Claude in terminal', short: 'Claude in terminal' }
    : item
}

type Harness = {
  name: string
  Mark: Mark
  /** Offer these accounts before connection. Once connected the server lists each agent and model. */
  accounts: string[]
  /** Keeps a message for after the current turn. Without this, a message can only join the turn. */
  queues: boolean
}

export const HARNESSES: Record<string, Harness> = {
  opencode: {
    name: 'OpenCode',
    Mark: OpenCodeMark,
    accounts: ['chatgpt', 'openai', ...Object.keys(KEYS).filter((id) => id !== 'grok-build'), 'local'],
    queues: true,
  },
  codex: {
    name: 'Codex',
    Mark: CodexMark,
    accounts: ['chatgpt', 'openai', 'codex-cli'],
    queues: false,
  },
  claude: {
    name: 'Claude Code',
    Mark: ClaudeMark,
    accounts: ['claude-plan', 'claude'],
    queues: true,
  },
  pi: { name: 'Pi', Mark: PiMark, accounts: [], queues: false },
  gemini: { name: 'Gemini', Mark: GoogleMark, accounts: ['google'], queues: false },
  muse: { name: 'Muse Code', Mark: MetaMark, accounts: ['muse-plan'], queues: false },
  copilot: { name: 'GitHub Copilot', Mark: CopilotMark, accounts: ['copilot'], queues: false },
  'grok-build': { name: 'Grok Build', Mark: GrokMark, accounts: ['grok-build'], queues: false },
}
export const harness = (id: string): Harness => HARNESSES[id] ?? { name: id, Mark: Cpu, accounts: [], queues: false }

export const accountId = (account: AgentAccount) => account.id ?? account.provider
export function payer({ label, scope }: { label?: string; scope?: KeyScope }) {
  const owner = scope === 'organization' ? 'Organization' : 'Personal'
  return label && label !== owner ? `${label} · ${owner}` : owner
}
const percent = new Intl.NumberFormat('en', { style: 'percent', maximumFractionDigits: 1 })
const localTime = (date: Date) => date.toLocaleString(undefined, { dateStyle: 'short', timeStyle: 'short' })

export function planLimit(account: AgentAccount) {
  if (account.provider !== 'claude-plan' || !account.limited_until) return
  const reset = new Date(account.limited_until)
  if (reset.getTime() > Date.now()) return 'Limit reached · Try again ' + localTime(reset)
}

function windowText(label: string, period?: UsageWindow) {
  if (!period || !Number.isFinite(period.utilization) || period.utilization < 0 || period.utilization > 1) return
  const used = `${label} · ${percent.format(period.utilization)} used`
  const reset = period.reset_at && new Date(period.reset_at)
  return reset && Number.isFinite(reset.getTime()) ? used + ' · Resets ' + localTime(reset) : used
}
export function usageText(usage?: KeyUsage, at?: string) {
  if (!usage) return ''
  const { remaining, limit, reset_at } = usage
  const left = remaining !== undefined && (limit === undefined ? `${remaining} left` : `${remaining} of ${limit} left`)
  const minutes = at ? Math.floor((Date.now() - Date.parse(at)) / 60_000) : NaN
  const age = minutes >= 1 ? ` · ${minutes} min ago` : ''
  const when = at && Number.isFinite(minutes) ? ' ' + localTime(new Date(at)) + age : ''
  return [
    left,
    reset_at && 'Resets ' + new Date(reset_at).toLocaleString(),
    (usage.five_hour || usage.seven_day) && 'Last reported' + when,
    (usage.five_hour || usage.seven_day) && minutes >= 10 && 'Out of date',
    windowText('5 hours', usage.five_hour),
    windowText('7 days', usage.seven_day),
  ]
    .filter(Boolean)
    .join(' · ')
}

export const STATUS: Record<AgentStatus, { name: string; dot: string }> = {
  needs_input: { name: 'Needs input', dot: 'bg-warning' },
  working: { name: 'Working', dot: 'bg-info animate-pulse motion-reduce:animate-none' },
  idle: { name: 'Idle', dot: 'bg-muted-foreground' },
  failed: { name: 'Failed', dot: 'bg-destructive' },
  unavailable: { name: 'Status unavailable', dot: 'bg-muted-foreground' },
}
export const STATUS_ORDER: AgentStatus[] = ['needs_input', 'working', 'idle', 'failed', 'unavailable']

export const PHASES = {
  box: 'Creating a Box',
  install: 'Installing the agent',
  repository: 'Getting the repository',
  agent: 'Starting the agent',
  done: 'Opening the agent',
}
export const problem = (error: unknown) => (error instanceof Error ? error.message : 'Something went wrong. Try again.')

export function ago(iso: string, now = Date.now()) {
  const minutes = Math.floor((now - new Date(iso).getTime()) / 60_000)
  if (!Number.isFinite(minutes)) return ''
  if (minutes < 1) return 'Just now'
  if (minutes < 60) return `${minutes} min ago`
  if (minutes < 1440) return `${Math.floor(minutes / 60)} h ago`
  return day(iso)
}
export const day = (iso: string) => new Date(iso).toLocaleDateString(undefined, { day: 'numeric', month: 'short' })
