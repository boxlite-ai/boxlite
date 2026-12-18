import { guestFile, guestToolPolicy } from './guest-tools.ts'
import openCode from '../runner-opencode/opencode.json' with { type: 'json' }
import { artifactFetchCommand } from './runner-binary.ts'

const release = '/opt/boxlite/agents/opencode'
const RUNNER_OPENCODE = `${release}/opencode-glibc`
const guestName = (name: string) => name === 'launch.sh' ? 'opencode' : name
const scripts = ['common.sh', 'setup.sh', 'start.sh', 'launch.sh']
export const OPEN_CODE_ARTIFACT = {
  prefix: `runner/opencode/${openCode.version}`,
  name: `${openCode.archiveSha256}.tar.gz`,
}

const hasOpenCode = `[[ $(uname -s)/$(uname -m) == Linux/x86_64 ]] &&
  [ -f '${RUNNER_OPENCODE}' ] && [ ! -L '${RUNNER_OPENCODE}' ] &&
  [ -x '${RUNNER_OPENCODE}' ] &&
  printf '%s  %s\n' '${openCode.executableSha256}' '${RUNNER_OPENCODE}' | sha256sum -c --status`
const unavailable = `Managed OpenCode ${openCode.version} is unavailable on this Runner`

export function renderStagedOpenCodePolicy(bucket: string) {
  const url = `gs://${bucket}/${OPEN_CODE_ARTIFACT.prefix}/${OPEN_CODE_ARTIFACT.name}`
  const download = artifactFetchCommand({ artifact: { transport: 'gcs' }, url, destination: '$work/archive.tar.gz' })
  const asset = (name: string) => guestFile('opencode', name).toString('base64')
  const tools = guestToolPolicy(bucket, 'opencode', release)
  const stagedTools = guestToolPolicy(bucket, 'opencode', '$pending')
  const license = `${release}/LICENSE`
  const checkScripts = scripts.map(name => `
  [ -f '${release}/${guestName(name)}' ] && [ ! -L '${release}/${guestName(name)}' ] &&
  printf '%s' '${asset(name)}' | base64 -d | cmp -s - '${release}/${guestName(name)}'`).join(' &&')
  const publishScripts = scripts.map(name => `
  printf '%s' '${asset(name)}' | base64 -d > "$pending/${guestName(name)}" || exit 1
  chmod 0555 "$pending/${guestName(name)}" || exit 1`).join('')
  const installed = `${hasOpenCode} &&
  [ -f '${license}' ] && [ ! -L '${license}' ] &&
  printf '%s' '${asset('opencode.LICENSE')}' | base64 -d | cmp -s - '${license}'`
  const ready = `[ ! -L '${release}' ] && [ ! -L '${release}/current' ] && ${installed} && ${tools.verify} && ${checkScripts}`
  return {
    validate: `#!/bin/bash
if ( ${ready} ); then exit 100; fi
exit 101`,
    enforce: `#!/bin/bash
if ( ${ready} ); then exit 100; fi
if (
  umask 077
  parent=$(dirname '${release}')
  install -d -m 0755 "$parent" || exit 1
  work=$(mktemp -d "$(dirname "$parent")/.opencode.XXXXXX") || exit 1
  trap 'rm -rf -- "$work"' EXIT
  pending="$work/bundle"
  if ( ${installed} ); then
    install -d -m 0755 "$pending" || exit 1
    install -m 0555 '${RUNNER_OPENCODE}' "$pending/opencode-glibc" || exit 1
    install -m 0444 '${license}' "$pending/LICENSE" || exit 1
  else
    timeout --kill-after=5s 120s ${download} || exit 1
    printf '%s' '${asset('opencode.LICENSE')}' | base64 -d > "$work/LICENSE" || exit 1
    printf '%s' '${asset('install-opencode.sh')}' | base64 -d > "$work/install.sh" || exit 1
    OPENCODE_ARCHIVE="$work/archive.tar.gz" OPENCODE_LICENSE="$work/LICENSE" \
    OPENCODE_VERSION='${openCode.version}' OPENCODE_PLATFORM='${openCode.platform}' \
    OPENCODE_ARCHIVE_SHA256='${openCode.archiveSha256}' OPENCODE_EXECUTABLE_SHA256='${openCode.executableSha256}' \
      bash "$work/install.sh" "$pending" || exit 1
  fi
  if ( ${tools.verify} ); then
    ${tools.assets.map(({ label }) => `install -m 0555 '${release}/${label}' "$pending/${label}" || exit 1`).join('\n    ')}
  else
    ${stagedTools.install}
  fi
  ${publishScripts}
  if [[ -e '${release}' || -L '${release}' ]]; then mv -T -- '${release}' "$work/previous" || exit 1; fi
  if ! mv -T -- "$pending" '${release}'; then
    if [[ -d "$work/previous" ]]; then mv -T -- "$work/previous" '${release}' || trap - EXIT; fi
    exit 1
  fi
) && ( ${ready} ); then
  logger -t boxlite-opencode 'Installed managed OpenCode ${openCode.version}'
  exit 100
fi
logger -t boxlite-opencode '${unavailable}. A later policy check will retry.'
exit 1`,
  }
}
