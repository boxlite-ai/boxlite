// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { spawnSync } from 'node:child_process'
import { existsSync, mkdirSync, mkdtempSync, readFileSync, renameSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join } from 'node:path'
import { PROGRAMS } from './agent-settings'
import { prepareNative } from './native-programs'
import { INSTALL_PROGRAM, INSTALL_TMUX, programArgs, TERMINAL_PROGRAMS } from './terminal-programs'

const relay = {
  cwd: '/workspace/hello',
  url: 'https://api.example.com/api/agent-model/v1',
  key: 'fake-box-key',
  model: 'example-model',
}
const base = '.boxlite-agent'
const linked = { ...relay, agent: 'codex', provider: 'chatgpt', format: 'responses' } as const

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
if [ "\${1:-}" = login ]; then test ! -f "$HOME/refused"; exit; fi
if [ "\${1:-}" = exec ]; then
  printf '%s\\0' "$(cat "$3")"
fi
if [ "\${1:-}" = --no-daemon ]; then
  test "$CODEX_HOME" = "$HOME/.codex" && test -d "$CODEX_HOME" || exit 43
  if [ ! -f "$HOME/quit" ]; then
    mkdir -p "$CODEX_HOME/sessions/2026/12/31"
    : > "$CODEX_HOME/sessions/2026/12/31/rollout-test.jsonl"
  fi
  exit 0
