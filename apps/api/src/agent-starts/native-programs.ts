// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import type { Format } from '../agent-accounts/key-providers'
import { codexConfig, KEY_FILE, PROGRAMS } from './agent-settings'
import { INSTALL_PROGRAM, INSTALL_TMUX, programArgs, TERMINAL_AGENTS, type TerminalAgent } from './terminal-programs'

export const NATIVE_AGENTS = ['claude', 'pi', 'muse'] as const
export type NativeAgent = (typeof NATIVE_AGENTS)[number]

type Launch = {
  agent: NativeAgent | TerminalAgent
  chat?: boolean
  cwd: string
  task?: string
  model?: string
  /** Only a revocable Box relay key. The upstream credential stays at the relay. */
  key?: string
  url?: string
  format?: Format
  provider?: string
}

const PI_API: Record<Format, string> = {
  chat: 'openai-completions',
  responses: 'openai-responses',
  messages: 'anthropic-messages',
}

function settings({ agent, model, key, url, format, provider }: Launch): Record<string, string> {
  const standalone = [key, model, url, format, provider].every((value) => value === undefined)
  if (standalone && TERMINAL_AGENTS.some((name) => agent === name)) return {}
  if (!key || !model || /^[-!]|[\s\0]/.test(model) || !format || !url || !/^https?:\/\/[^\s?#@]+\/v1$/.test(url))
    throw new Error('Invalid agent relay settings.')
  if (agent === 'codex' && provider === 'chatgpt' && format === 'responses')
    return { [KEY_FILE]: key, '.boxlite-agent/codex.toml': codexConfig(url, model) }
  // Both Anthropic clients append /v1/messages to the base URL themselves.
  const baseUrl = format === 'messages' ? url.slice(0, -3) : url
  if (agent === 'claude' && format === 'messages')
    return { [KEY_FILE]: key, '.boxlite-agent/base': baseUrl, '.boxlite-agent/model': model }
  if (agent === 'pi')
    return {
      [KEY_FILE]: key,
      '.boxlite-agent/model': model,
      '.pi/agent/models.json': JSON.stringify({
        providers: {
          boxlite: { baseUrl, api: PI_API[format], apiKey: `!cat /home/boxlite/${KEY_FILE}`, models: [{ id: model }] },
        },
      }),
    }
  if (agent === 'muse' && format === 'responses')
    return {
      [KEY_FILE]: key,
      '.config/muse/settings.json': JSON.stringify({
        schema_version: 1,
        provider: 'meta',
        model,
        endpoint_transport: { base_url: url, auth: 'command', bearer_command: ['cat', `/home/boxlite/${KEY_FILE}`] },
        model_catalog: [
          { provider_id: 'meta', profile_id: 'muse', model_id: model, context_limit: 1007997, is_default: true },
        ],
      }),
    }
  throw new Error('This agent does not support this relay format.')
}

// A personal login, including the provider's default config and cache, belongs to this boot.
// Only the directories that store conversation history link to disk.
const PERSONAL_HOME = `export HOME=/dev/shm/agent
export XDG_CONFIG_HOME=$HOME/.config XDG_CACHE_HOME=$HOME/.cache XDG_DATA_HOME=$HOME/.local/share XDG_STATE_HOME=$HOME/.local/state
mkdir -p "$HOME"`

const HISTORY = {
  claude: `export CLAUDE_CONFIG_DIR=/dev/shm/agent
for name in projects file-history; do
  mkdir -p "$dir/$name"
  ln -sfn "$dir/$name" "$HOME/$name"
done`,
  muse: `mkdir -p "$dir/sessions" "$XDG_DATA_HOME/muse"
ln -sfn "$dir/sessions" "$XDG_DATA_HOME/muse/sessions"`,
  // The program unpacks itself into its cache, which is larger than the memory disk. Without a keyring it asks before
  // it writes the sign-in to a file. Here that file is in memory.
  copilot: `export COPILOT_HOME=$HOME/.copilot COPILOT_CACHE_HOME=/home/boxlite/.cache/copilot COPILOT_AUTO_UPDATE=false
mkdir -p "$COPILOT_HOME" "$dir/session-state"
ln -sfn "$dir/session-state" "$COPILOT_HOME/session-state"
[ -e "$COPILOT_HOME/settings.json" ] || echo '{"storeTokenPlaintext":true}' > "$COPILOT_HOME/settings.json"`,
  gemini: '',
  codex: '',
}

// Claude must start interactively so an edit can wait for approval in tmux.
// Its interactive --continue skips sessions created in print mode.
function firstTurn(agent: Launch['agent'], key?: string) {
  if (key && agent === 'muse') return '"$@" exec --prompt-file "$dir/started" || exec "$@"'
  // One word must not select a subcommand. Claude looks for one even after `--`, and a leading space hides it.
  const prompt = {
    gemini: '--prompt-interactive ',
    copilot: '--interactive ',
    pi: '',
    claude: '-- ',
    codex: '-- ',
    muse: '-- ',
  }[agent]
  return `task=$(cat "$dir/started")
  case "$task" in [-@/!]*) task=" $task" ;; *[[:space:]]*) ;; *) task=" $task" ;; esac
  exec "$@" ${prompt}"$task"`
}

/** Where a program keeps the conversation that it can resume. */
const SAVED = {
  claude: '"${CLAUDE_CONFIG_DIR:-$HOME/.claude}"/projects/*/*.jsonl',
  muse: '"${XDG_DATA_HOME:-$HOME/.local/share}"/muse/sessions/*/*/*/*/session.jsonl',
  copilot: '"${COPILOT_HOME:-$HOME/.copilot}"/session-state/*/events.jsonl',
}

// tmux runs a fixed argv. Task text is data, never shell syntax or terminal keystrokes.
function run({ agent, key }: Launch) {
  // Cancelling Codex onboarding exits successfully. Keep the prompt until a session exists,
  // in the same temporary home so a fresh boot cannot replay it after history disappears.
  if (agent === 'codex') {
    // A fresh boot loses CODEX_HOME. Never fall back to personal login if the relay files are missing.
    const restore = key
      ? `test -s "$1/model-key"
cp "$1/codex.toml" "$CODEX_HOME/config.toml"
grep -Fqx 'model_provider = "boxlite"' "$CODEX_HOME/config.toml"`
      : ''
    return `export CODEX_HOME="$HOME/.codex"
mkdir -p "$CODEX_HOME"
${restore}
dir=$CODEX_HOME
if [ -f "$1/task" ]; then
  mv "$1/task" "$dir/started"
fi
set -- "$2" --no-daemon
for session in "$dir"/sessions/*/*/*/*.jsonl "$dir"/archived_sessions/*.jsonl; do
  if [ -f "$session" ]; then
    rm -f "$dir/started"
    exec "$@" resume --last
  fi
done
if [ -f "$dir/started" ]; then
  ${firstTurn(agent)}
fi
exec "$@"
`
  }
  const lines = ['dir=$1', 'set -- "$2"']
  if (agent === 'claude') {
    lines.push('export DISABLE_AUTOUPDATER=1')
    if (key)
      lines.push(
        'ANTHROPIC_AUTH_TOKEN=$(cat "$dir/model-key")',
        'ANTHROPIC_BASE_URL=$(cat "$dir/base")',
        'export ANTHROPIC_AUTH_TOKEN ANTHROPIC_BASE_URL CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1',
        'set -- "$@" --setting-sources user --strict-mcp-config --permission-mode default --model "$(cat "$dir/model")"',
      )
  }
  if (agent === 'pi')
    lines.push(
      'export PI_OFFLINE=1',
      'set -- "$@" --no-approve --no-context-files --session-dir "$dir/sessions" --provider boxlite --model "$(cat "$dir/model")"',
    )
  if (agent === 'gemini') lines.push('"$@" login --status >/dev/null 2>&1 || "$@" login --no-browser')
  // Copilot drops the task without a sign-in and cannot report one, so a file beside the sign-in remembers it.
  if (agent === 'copilot')
    lines.push(
      'signed_in=${COPILOT_HOME:-$HOME/.copilot}/boxlite-signed-in',
      'if [ ! -f "$signed_in" ]; then',
      '  "$@" login --device-code',
      '  mkdir -p "${signed_in%/*}"',
      '  : > "$signed_in"',
      'fi',
      // Also without a first task, which leaves no other trace of an earlier start.
      `if ls ${SAVED.copilot} >/dev/null 2>&1; then`,
      '  exec "$@" --continue',
      'fi',
    )
  // Leaving the setup screens ends these before they save a conversation to resume.
  if (agent === 'claude' || agent === 'muse' || agent === 'copilot')
    lines.push(
      `if [ -f "$dir/started" ] && ! ls ${SAVED[agent]} >/dev/null 2>&1; then`,
      '  mv "$dir/started" "$dir/task"',
      'fi',
    )
  lines.push(
    'if [ -f "$dir/task" ]; then',
    '  mv "$dir/task" "$dir/started"',
    firstTurn(agent, key),
    'fi',
    'if [ -f "$dir/started" ]; then',
    agent === 'muse' ? '  exec "$@" resume --last' : '  exec "$@" --continue',
    'fi',
    'exec "$@"',
    '',
  )
  return lines.join('\n')
}

type Install = (script: string, args: string[]) => Promise<void>

async function prepareProgram(agent: Launch['agent'], install: Install) {
  if (agent === 'codex') {
    await install(INSTALL_TMUX, [])
    return PROGRAMS.codex
  }
  const args = programArgs(agent)
  await Promise.all([install(INSTALL_TMUX, []), install(INSTALL_PROGRAM, args)])
  return agent === 'pi' ? `${args[0]}/pi` : args[0]
}

export async function prepareNative(input: Launch, install: Install): Promise<Record<string, string>> {
  const { agent, cwd, task, key } = input
  if (!/^\/workspace(?:\/(?!\.{1,2}$)[\w.-]{1,100})?$/.test(cwd) || task?.includes('\0'))
    throw new Error('Invalid workspace or task.')
  const files = settings(input)
  if (input.chat) {
    if (agent !== 'claude' || input.provider !== 'claude-plan' || !key) throw new Error('Invalid Claude chat setup.')
    await install(INSTALL_PROGRAM, programArgs(agent))
    return files
  }
  const program = await prepareProgram(agent, install)
  const home = agent === 'pi' || (key && agent !== 'codex') ? '' : `${PERSONAL_HOME}\n${HISTORY[agent]}`
  return {
    ...files,
    ...(task && { '.boxlite-agent/task': task }),
    '.boxlite-agent/cwd': cwd,
    '.boxlite-agent/run': run(input),
    '.boxlite-agent/tmux.conf': `set -g prefix None
set -g status off
set -g mouse on
set -g set-clipboard on
set -g extended-keys on
set -g escape-time 10
set -g window-size latest
set -g default-terminal tmux-256color
set -ga terminal-features ,xterm-256color:RGB
`,
    // Start apart from this terminal, one at a time. Closing the page leaves the session running.
    '.boxlite-agent/open': `#!/bin/sh
set -eu
umask 077
export HOME=/home/boxlite
dir=$HOME/.boxlite-agent
${home}
setsid -w flock -o /dev/shm/agent.lock sh -c 'tmux -L agent has-session -t agent 2>/dev/null || exec "$@"' sh \\
  tmux -L agent -f "$dir/tmux.conf" new-session -d -s agent -c "$(cat "$dir/cwd")" /bin/sh -eu "$dir/run" "$dir" ${program}
[ "\${1:-}" = start ] || exec tmux -u -L agent attach-session -t agent
`,
  }
}
