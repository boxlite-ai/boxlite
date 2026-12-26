// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import type { ComponentType } from 'react'
import type { AgentStatus } from '@/api/agents'
import { ClaudeMark, CodexMark } from '@/assets/AgentLogos'
import { Cpu, Github } from '@/components/ui/icon'

type Mark = ComponentType<{ className?: string }>
const OpenCodeMark: Mark = ({ className }) => (
  <svg viewBox="0 0 24 24" className={className} aria-hidden="true">
    <path fill="currentColor" fillRule="evenodd" d="M4 2h16v20H4V2Zm4 4v12h8V6H8Z" />
  </svg>
)

type Harness = {
  name: string
  Mark: Mark
  accounts: string[]
  /** Keeps a message for after the current turn. Without this, a message can only join the turn. */
  queues: boolean
}
export const HARNESSES: Record<string, Harness> = {
  opencode: { name: 'OpenCode', Mark: OpenCodeMark, accounts: ['chatgpt', 'openai', 'copilot', 'local'], queues: true },
  codex: { name: 'Codex', Mark: CodexMark, accounts: ['chatgpt', 'openai'], queues: false },
}
export const harness = (id: string): Harness => HARNESSES[id] ?? { name: id, Mark: Cpu, accounts: [], queues: false }

type Provider = {
  name: string
  short: string
  Mark: Mark
  use: string
  /** Where the person makes a key. Set only for an account that is a key instead of a sign-in. */
  keys?: string
}
const PROVIDERS: Record<string, Provider> = {
  chatgpt: { name: 'ChatGPT subscription', short: 'ChatGPT', Mark: CodexMark, use: 'OpenCode and Codex' },
  openai: {
    name: 'OpenAI API key',
    short: 'OpenAI key',
    Mark: CodexMark,
    use: 'OpenCode and Codex',
    keys: 'https://platform.openai.com/api-keys',
  },
  claude: { name: 'Claude subscription', short: 'Claude', Mark: ClaudeMark, use: 'Claude Code' },
  copilot: { name: 'GitHub Copilot subscription', short: 'GitHub Copilot', Mark: Github, use: 'OpenCode' },
}
export const provider = (id: string, name = id): Provider =>
  PROVIDERS[id] ?? { name, short: name, Mark: Cpu, use: 'OpenCode' }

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
