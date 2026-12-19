import { createHash } from 'node:crypto'
import { guestFile, guestToolPolicy } from './guest-tools.ts'
import { gzipSync } from 'node:zlib'
import codex from '../runner-codex/codex.json' with { type: 'json' }
import { artifactFetchCommand } from './runner-binary.ts'

const root = '/opt/boxlite/agents/codex'
export const CODEX_ARTIFACT = {
  prefix: `runner/codex/${codex.version}`,
  name: `${codex.archiveSha256}.tar.gz`,
}

const files = ['common.sh', 'setup.sh', 'start.sh', 'LICENSE', 'NOTICE'].map(name => {
  const source = name.endsWith('.sh') ? name : `codex.${name}`
  const bytes = guestFile('codex', source)
  return { name, hash: createHash('sha256').update(bytes).digest('hex'), bytes: gzipSync(bytes).toString('base64') }
})

// The OS policy is the trust anchor for both the release digests and guest scripts.
// Build a private directory on the same filesystem before publishing the bind.
export function renderStagedCodexPolicy(bucket: string) {
  const url = `gs://${bucket}/${CODEX_ARTIFACT.prefix}/${CODEX_ARTIFACT.name}`
  const fetch = artifactFetchCommand({ artifact: { transport: 'gcs' }, url, destination: '$work/archive' })
  const tools = guestToolPolicy(bucket, 'codex', '$work/bundle')
  const sums = [{ name: 'bin/codex', hash: codex.executableSha256 }, ...files,
    ...tools.assets.map(({ manifest }) => ({ name: manifest.file, hash: manifest.sha256 }))]
    .map(({ name, hash }) => `${hash}  ${name}`).join('\n')
  // A script-only rollout must preserve every directory bound by existing Boxes.
  const digest = createHash('sha256').update('host-owned-v1').update(codex.packageSha256).update(sums).digest('hex')
  const release = `${root}/${codex.version}/${codex.platform}-${digest}`
  const unpack = files.map(({ name, bytes }) =>
    `printf '%s' '${bytes}' | base64 -d | gzip -d > "$work/bundle/${name}"`).join('\n')
  const verify = `verify() (
  cd "$1" || exit 1
  set -o pipefail
  # OS Config runs as root. Runner rejects archive-owned directories and helpers.
  foreign=$(find . ! -uid "$(id -u)" -print -quit -o ! -gid "$(id -g)" -print -quit) || exit 1
  [ -z "$foreign" ] || exit 1
  for file in codex-package.json common.sh setup.sh start.sh LICENSE NOTICE; do
    [ -f "$file" ] && [ ! -L "$file" ] || exit 1
  done
  [ -f busybox ] && [ ! -L busybox ] || exit 1
  for exe in busybox bin/codex bin/codex-code-mode-host bin/codex-exec-server codex-resources/bwrap codex-path/rg; do
    [ -x "$exe" ] || exit 1
  done
  # The pinned tree digest covers every packaged file, including nested libraries and notices.
  paths=(bin codex-resources codex-path codex-package.json)
  bad=$(find "\${paths[@]}" ! -type d ! -type f -print -quit) || exit 1
  [ -z "$bad" ] || exit 1
  tree=$(find "\${paths[@]}" -type f -print0 | LC_ALL=C sort -z | xargs -0 sha256sum | sha256sum) || exit 1
  [ "$tree" = '${codex.packageSha256}  -' ] || exit 1
  printf '%s\\n' '${sums}' | sha256sum --check --status
)
ready() {
  [ "$(readlink '${root}/current')" = '${release}' ] && verify '${release}'
}`
  return {
    validate: `#!/bin/bash
${verify}
if ready; then exit 100; fi
exit 101`,
    enforce: `#!/bin/bash
set -euo pipefail
${verify}
if ready; then exit 100; fi
[[ $(uname -s)/$(uname -m) == Linux/x86_64 ]]
install -d -m 0755 '${root}/${codex.version}'
work=$(mktemp -d '${root}/.publish.XXXXXX')
trap 'rm -rf -- "$work"' EXIT
if ! verify '${release}' 2>/dev/null; then
  # Never replace a live bind, even when a host copy is damaged.
  [[ ! -e '${release}' && ! -L '${release}' ]]
  timeout --kill-after=5s 120s ${fetch}
  printf '%s  %s\\n' '${codex.archiveSha256}' "$work/archive" | sha256sum --check --status
  mkdir "$work/bundle"
  tar --no-same-owner -xzf "$work/archive" -C "$work/bundle"
  ${tools.install}
  ${unpack}
  chmod 0755 "$work/bundle"
  chmod -R a+rX,go-w "$work/bundle"
  chmod 0555 "$work/bundle/"*.sh
  chmod 0444 "$work/bundle/LICENSE" "$work/bundle/NOTICE"
  verify "$work/bundle"
  mv -T -- "$work/bundle" '${release}'
fi
ln -s -- '${release}' "$work/current"
mv -Tf -- "$work/current" '${root}/current'
ready
exit 100`,
  }
}
