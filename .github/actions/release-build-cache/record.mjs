// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI
import { createHash } from 'node:crypto'

export function cacheKey(record) {
  return 'release-output-v2-' + createHash('sha256').update(record).digest('hex')
}

export function validUnit(unit) {
  if (unit === 'runner') return true
  if (typeof unit !== 'string' || /[/\\\p{Cc}]/u.test(unit)) return false
  const match = /^(?:runtime|c|wheels|node|ghcr)-(.+)$/su.exec(unit)
  return Boolean(match && match[1] !== '.' && match[1] !== '..')
}

// Bind the count, names and bytes of a producer's release attachments in a fixed-size job record.
export function assetSetDigest(assets) {
  const entries = assets.map(({ name, digest }) => [name, digest]).sort(([a], [b]) => a < b ? -1 : a > b ? 1 : 0)
  return createHash('sha256').update(JSON.stringify(entries)).digest('hex')
}

export function draftProof(unit, { files, dependency }) {
  const proof = dependency ? { dependency: 'sha256:' + dependency } : {}
  if (unit.startsWith('ghcr-')) return proof
  const assets = Object.entries(files).filter(([path]) => /\.(?:tar\.gz(?:\.sha256)?|whl|tgz)$/.test(path))
    .map(([path, hash]) => ({ name: path.split('/').at(-1), digest: 'sha256:' + hash }))
  proof.assets = assetSetDigest(assets)
  if (unit === 'node-linux-x64-gnu')
    proof.mainPackage = assets.find(({ name }) => /^boxlite-ai-boxlite-\d+\.\d+\.\d+\.tgz$/.test(name))?.digest
  return proof
}
