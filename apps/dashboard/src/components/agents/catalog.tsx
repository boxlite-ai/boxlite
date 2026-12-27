// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import type { ComponentType } from 'react'
import type { AgentStatus } from '@/api/agents'
import {
  AnthropicMark,
  BedrockMark,
  ClaudeMark,
  CodexMark,
  FoundryMark,
  GoogleMark,
  GrokMark,
  MetaMark,
  OllamaMark,
  OpenRouterMark,
} from '@/assets/AgentLogos'
import { Cpu, Github, Globe } from '@/components/ui/icon'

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
/** Keys for a provider that only OpenCode speaks to. */
const key = (short: string, Mark: Mark, page: string): Provider => ({
  name: `${short} API key`,
  short,
  Mark,
  use: 'OpenCode',
  key: { page },
})
/** A server of the person's own choice. */
const compatible = (format: string, address: string, model: string): Provider => ({
  name: `${format}-compatible server`,
  short: `${format}-compatible`,
  Mark: Globe,
  use: 'OpenCode',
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
  ollama: key('Ollama', OllamaMark, 'https://ollama.com/settings/keys'),
  'opencode-go': key('OpenCode Go', OpenCodeMark, 'https://opencode.ai/auth'),
  grok: key('Grok', GrokMark, 'https://console.x.ai'),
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
  'openai-compatible': compatible('OpenAI', 'The part before /chat/completions.', 'qwen3-coder, glm-5.4'),
  'anthropic-compatible': compatible('Anthropic', 'The part before /messages.', 'claude-sonnet-5-6'),
}
const PROVIDERS: Record<string, Provider> = {
  chatgpt: { name: 'ChatGPT subscription', short: 'ChatGPT', Mark: CodexMark, use: 'OpenCode and Codex' },
  openai: {
    name: 'OpenAI API key',
    short: 'OpenAI key',
    Mark: CodexMark,
    use: 'OpenCode and Codex',
    key: { page: 'https://platform.openai.com/api-keys' },
  },
  ...KEYS,
  claude: { name: 'Claude subscription', short: 'Claude', Mark: ClaudeMark, use: 'Claude Code' },
  google: { name: 'Google subscription', short: 'Google', Mark: GoogleMark, use: 'Antigravity' },
  'muse-plan': { name: 'Muse subscription', short: 'Muse', Mark: MetaMark, use: 'Muse Code' },
  copilot: { name: 'GitHub Copilot subscription', short: 'GitHub Copilot', Mark: Github, use: 'OpenCode' },
}
export const provider = (id: string, name = id): Provider =>
  PROVIDERS[id] ?? { name, short: name, Mark: Cpu, use: 'OpenCode' }

type Harness = {
  name: string
  Mark: Mark
  accounts: string[]
  /** Keeps a message for after the current turn. Without this, a message can only join the turn. */
  queues: boolean
  /** Its own screen in the Box, where the person also signs in, takes the place of the chat. */
  terminal?: true
}
export const HARNESSES: Record<string, Harness> = {
  opencode: {
    name: 'OpenCode',
    Mark: OpenCodeMark,
    accounts: ['chatgpt', 'openai', ...Object.keys(KEYS), 'copilot', 'local'],
    queues: true,
  },
  codex: { name: 'Codex', Mark: CodexMark, accounts: ['chatgpt', 'openai'], queues: false },
  claude: { name: 'Claude Code', Mark: ClaudeMark, accounts: ['claude'], queues: false, terminal: true },
}
export const harness = (id: string): Harness => HARNESSES[id] ?? { name: id, Mark: Cpu, accounts: [], queues: false }

export const STATUS: Record<AgentStatus, { name: string; dot: string }> = {
  needs_input: { name: 'Needs input', dot: 'bg-warning' },
  working: { name: 'Working', dot: 'bg-info animate-pulse motion-reduce:animate-none' },
  idle: { name: 'Idle', dot: 'bg-muted-foreground' },
  failed: { name: 'Failed', dot: 'bg-destructive' },
}
export const STATUS_ORDER: AgentStatus[] = ['needs_input', 'working', 'idle', 'failed']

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
