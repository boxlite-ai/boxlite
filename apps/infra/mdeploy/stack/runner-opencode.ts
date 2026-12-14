import { readFileSync } from 'node:fs'
import openCode from '../runner-opencode/opencode.json' with { type: 'json' }
import { artifactFetchCommand } from './runner-binary.ts'

const installRoot = '/opt/boxlite/agents/opencode'
const RUNNER_OPENCODE = `${installRoot}/${openCode.version}/${openCode.platform}/opencode`
const mountDir = '/opt/boxlite/readonly-mounts.d'
const descriptor = JSON.stringify({
  source: `${installRoot}/${openCode.version}/${openCode.platform}`,
  target: '/opt/boxlite/agents/opencode',
  executable: 'opencode',
  sha256: openCode.executableSha256,
})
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
  const asset = (name: string) => readFileSync(new URL(`../runner-opencode/${name}`, import.meta.url), 'base64')
  const receipt = `${installRoot}/${openCode.version}/${openCode.platform}.sha256`
  const license = `${installRoot}/${openCode.version}/${openCode.platform}/LICENSE`
  const installed = `${hasOpenCode} &&
  [ -f '${receipt}' ] && [ ! -L '${receipt}' ] &&
  [ -f '${license}' ] &&
  printf '%s  %s/opencode\\n' '${openCode.executableSha256}' '${openCode.platform}' | cmp -s - '${receipt}'`
  const ready = `${installed} &&
  [ ! -L '${mountDir}/opencode.json' ] &&
  printf '%s\\n' '${descriptor}' | cmp -s - '${mountDir}/opencode.json'`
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
  trap 'rm -rf -- "$work"; if [ -n "$pending" ]; then rm -f -- "$pending"; fi' EXIT
  if ! ( ${installed} ); then
    timeout --kill-after=5s 120s ${download} || exit 1
    printf '%s' '${asset('opencode.LICENSE')}' | base64 -d > "$work/LICENSE" || exit 1
    printf '%s' '${asset('install-opencode.sh')}' | base64 -d > "$work/install.sh" || exit 1
    OPENCODE_ARCHIVE="$work/archive.tar.gz" OPENCODE_LICENSE="$work/LICENSE" \
    OPENCODE_VERSION='${openCode.version}' OPENCODE_PLATFORM='${openCode.platform}' \
    OPENCODE_ARCHIVE_SHA256='${openCode.archiveSha256}' OPENCODE_EXECUTABLE_SHA256='${openCode.executableSha256}' \
      bash "$work/install.sh" '${installRoot}' || exit 1
  fi
  install -d -m 0755 '${mountDir}' || exit 1
  pending=$(mktemp '${mountDir}/.opencode.XXXXXX') || exit 1
  printf '%s\\n' '${descriptor}' > "$pending" || exit 1
  chmod 0444 "$pending" || exit 1
  [ ! -d '${mountDir}/opencode.json' ] && mv -f -- "$pending" '${mountDir}/opencode.json'
); then
  logger -t boxlite-opencode 'Installed managed OpenCode ${openCode.version}'
else
  logger -t boxlite-opencode '${unavailable}. A later policy check will retry.'
fi
# Optional capability: the next validate still reports 101 if installation failed.
exit 100`,
  }
}