fi
if [ ! -f "$HOME/quit" ]; then
  for name in .claude/projects/-workspace/conversation .local/share/muse/sessions/2026/12/28/id/session .copilot/session-state/id/events; do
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

  const launch = (bootHome: string) =>
    spawnSync('/bin/sh', ['-eu', join(folder, 'run'), folder, program], {
      cwd: home,
      encoding: 'utf8',
      env: { HOME: bootHome, PATH: process.env.PATH },
    })

  const run = (bootHome = home) => {
    const { status, stderr, stdout } = launch(bootHome)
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
    ['copilot', 'copilot'],
  ] as const)('keeps the personal %s login in memory', async (agent, account) => {
    expect(TERMINAL_PROGRAMS[agent].account).toBe(account)
    const files = await prepareNative({ agent, cwd: '/workspace' }, jest.fn())
    expect(files[`${base}/model-key`]).toBeUndefined()
    expect(files[`${base}/open`]).toContain('export HOME=/dev/shm/agent')
    expect(files[`${base}/open`]).toContain('XDG_CONFIG_HOME=$HOME/.config')
    save(files)
    if (agent === 'gemini') expect(run()).toEqual(['login', '--no-browser', ''])
    else if (agent === 'copilot') expect(run()).toEqual(['login', '--device-code', ''])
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

  it('signs in to Copilot once per boot, and keeps the task until a conversation is saved', async () => {
    save(await prepareNative({ agent: 'copilot', cwd: '/workspace', task: 'login' }, jest.fn()))
    const login = ['login', '--device-code']
    writeFileSync(join(home, 'refused'), '')
    const refused = launch(home)
    expect([refused.status, refused.stdout.split('\0').slice(0, -1)]).toEqual([1, login])
    rmSync(join(home, 'refused'))
    writeFileSync(join(home, 'quit'), '')
    expect(run()).toEqual([...login, '--interactive', ' login'])
    rmSync(join(home, 'quit'))
    expect(run()).toEqual(['--interactive', ' login'])
    expect(run()).toEqual(['--continue'])
    // A stop clears the sign-in. The conversation is still on the disk.
    rmSync(join(home, '.copilot/boxlite-signed-in'))
    expect(run()).toEqual([...login, '--continue'])
  })

  it('continues a Copilot conversation that began without a task', async () => {
    save(await prepareNative({ agent: 'copilot', cwd: '/workspace' }, jest.fn()))
    expect(run()).toEqual(['login', '--device-code', ''])
    expect(run()).toEqual(['--continue'])
  })

  it('keeps only the Copilot program and conversations on the disk', async () => {
    const open = (await prepareNative({ agent: 'copilot', cwd: '/workspace' }, jest.fn()))[`${base}/open`]
    const shm = join(home, 'shm')
    const disk = join(home, 'disk')
    // Run the real setup without tmux, with both places inside the test folder.
    const setup = open.slice(0, open.indexOf('setsid')).replaceAll('/dev/shm', shm).replaceAll('/home/boxlite', disk)
    const shown = spawnSync(
      'sh',
      ['-c', `${setup}\nprintf '%s\\n' "$COPILOT_HOME" "$COPILOT_CACHE_HOME" "$COPILOT_AUTO_UPDATE"`],
      {
        encoding: 'utf8',
        env: { PATH: process.env.PATH },
      },
    )
    expect(shown).toMatchObject({ status: 0, stderr: '' })
    expect(shown.stdout.split('\n')).toEqual([`${shm}/agent/.copilot`, `${disk}/.cache/copilot`, 'false', ''])
    const copilot = join(shm, 'agent/.copilot')
    expect(JSON.parse(readFileSync(join(copilot, 'settings.json'), 'utf8'))).toEqual({ storeTokenPlaintext: true })
    writeFileSync(join(copilot, 'session-state/conversation'), 'saved')
    expect(readFileSync(join(disk, base, 'session-state/conversation'), 'utf8')).toBe('saved')
  })

  it.each(['login', '--help', 'Explain "this"\n$(touch injected) and `exit 3`'])(
    'keeps the Codex prompt %j through cancelled setup, then resumes without replay',
    async (task) => {
      save(await prepareNative({ agent: 'codex', cwd: '/workspace', task }, jest.fn()))
      const quit = join(home, 'quit')
      writeFileSync(quit, '')
      const args = ['--no-daemon', '--', task.includes(' ') ? task : ` ${task}`]
      expect(run()).toEqual(args)
      rmSync(quit)
      expect(run()).toEqual(args)
      expect(existsSync(join(home, 'injected'))).toBe(false)
      expect(run(join(home, 'wake'))).toEqual(['--no-daemon'])
      expect(run()).toEqual(['--no-daemon', 'resume', '--last'])
      rmSync(join(home, '.codex/sessions'), { recursive: true })
      expect(run()).toEqual(['--no-daemon'])
    },
  )

  it('retires the initial Codex prompt even when the user archived the only session', async () => {
    save(await prepareNative({ agent: 'codex', cwd: '/workspace', task: 'Explain it' }, jest.fn()))
    expect(run()).toEqual(['--no-daemon', '--', 'Explain it'])
    renameSync(join(home, '.codex/sessions/2026/12/31'), join(home, '.codex/archived_sessions'))
    expect(run()).toEqual(['--no-daemon', 'resume', '--last'])
  })

  it('opens the mounted Codex CLI without a task and resumes a conversation started there', async () => {
    const install = jest.fn()
    const files = await prepareNative({ agent: 'codex', cwd: '/workspace' }, install)
    expect(install.mock.calls).toEqual([[INSTALL_TMUX, []]])
    expect(files[`${base}/open`]).toContain(PROGRAMS.codex)
    expect(files[`${base}/open`]).toContain('export HOME=/dev/shm/agent')
    expect(files[`${base}/model-key`]).toBeUndefined()
    save(files)
    expect(run()).toEqual(['--no-daemon'])
    expect(run()).toEqual(['--no-daemon', 'resume', '--last'])
  })

  it('restores the linked Codex model after sleep without replaying a task or persisting CLI history', async () => {
    const install = jest.fn()
    const files = await prepareNative({ ...linked, task: 'Explain it' }, install)
    expect(install.mock.calls).toEqual([[INSTALL_TMUX, []]])
    const { [`${base}/model-key`]: key, ...rest } = files
    expect(key).toBe(relay.key)
    expect(JSON.stringify(rest)).not.toContain(relay.key)
    expect(files[`${base}/open`]).toContain('export HOME=/dev/shm/agent')
    save(files)
    const boot = join(home, 'boot')
    expect(run(boot)).toEqual(['--no-daemon', '--', 'Explain it'])
    const config = readFileSync(join(boot, '.codex/config.toml'), 'utf8')
    expect(config).toContain(`model = "${relay.model}"`)
    expect(config).toContain(`base_url = "${relay.url}"`)
    expect(config).toContain('wire_api = "responses"')
    expect(config).toContain(
      '[model_providers.boxlite.auth]\ncommand = "cat"\nargs = ["/home/boxlite/.boxlite-agent/model-key"]',
    )
    expect(run(boot)).toEqual(['--no-daemon', 'resume', '--last'])
    const wake = join(home, 'wake')
    expect(run(wake)).toEqual(['--no-daemon'])
    expect(readFileSync(join(wake, '.codex/config.toml'), 'utf8')).toBe(config)
    expect(existsSync(join(home, '.codex'))).toBe(false)
  })

  it.each([
    ['model-key', undefined],
    ['codex.toml', undefined],
    ['codex.toml', 'model = "example-model"'],
  ] as const)(
    'stops before launching Codex or consuming the task if %s is missing or incomplete',
    async (name, value) => {
      save(await prepareNative({ ...linked, task: 'Explain it' }, jest.fn()))
      const path = join(folder, name)
      if (value === undefined) rmSync(path)
      else writeFileSync(path, value)
      const { status, stdout } = launch(join(home, 'boot'))
      expect(status).not.toBe(0)
      expect(stdout).toBe('')
      expect(readFileSync(join(folder, 'task'), 'utf8')).toBe('Explain it')
    },
  )

  it.each([
    { agent: 'pi', cwd: '/workspace' },
    { agent: 'codex', ...relay, format: 'responses' },
    { agent: 'codex', cwd: '/workspace', provider: 'chatgpt' },
    { ...linked, provider: 'openai' },
    { ...linked, format: 'chat' },
    { ...linked, key: '' },
    { ...linked, model: 'gpt\ninvalid' },
    { ...linked, url: 'https://example.com' },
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
