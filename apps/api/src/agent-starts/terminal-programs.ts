// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

const claudeCode = (cpu: string) =>
  `https://registry.npmjs.org/@anthropic-ai/claude-code-linux-${cpu}/-/claude-code-linux-${cpu}-2.1.352.tgz`

const pi = (cpu: string) => `https://github.com/earendil-works/pi/releases/download/v1.12.0/pi-linux-${cpu}.tar.gz`
const muse = (cpu: string) =>
  `https://lookaside.facebook.com/lookaside/muse/download/?channel=muse&version=1.5.5-R11585.1&file=muse-${cpu}-linux`
const antigravity = (cpu: string) =>
  `https://storage.googleapis.com/antigravity-public/antigravity-cli/1.6.4-4620199824064512/linux-${cpu}/cli_linux_${cpu === 'arm' ? 'arm64' : 'x64'}.tar.gz`

const copilot = (cpu: string) =>
  `https://github.com/github/copilot-cli/releases/download/v1.0.129/copilot-linux-${cpu}.tar.gz`

const DOWNLOADS = {
  claude: {
    account: 'claude',
    name: 'Claude Code',
    // The npm package holds the same file as https://downloads.claude.ai/claude-code-releases/2.1.352, at half the size.
    // By `uname -m`: where it is, and the checksum of `claude` in that release's manifest.json.
    builds: {
      x86_64: [claudeCode('x64'), '8bc94a846d365351c589c3e249b3c15de0f4fa7b17e32b903ad137d9cfdfa2fa'],
      aarch64: [claudeCode('arm64'), 'c8cb45c2b0d99c8ff8c8d5c82bee3164a367da500de74635afb656278edf8588'],
    },
    file: 'package/claude',
  },
  gemini: {
    name: 'Gemini',
    account: 'google',
    // Google's Antigravity CLI release manifest gives a SHA-512 of each archive.
    builds: {
      x86_64: [
        antigravity('x64'),
        'ec5844c3130cd78b9ccdb10ec9bf6f6ec960933b4cc3efe7c23c6a80b4635591d2a4b3cc9d8e25c5afe0b60adddca3452cbea67112bade42f09240ad5e1d3272',
      ],
      aarch64: [
        antigravity('arm'),
        '4ccca64dd7eb8aafcc0513350f4d7f3b46c71c2a71751eca329a0c492b4c59fe627d9e741786dcba0fb02c70143747392eb1380573ce0629690868afee409265',
      ],
    },
    file: 'antigravity',
  },
  muse: {
    name: 'Muse Code',
    account: 'muse-plan',
    builds: {
      x86_64: [muse('x86'), 'cd34211ca3e22a1847108c0ea2631a54f5e682b5c4ccda2312443685cde409af'],
      aarch64: [muse('aarch64'), 'ca1f71034563d1542d8a0d3a78cf1f2ecc1aa9342fa2976de66de3f04e102a13'],
    },
    file: 'raw',
  },
  copilot: {
    name: 'GitHub Copilot',
    account: 'copilot',
    // The checksum of each archive in that release's SHA256SUMS.txt.
    builds: {
      x86_64: [copilot('x64'), 'b505a3226876543e5f24a20fe00916b80ece8d349a78e7ab6d37dcb368bddf87'],
      aarch64: [copilot('arm64'), 'cf54443fc1a324fa72eb1a5a94f22f622252b54bf43af7c9d8e892f155ea6701'],
    },
    file: 'copilot',
  },
} as const

/** Each entry enables a private terminal. Codex also accepts a connected ChatGPT plan. */
export const TERMINAL_PROGRAMS = {
  ...DOWNLOADS,
  codex: { account: 'codex-cli', name: 'Codex CLI' },
} as const

const PROGRAMS = {
  ...DOWNLOADS,
  pi: {
    builds: {
      x86_64: [pi('x64'), '993e539ef8b49a0b90e6ea2bf343521af1f340917e4bbeef66c30b71711a0966'],
      aarch64: [pi('arm64'), '5c3c02ebf6df79153b7dba9642b57f42868e00bc6439f43c258b80bb6ac270b7'],
    },
    file: 'pi',
  },
}

export type TerminalAgent = keyof typeof TERMINAL_PROGRAMS
export const TERMINAL_AGENTS = Object.keys(TERMINAL_PROGRAMS) as TerminalAgent[]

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
case "$2" in
  package/*) tar -xzOf "$1.tgz" "$2" > "$1.part"; checksum=$(sha256sum < "$1.part") ;;
  antigravity) checksum=$(sha512sum < "$1.tgz") ;;
  raw|pi|copilot) checksum=$(sha256sum < "$1.tgz") ;;
  *) exit 1 ;;
esac
[ "\${checksum%% *}" = "$sum" ] || { rm -f "$1.tgz" "$1.part"; echo "wrong checksum" >&2; exit 1; }
case "$2" in
  pi)
    # Pi loads bundled tools and other files next to its executable.
    mkdir -p "$1"
    tar --no-same-owner -xzf "$1.tgz" --strip-components=1 -C "$1" pi
    test -x "$1/pi"
    rm "$1.tgz"
    exit 0 ;;
  antigravity|copilot) tar -xzOf "$1.tgz" "$2" > "$1.part" ;;
  raw) mv "$1.tgz" "$1.part" ;;
esac
chmod 755 "$1.part"
mv "$1.part" "$1"
rm -f "$1.tgz"`

export function programArgs(agent: keyof typeof PROGRAMS): string[] {
  const { file, builds } = PROGRAMS[agent]
  return [`/usr/local/lib/boxlite-agent/${agent}`, file, ...builds.x86_64, ...builds.aarch64]
}
