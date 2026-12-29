// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { spawnSync } from 'node:child_process'
import { existsSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join } from 'node:path'
import { prepareNative } from './native-programs'
import { INSTALL_PROGRAM, INSTALL_TMUX, programArgs, TERMINAL_PROGRAMS } from './terminal-programs'

const relay = {
  cwd: '/workspace/hello',
  url: 'https://api.example.com/api/agent-model/v1',
  key: 'fake-box-key',
  model: 'example-model',
}
const base = '.boxlite-agent'

describe('a native agent in a terminal', () => {
  let home: string
  let folder: string
  let program: string
  beforeEach(() => {
    home = mkdtempSync(join(tmpdir(), 'native-program-'))
    folder = join(home, base)
    program = join(home, 'agent')
    writeFileSync(
      program,
      `#!/bin/sh
if [ "\${1:-}" = login ] && [ "\${2:-}" = --status ]; then exit 1; fi
if [ "\${ANTHROPIC_AUTH_TOKEN:-}" ]; then
  test "$ANTHROPIC_AUTH_TOKEN" = "$(cat "$HOME/.boxlite-agent/model-key")" || exit 42
  printf '%s\\0' "$ANTHROPIC_BASE_URL"
fi
printf '%s\\0' "$@"
if [ "\${1:-}" = exec ]; then
  printf '%s\\0' "$(cat "$3")"
fi
if [ ! -f "$HOME/quit" ]; then
  for name in .claude/projects/-workspace/conversation .local/share/muse/sessions/2026/12/28/id/session; do
    mkdir -p "$HOME/\${name%/*}"
    : > "$HOME/$name.jsonl"
  done
fi
`,
      { mode: 0o755 },
    )
  })
  afterEach(() => rmSync(home, { recursive: true, force: true }))

  const save = (files: Record<string, string>) => {
    for (const [name, value] of Object.entries(files)) {
      const path = join(home, name)
      mkdirSync(dirname(path), { recursive: true })
      writeFileSync(path, value)
    }
    expect(spawnSync('sh', ['-n', join(folder, 'open')]).status).toBe(0)
  }

  const run = () => {
    const { status, stderr, stdout } = spawnSync('/bin/sh', ['-eu', join(folder, 'run'), folder, program], {
      encoding: 'utf8',
      env: { HOME: home, PATH: process.env.PATH },
    })
    expect({ status, stderr }).toEqual({ status: 0, stderr: '' })
    return stdout.split('\0').slice(0, -1)
  }

  it.each([
    [
      'claude',
      'messages',
      [
        'https://api.example.com/api/agent-model',
        '--setting-sources',
        'user',
        '--strict-mcp-config',
        '--permission-mode',
        'default',
        '--model',
        relay.model,
      ],
      ['--continue'],
    ],
    [
      'pi',
      'chat',
      [
        '--no-approve',
        '--no-context-files',
        '--session-dir',
        'SESSIONS',
        '--provider',
        'boxlite',
        '--model',
        relay.model,
      ],
      ['--continue'],
    ],
    ['muse', 'responses', [], ['resume', '--last']],
  ] as const)('gives %s the first task once and reopens its session', async (agent, format, flags, resume) => {
    const task = `Explain 'this'; touch ${home}/injected\n$(touch ${home}/injected)`
    const install = jest.fn(async () => undefined)
    const files = await prepareNative({ ...relay, agent, task, format }, install)
    expect(install.mock.calls).toEqual([
      [INSTALL_TMUX, []],
      [INSTALL_PROGRAM, programArgs(agent)],
    ])
    expect(JSON.stringify(install.mock.calls)).not.toContain(relay.key)
    const { [`${base}/model-key`]: key, [`${base}/task`]: initial, ...rest } = files
    expect({ key, initial }).toEqual({ key: relay.key, initial: task })
    expect(JSON.stringify(rest)).not.toContain(relay.key)
    expect(rest[`${base}/cwd`]).toBe(relay.cwd)
    expect(rest[`${base}/open`]).not.toContain('send-keys')
    save(files)
    const options = flags.map((arg: string) => (arg === 'SESSIONS' ? join(folder, 'sessions') : arg))
    const reopen = [...options, ...resume]
    if (agent === 'muse') expect(run()).toEqual(['exec', '--prompt-file', join(folder, 'started'), task, ...reopen])
    else expect(run()).toEqual(agent === 'claude' ? [...options, '--', task] : [...options, task])
    expect(run()).toEqual(reopen)
    expect(existsSync(join(home, 'injected'))).toBe(false)
  })

  it.each([
    ['claude', ['--continue']],
    ['muse', ['resume', '--last']],
  ] as const)('gives %s the task again when the user left before it was saved', async (agent, resume) => {
    save(await prepareNative({ agent, cwd: '/workspace', task: 'Fix it' }, jest.fn()))
    writeFileSync(join(home, 'quit'), '')
    expect(run()).toEqual(['--', 'Fix it'])
    rmSync(join(home, 'quit'))
    expect(run()).toEqual(['--', 'Fix it'])
    expect(run()).toEqual(resume)
  })

  it.each([
    ['chat', 'openai-completions'],
    ['responses', 'openai-responses'],
    ['messages', 'anthropic-messages'],
  ] as const)('sets the Pi relay for %s', async (format, api) => {
    const files = await prepareNative({ ...relay, agent: 'pi', format }, jest.fn())
    const { providers } = JSON.parse(files['.pi/agent/models.json'])
    expect(providers.boxlite).toEqual({
      api,
      baseUrl: format === 'messages' ? 'https://api.example.com/api/agent-model' : relay.url,
      apiKey: '!cat /home/boxlite/.boxlite-agent/model-key',
      models: [{ id: relay.model }],
    })
  })

  it('routes Muse through the Box relay using its bearer command', async () => {
    const files = await prepareNative({ ...relay, agent: 'muse', format: 'responses' }, jest.fn())
    expect(JSON.parse(files['.config/muse/settings.json'])).toMatchObject({
      model: relay.model,
      endpoint_transport: {
        base_url: relay.url,
        auth: 'command',
        bearer_command: ['cat', '/home/boxlite/.boxlite-agent/model-key'],
      },
    })
  })

  it.each([
    ['claude', 'claude'],
    ['gemini', 'google'],
    ['muse', 'muse-plan'],
  ] as const)('keeps the personal %s login in memory', async (agent, account) => {
    expect(TERMINAL_PROGRAMS[agent].account).toBe(account)
    const files = await prepareNative({ agent, cwd: '/workspace' }, jest.fn())
    expect(files[`${base}/model-key`]).toBeUndefined()
    expect(files[`${base}/open`]).toContain('export HOME=/dev/shm/agent')
    expect(files[`${base}/open`]).toContain('XDG_CONFIG_HOME=$HOME/.config')
    save(files)
    if (agent === 'gemini') expect(run()).toEqual(['login', '--no-browser', ''])
    else expect(run()).toEqual([''])
  })

  it.each(['claude', 'gemini', 'muse'] as const)(
    'keeps personal %s task text separate from subcommands',
    async (agent) => {
      save(await prepareNative({ agent, cwd: '/workspace', task: 'login' }, jest.fn()))
      const login = agent === 'gemini' ? ['login', '--no-browser'] : []
      expect(run()).toEqual([...login, agent === 'gemini' ? '--prompt-interactive' : '--', ' login'])
      expect(run()).toEqual([...login, ...(agent === 'muse' ? ['resume', '--last'] : ['--continue'])])
    },
  )

  it.each([
    { agent: 'pi', cwd: '/workspace' },
    { agent: 'pi', ...relay, format: 'chat', model: '--help' },
    { agent: 'claude', ...relay, format: 'chat' },
    { agent: 'gemini', ...relay, format: 'messages' },
    { agent: 'muse', ...relay, format: 'responses', key: '' },
    { agent: 'claude', cwd: '/workspace/..' },
    { agent: 'gemini', cwd: '/workspace/#(unsafe)' },
    { agent: 'muse', cwd: '/workspace', task: 'bad\0input' },
  ] as const)('rejects invalid settings before installing $agent', async (input) => {
    const install = jest.fn()
    await expect(prepareNative(input, install)).rejects.toThrow()
    expect(install).not.toHaveBeenCalled()
  })
})
