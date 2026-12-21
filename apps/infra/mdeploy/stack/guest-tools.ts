import { readFileSync } from 'node:fs'
import { artifactFetchCommand } from './runner-binary.ts'

// Use the same account lookup in the independent SDK and Runner shells.
export function guestFile(agent: 'opencode' | 'codex', name: string) {
  const data = readFileSync(new URL(`../runner-${agent}/${name}`, import.meta.url))
  if (name !== 'common.sh') return data
  const home = readFileSync(new URL('../../../../src/boxlite/src/agents/home.sh', import.meta.url))
  return Buffer.concat([home, Buffer.from('\n'), data])
}

const alpine = 'https://dl-cdn.alpinelinux.org/alpine/v3.21/main/x86_64'
const tools = [
  {
    file: 'opencode-musl', member: 'opencode', version: '2.2.2',
    url: 'https://github.com/anomalyco/opencode/releases/download/v2.2.2/opencode-linux-x64-musl.tar.gz',
    archiveSha256: '278fd921bf75e72422bb5b9c8f9876d2a2fbc4a332f820a2c51bcfbd5ab11f3e',
    sha256: '0180b7572f1c1404e323dd7d0ec6e20da38b3b125f528088c6f231ab8c4fb20f',
  },
  {
    file: 'libstdc++.so.6', member: 'usr/lib/libstdc++.so.6.0.33', version: '14.2.0-r4',
    url: `${alpine}/libstdc++-14.2.0-r4.apk`,
    archiveSha256: '5899f66390aba2ac908f0912fc62a49775830f523fa38fab406c1761821dfb07',
    sha256: '08d5c7eb7c1e210d0fb56a33af0b97ab86339f2d321ceb31fcd53c563f8803c9',
  },
  {
    file: 'libgcc_s.so.1', member: 'usr/lib/libgcc_s.so.1', version: '14.2.0-r4',
    url: `${alpine}/libgcc-14.2.0-r4.apk`,
    archiveSha256: '8675867db77b5af11b88fd19186450333202d94cccd84a76a066dccd5b6e8cf1',
    sha256: '2298274ad3316109d6e895083398e220f16fbdd12957c4afcc9af8849e734151',
  },
  {
    file: 'busybox', member: 'bin/busybox.static', version: '1.37.0-r15',
    url: `${alpine}/busybox-static-1.37.0-r15.apk`,
    archiveSha256: '70b3e33622ef605102f3d0d589ff8bc3aa7f7b10438348f7e78b867225f5f92c',
    sha256: '6b050e737560fbcd3e1b35c3455e31224068847aadba40792d3c41b2ac005876',
  },
]

export const guestTools = tools.map(manifest => ({
  label: manifest.file, manifest,
  artifact: { prefix: `runner/guest/${manifest.file}/${manifest.version}`, name: `${manifest.archiveSha256}.tar.gz` },
}))

export function guestToolPolicy(bucket: string, agent: 'opencode' | 'codex', destination: string) {
  const assets = guestTools.filter(({ label }) => (label === 'busybox') === (agent === 'codex'))
  const verify = assets.map(({ manifest: m }) => `
  [ -x "${destination}/${m.file}" ] && [ ! -L "${destination}/${m.file}" ] &&
  printf '%s  %s\\n' '${m.sha256}' "${destination}/${m.file}" | sha256sum -c --status`).join(' &&')
  const install = assets.map(({ manifest: m, artifact }) => {
    const url = `gs://${bucket}/${artifact.prefix}/${artifact.name}`
    const fetch = artifactFetchCommand({ artifact: { transport: 'gcs' }, url, destination: '$work/tool' })
    return `
  timeout --kill-after=5s 120s ${fetch} || exit 1
  printf '%s  %s\\n' '${m.archiveSha256}' "$work/tool" | sha256sum -c --status || exit 1
  (ulimit -f 262144 && tar -ixOzf "$work/tool" '${m.member}') > "$work/out" || exit 1
  printf '%s  %s\\n' '${m.sha256}' "$work/out" | sha256sum -c --status || exit 1
  chmod 0555 "$work/out" && mv -Tf "$work/out" "${destination}/${m.file}" || exit 1`
  }).join('')
  return { verify, install, assets }
}
