import { guestFile, guestToolPolicy } from './guest-tools.ts'
import openCode from '../runner-opencode/opencode.json' with { type: 'json' }
import { artifactFetchCommand } from './runner-binary.ts'

const installRoot = '/opt/boxlite/agents/opencode'
const release = `${installRoot}/${openCode.version}/${openCode.platform}`
const RUNNER_OPENCODE = `${release}/opencode`
const current = `${installRoot}/current`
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
  const receipt = `${installRoot}/${openCode.version}/${openCode.platform}.sha256`
  const license = `${release}/LICENSE`
  const checkScripts = scripts.map(name => `
  [ -f '${release}/${name}' ] && [ ! -L '${release}/${name}' ] &&
  printf '%s' '${asset(name)}' | base64 -d | cmp -s - '${release}/${name}'`).join(' &&')
  const publishScripts = scripts.map(name => `
  printf '%s' '${asset(name)}' | base64 -d > "$pending/${name}" || exit 1
  chmod 0555 "$pending/${name}" || exit 1
  mv -Tf -- "$pending/${name}" '${release}/${name}' || exit 1`).join('')
  const installed = `${hasOpenCode} &&
  [ -f '${receipt}' ] && [ ! -L '${receipt}' ] &&
  [ -f '${license}' ] && [ ! -L '${license}' ] &&
  printf '%s' '${asset('opencode.LICENSE')}' | base64 -d | cmp -s - '${license}' &&
  printf '%s  %s/opencode\\n' '${openCode.executableSha256}' '${openCode.platform}' | cmp -s - '${receipt}'`
  const ready = `${installed} && ${tools.verify} && ${checkScripts} &&
  [ "$(readlink '${current}')" = '${release}' ]`
  return {
    validate: `#!/bin/bash
if ( ${ready} ); then exit 100; fi
exit 101`,
    enforce: `#!/bin/bash
if ( ${ready} ); then exit 100; fi
if (
  umask 077
  work=$(mktemp -d) || exit 1
  pending=
  trap 'rm -rf -- "$work"; if [ -n "$pending" ]; then rm -rf -- "$pending"; fi' EXIT
  if ! ( ${installed} ); then
    timeout --kill-after=5s 120s ${download} || exit 1
    printf '%s' '${asset('opencode.LICENSE')}' | base64 -d > "$work/LICENSE" || exit 1
    printf '%s' '${asset('install-opencode.sh')}' | base64 -d > "$work/install.sh" || exit 1
    OPENCODE_ARCHIVE="$work/archive.tar.gz" OPENCODE_LICENSE="$work/LICENSE" \
    OPENCODE_VERSION='${openCode.version}' OPENCODE_PLATFORM='${openCode.platform}' \
    OPENCODE_ARCHIVE_SHA256='${openCode.archiveSha256}' OPENCODE_EXECUTABLE_SHA256='${openCode.executableSha256}' \
      bash "$work/install.sh" '${installRoot}' || exit 1
  fi
  if ! ( ${tools.verify} ); then
    ${tools.install}
  fi
  pending=$(mktemp -d '${installRoot}/.publish.XXXXXX') || exit 1
  ${publishScripts}
  ln -s -- '${release}' "$pending/current" || exit 1
  mv -Tf -- "$pending/current" '${current}'
) && ( ${ready} ); then
  logger -t boxlite-opencode 'Installed managed OpenCode ${openCode.version}'
  exit 100
fi
logger -t boxlite-opencode '${unavailable}. A later policy check will retry.'
exit 1`,
  }
}
