// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

const claudeCode = (cpu: string) =>
  `https://registry.npmjs.org/@anthropic-ai/claude-code-linux-${cpu}/-/claude-code-linux-${cpu}-2.1.352.tgz`

/** Agents that a person signs in to inside the Box, with a plan that only the provider's own program may use. */
export const TERMINAL_PROGRAMS = {
  claude: {
    name: 'Claude Code',
    // The npm package holds the same file as https://downloads.claude.ai/claude-code-releases/2.1.352, at half the size.
    // By `uname -m`: where it is, and the checksum of `claude` in that release's manifest.json.
    builds: {
      x86_64: [claudeCode('x64'), '8bc94a846d365351c589c3e249b3c15de0f4fa7b17e32b903ad137d9cfdfa2fa'],
      aarch64: [claudeCode('arm64'), 'c8cb45c2b0d99c8ff8c8d5c82bee3164a367da500de74635afb656278edf8588'],
    },
    file: 'package/claude',
    env: { CLAUDE_CONFIG_DIR: '/dev/shm/agent', DISABLE_AUTOUPDATER: '1' },
    kept: ['projects', 'file-history'],
  },
} satisfies Record<string, TerminalProgram>

type TerminalProgram = {
  name: string
  builds: Record<'x86_64' | 'aarch64', [url: string, sha256: string]>
  /** The program inside the archive. */
  file: string
  /** Has to put the program's files in `/dev/shm/agent`. That is memory, so a sign-in in it ends with the Box. */
  env: Record<string, string>
  /** Folders of conversations, which hold no sign-in. They are on disk, because that memory is 64 MB. */
  kept: string[]
}
export type TerminalAgent = keyof typeof TERMINAL_PROGRAMS
export const TERMINAL_AGENTS = Object.keys(TERMINAL_PROGRAMS) as TerminalAgent[]

const FOLDER = '.boxlite-agent'

/**
 * Ends the script and everything it started before the Runner's own limit of 280 seconds. The Runner
 * ends only the shell, and a download that runs on would write into the file of the next attempt.
 */
export const boxCommand = (script: string, args: string[], seconds = 270) => ({
  command: 'timeout',
  args: ['-k', '5', String(seconds), 'sh', '-ec', script, 'sh', ...args],
})

/** Both run as root. The program runs in tmux, which keeps it when nobody looks. */
export const INSTALL_TMUX = `
echo 'Acquire::Retries "3"; Acquire::http::Timeout "15";' > /etc/apt/apt.conf.d/80-retries
{ apt-get update -qq && apt-get install -y -qq --no-install-recommends tmux; } >/dev/null`
/**
 * Takes the file to write, its name in the archive, and the address and checksum of each build.
 * A connection that hangs is given up after 15 seconds. Run again, it goes on with what it has.
 */
export const INSTALL_PROGRAM = `
case "$(uname -m)" in x86_64) url=$3 sum=$4 ;; aarch64) url=$5 sum=$6 ;; *) echo "no build for $(uname -m)" >&2; exit 1 ;; esac
mkdir -p "$(dirname "$1")"
if [ ! -e "$1.tgz" ]; then
  curl -fsSL -C - --retry 3 --retry-all-errors --connect-timeout 10 --speed-limit 100000 --speed-time 15 -o "$1.tgz.part" "$url"
  mv "$1.tgz.part" "$1.tgz"
fi
tar -xzOf "$1.tgz" "$2" > "$1.part"
[ "$(sha256sum < "$1.part" | cut -c1-64)" = "$sum" ] || { rm "$1.tgz"; echo "wrong checksum" >&2; exit 1; }
chmod 755 "$1.part"
mv "$1.part" "$1"
rm "$1.tgz"`

const programPath = (agent: TerminalAgent) => `/usr/local/lib/boxlite-agent/${agent}`

export function programArgs(agent: TerminalAgent): string[] {
  const { file, builds } = TERMINAL_PROGRAMS[agent]
  return [programPath(agent), file, ...builds.x86_64, ...builds.aarch64]
}

/** `open` shows the program and starts it if it does not run. It runs on in tmux when nobody looks. */
export function terminalFiles(agent: TerminalAgent): Record<string, string> {
  const { env, kept } = TERMINAL_PROGRAMS[agent]
  const settings = Object.entries(env).map(([name, value]) => `export ${name}=${value}`)
  const links = kept.flatMap((name) => [
    `mkdir -p "$HOME/${FOLDER}/${name}"`,
    `ln -sfn "$HOME/${FOLDER}/${name}" /dev/shm/agent/${name}`,
  ])
  return {
    [`${FOLDER}/tmux.conf`]: `set -g prefix None
set -g status off
set -g mouse on
set -g set-clipboard on
set -g escape-time 10
set -g window-size latest
set -g default-terminal tmux-256color
set -ga terminal-features ,xterm-256color:RGB
`,
    [`${FOLDER}/open`]: [
      '#!/bin/sh',
      'umask 077',
      'mkdir -p /dev/shm/agent',
      ...settings,
      ...links,
      // Starts apart from this terminal, one at a time: closing the page during the start must not end the program.
      `setsid -w flock -o /dev/shm/agent.lock sh -c 'tmux -L agent has-session -t agent 2>/dev/null || exec "$@"' sh \\`,
      `  tmux -L agent -f "$HOME/${FOLDER}/tmux.conf" new-session -d -s agent -c /workspace ${programPath(agent)}`,
      'exec tmux -u -L agent attach-session -t agent',
      '',
    ].join('\n'),
  }
}
