import { readFileSync } from 'node:fs'
import openCode from '../runner-image/opencode.json' with { type: 'json' }
import { artifactFetchCommand } from './runner-binary.ts'

const installRoot = '/opt/boxlite/agents/opencode'
export const RUNNER_OPENCODE = `${installRoot}/${openCode.version}/${openCode.platform}/opencode`
export const OPEN_CODE_ARTIFACT = {
  prefix: `runner/opencode/${openCode.version}`,
  name: `${openCode.archiveSha256}.tar.gz`,
}

const hasOpenCode = `[ -f '${RUNNER_OPENCODE}' ] && [ ! -L '${RUNNER_OPENCODE}' ] &&
  [ -x '${RUNNER_OPENCODE}' ] &&
  printf '%s  %s\n' '${openCode.executableSha256}' '${RUNNER_OPENCODE}' | sha256sum -c --status`
const unavailable = `Managed OpenCode ${openCode.version} is unavailable on this Runner`

/** Optional image content is checked locally. Runner startup can proceed without it. */
export const checkRunnerOpenCode = `if ! ( ${hasOpenCode} ); then
  echo '${unavailable}' >&2
fi
`

export function renderStagedOpenCodePolicy(bucket: string) {
  const url = `gs://${bucket}/${OPEN_CODE_ARTIFACT.prefix}/${OPEN_CODE_ARTIFACT.name}`
  const download = artifactFetchCommand({ artifact: { transport: 'gcs' }, url, destination: '$work/archive.tar.gz' })
  const asset = (name: string) => readFileSync(new URL(`../runner-image/${name}`, import.meta.url), 'base64')
  const receipt = `${installRoot}/${openCode.version}/${openCode.platform}.sha256`
  const license = `${installRoot}/${openCode.version}/${openCode.platform}/LICENSE`
  const ready = `${hasOpenCode} &&
  [ -f '${receipt}' ] && [ ! -L '${receipt}' ] &&
  [ -f '${license}' ] &&
  printf '%s  %s/opencode\\n' '${openCode.executableSha256}' '${openCode.platform}' | cmp -s - '${receipt}'`
  return {
    validate: `#!/bin/bash
if ( ${ready} ); then exit 100; fi
exit 101`,
    enforce: `#!/bin/bash
if ( ${ready} ); then exit 100; fi
if (
  umask 077
  work=$(mktemp -d) || exit 1
  trap 'rm -rf -- "$work"' EXIT
  timeout --kill-after=5s 120s ${download} || exit 1
  printf '%s' '${asset('opencode.LICENSE')}' | base64 -d > "$work/LICENSE" || exit 1
  printf '%s' '${asset('install-opencode.sh')}' | base64 -d > "$work/install.sh" || exit 1
  OPENCODE_ARCHIVE="$work/archive.tar.gz" OPENCODE_LICENSE="$work/LICENSE" \
  OPENCODE_VERSION='${openCode.version}' OPENCODE_PLATFORM='${openCode.platform}' \
  OPENCODE_ARCHIVE_SHA256='${openCode.archiveSha256}' OPENCODE_EXECUTABLE_SHA256='${openCode.executableSha256}' \
    bash "$work/install.sh" '${installRoot}'
); then
  logger -t boxlite-opencode 'Installed managed OpenCode ${openCode.version}'
else
  logger -t boxlite-opencode '${unavailable}. A later policy check will retry.'
fi
# Optional capability: the next validate still reports 101 if installation failed.
exit 100`,
  }
}
